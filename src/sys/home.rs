//! Home directory utilities.
//!
//! All orch state lives under `~/.orch/`. This is completely separate from
//! the legacy bash orchestrator's `~/.orchestrator/` directory — both tools can
//! run side by side without conflicts.

use anyhow::Context;
use std::env;
use std::fs as std_fs;
use std::path;
use std::path::{Path, PathBuf};
use std::process;
use std::process::Command;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tokio::fs;
use tokio::runtime::Handle;
use tokio::runtime::RuntimeFlavor;
use tokio::task;

/// The home directory name.
const HOME_DIR: &str = ".orch";

fn ensure_dir(path: &Path) -> anyhow::Result<()> {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            task::block_in_place(|| std_fs::create_dir_all(path))?;
        }
        _ => std_fs::create_dir_all(path)?,
    }

    Ok(())
}

/// Get the orch home directory path (~/.orch/).
///
/// Can be overridden via the `ORCH_HOME` environment variable. This is useful
/// in tests and CI environments to avoid reading/writing the real state directory.
pub fn orch_home() -> anyhow::Result<PathBuf> {
    if let Ok(dir) = env::var("ORCH_HOME") {
        let path = PathBuf::from(dir);
        ensure_dir(&path)?;
        return Ok(path);
    }
    let home =
        dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
    let path = home.join(HOME_DIR);
    ensure_dir(&path)?;
    Ok(path)
}

fn home_subdir(name: &str) -> anyhow::Result<PathBuf> {
    let dir = orch_home()?.join(name);
    ensure_dir(&dir)?;
    Ok(dir)
}

/// Get the orch state directory path (~/.orch/state/).
///
/// This is where runtime state like logs, prompts, and PID files are stored.
/// Used across the codebase for runtime state file resolution.
pub fn state_dir() -> anyhow::Result<PathBuf> {
    home_subdir("state")
}

/// Legacy state directories for backward-compatible reads.
///
/// Checks legacy `~/.orchestrator/state/` first, then `~/.orchestrator/.orchestrator/`.
/// Never writes to these locations.
fn legacy_state_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    // Check legacy ~/.orchestrator/state/ (intermediate migration path)
    let mid = home.join(".orchestrator").join("state");
    if mid.is_dir() {
        return Some(mid);
    }
    // Check legacy ~/.orchestrator/.orchestrator/ (original nested path)
    let old = home.join(".orchestrator").join(".orchestrator");
    if old.is_dir() {
        return Some(old);
    }
    None
}

/// Resolve a file inside the state directory, falling back to the legacy
/// location when the file doesn't exist at the new path yet.
pub fn state_file(name: &str) -> anyhow::Result<PathBuf> {
    let new_path = state_dir()?.join(name);
    if new_path.exists() {
        return Ok(new_path);
    }
    // Check legacy location
    if let Some(legacy) = legacy_state_dir() {
        let old_path = legacy.join(name);
        if old_path.exists() {
            return Ok(old_path);
        }
    }
    // Return new path even if it doesn't exist yet (for writes)
    Ok(new_path)
}

/// Get the path to the global config file (~/.orch/config.yml).
pub fn config_path() -> anyhow::Result<PathBuf> {
    Ok(orch_home()?.join("config.yml"))
}

/// Get the path to the tasks database file (~/.orch/orch.db).
///
/// Also migrates legacy `orchestrator.db` → `orch.db` transparently if the old file
/// exists and the new one does not.
pub async fn db_path() -> anyhow::Result<PathBuf> {
    let home = orch_home()?;
    let new_path = home.join("orch.db");
    let old_path = home.join("orchestrator.db");
    if old_path.exists() && !new_path.exists() {
        fs::rename(&old_path, &new_path).await.with_context(|| {
            format!(
                "migrating database from {} to {}",
                old_path.display(),
                new_path.display()
            )
        })?;
        tracing::info!("migrated database: legacy orchestrator.db -> orch.db");
    }
    Ok(new_path)
}

/// Get the path to the service version file (~/.orch/state/service.version).
///
/// Written by the engine at startup, deleted on graceful shutdown.
/// Format: "{pid}\t{version}" — the PID lets readers verify the owning process is alive.
/// Used by service status and diagnostics to detect CLI/service drift.
pub fn service_version_path() -> anyhow::Result<PathBuf> {
    Ok(state_dir()?.join("service.version"))
}

/// Returns `true` if the given PID is alive and is an `orch serve` process.
pub fn pid_is_orch_serve(pid: u32) -> bool {
    process_args(pid)
        .as_deref()
        .is_some_and(command_line_is_orch_serve)
}

/// Find all PIDs of running `orch serve` processes.
pub fn find_orch_serve_pids(exclude_self: bool) -> Vec<u32> {
    let output = Command::new("pgrep").args(["-x", "orch"]).output().ok();

    let self_pid = process::id();
    match output {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .filter(|pid| !exclude_self || *pid != self_pid)
            .filter(|pid| pid_is_orch_serve(*pid))
            .collect(),
        _ => Vec::new(),
    }
}

/// Make this process the only `orch serve`: stop the others, then create the orch directories.
/// Returns how many other processes it stopped
pub async fn prepare_serve(kill_timeout: Duration) -> u32 {
    let killed = kill_other_orch_serve_processes(kill_timeout);
    if let Err(e) = init_dirs().await {
        tracing::warn!("failed to initialize orch directories: {e}");
    }
    killed
}

/// Send SIGTERM to other running `orch serve` processes, then SIGKILL stragglers.
pub fn kill_other_orch_serve_processes(timeout: Duration) -> u32 {
    let others = find_orch_serve_pids(true);
    if others.is_empty() {
        return 0;
    }

    for pid in &others {
        tracing::info!(pid, "sending SIGTERM to stale orch serve process");
        send_signal(*pid, "TERM");
    }

    let mut remaining = wait_for_orch_serve_exit(others.clone(), timeout);
    for pid in &remaining {
        tracing::warn!(pid, "stale orch serve ignored SIGTERM; sending SIGKILL");
        send_signal(*pid, "KILL");
    }

    remaining = wait_for_orch_serve_exit(remaining, Duration::from_secs(1));
    for pid in &remaining {
        tracing::error!(pid, "stale orch serve survived SIGKILL");
    }

    u32::try_from(others.len() - remaining.len()).unwrap_or(u32::MAX)
}

fn process_args(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|args| !args.is_empty())
}

fn command_line_is_orch_serve(cmdline: &str) -> bool {
    let mut args = cmdline.split_whitespace();
    let Some(program) = args.next() else {
        return false;
    };
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "orch")
        && args.any(|arg| arg == "serve")
}

fn send_signal(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .output();
}

fn wait_for_orch_serve_exit(mut pids: Vec<u32>, timeout: Duration) -> Vec<u32> {
    let start = Instant::now();
    while start.elapsed() < timeout && !pids.is_empty() {
        thread::sleep(Duration::from_millis(200));
        pids.retain(|pid| pid_is_orch_serve(*pid));
    }
    pids
}

/// Get the path to the worktrees directory (~/.orch/worktrees/).
pub fn worktrees_dir() -> anyhow::Result<PathBuf> {
    home_subdir("worktrees")
}

/// Get the path to the contexts directory (~/.orch/contexts/).
pub fn contexts_dir() -> anyhow::Result<PathBuf> {
    home_subdir("contexts")
}

/// Get the path to the projects directory (~/.orch/projects/).
pub fn projects_dir() -> anyhow::Result<PathBuf> {
    home_subdir("projects")
}

/// Get the per-repo state directory: `~/.orch/state/{owner}/{repo}/`.
///
/// Falls back to the flat `~/.orch/state/` if no repo is configured.
pub fn repo_state_dir(repo: &str) -> anyhow::Result<PathBuf> {
    let state = state_dir()?;
    let dir = state.join(repo.replace('/', path::MAIN_SEPARATOR_STR));
    ensure_dir(&dir)?;
    Ok(dir)
}

fn task_dir_path(state: &Path, repo: &str, task_id: &str) -> PathBuf {
    state
        .join(repo.replace('/', path::MAIN_SEPARATOR_STR))
        .join("tasks")
        .join(task_id)
}

fn task_attempt_dir_path(state: &Path, repo: &str, task_id: &str, attempt: u32) -> PathBuf {
    task_dir_path(state, repo, task_id)
        .join("attempts")
        .join(attempt.to_string())
}

/// Get the per-task directory: `~/.orch/state/{owner}/{repo}/tasks/{id}/`.
///
/// Creates the directory on demand.
pub fn task_dir(repo: &str, task_id: &str) -> anyhow::Result<PathBuf> {
    let dir = task_dir_path(&state_dir()?, repo, task_id);
    ensure_dir(&dir)?;
    Ok(dir)
}

/// Async version of [`task_dir`] — uses `tokio::fs::create_dir_all` to avoid
/// blocking the Tokio executor when creating a new directory.
pub async fn task_dir_async(repo: &str, task_id: &str) -> anyhow::Result<PathBuf> {
    let dir = task_dir_path(&state_dir()?, repo, task_id);
    fs::create_dir_all(&dir).await?;
    Ok(dir)
}

/// Get the per-task attempt directory: `~/.orch/state/{owner}/{repo}/tasks/{id}/attempts/{n}/`.
///
/// Creates the directory on demand.
pub fn task_attempt_dir(repo: &str, task_id: &str, attempt: u32) -> anyhow::Result<PathBuf> {
    let dir = task_attempt_dir_path(&state_dir()?, repo, task_id, attempt);
    ensure_dir(&dir)?;
    Ok(dir)
}

/// Async version of [`task_attempt_dir`] — uses `tokio::fs::create_dir_all` to
/// avoid blocking the Tokio executor when creating a new directory.
pub async fn task_attempt_dir_async(
    repo: &str,
    task_id: &str,
    attempt: u32,
) -> anyhow::Result<PathBuf> {
    let dir = task_attempt_dir_path(&state_dir()?, repo, task_id, attempt);
    fs::create_dir_all(&dir).await?;
    Ok(dir)
}

/// Pre-create all standard orch directories using async I/O.
///
/// Call once at engine startup before the Tokio thread pool is busy so that
/// subsequent synchronous callers of [`orch_home`], [`state_dir`], etc. find
/// the directories already present and their `create_dir_all` calls become
/// fast no-ops (a single `stat` syscall on an existing path).
pub async fn init_dirs() -> anyhow::Result<()> {
    let home = orch_home()?;
    fs::create_dir_all(&home).await?;
    for name in ["state", "worktrees", "contexts", "projects"] {
        fs::create_dir_all(home.join(name)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Helper to set ORCH_HOME to a temp dir for the duration of a test.
    ///
    /// Returns the temp dir (keep alive for the test) and the previous value of
    /// ORCH_HOME so the caller can restore it in the test teardown.
    fn with_temp_orch_home() -> (TempDir, Option<String>) {
        let temp = TempDir::new().unwrap();
        let orch_home = temp.path().join(".orch");
        std_fs::create_dir_all(&orch_home).unwrap();
        let prev = env::var("ORCH_HOME").ok();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", &orch_home) };
        (temp, prev)
    }

    fn restore_orch_home(prev: Option<String>) {
        match prev {
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            Some(v) => unsafe { env::set_var("ORCH_HOME", v) },
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            None => unsafe { env::remove_var("ORCH_HOME") },
        }
    }

    #[test]
    fn test_orch_home_env_override() {
        let temp = TempDir::new().unwrap();
        let custom_dir = temp.path().join(".orch-custom");
        let prev = env::var("ORCH_HOME").ok();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", &custom_dir) };

        let result = orch_home().unwrap();
        assert_eq!(result, custom_dir);
        assert!(result.exists());

        restore_orch_home(prev);
    }

    #[test]
    fn test_task_dir_creates_path() {
        // Use ORCH_HOME so we don't touch the developer's real home dir.
        let (_temp, prev) = with_temp_orch_home();

        let dir = task_dir("test-owner/test-repo", "42").unwrap();
        assert!(dir.exists());
        assert!(dir.ends_with("test-owner/test-repo/tasks/42"));

        restore_orch_home(prev);
    }

    #[test]
    fn test_task_attempt_dir_creates_path() {
        // Use ORCH_HOME so we don't touch the developer's real home dir.
        let (_temp, prev) = with_temp_orch_home();

        let dir = task_attempt_dir("test-owner/test-repo", "42", 1).unwrap();
        assert!(dir.exists());
        assert!(dir.ends_with("test-owner/test-repo/tasks/42/attempts/1"));

        restore_orch_home(prev);
    }

    #[test]
    fn test_repo_state_dir_separates_repos() {
        let (_temp, prev) = with_temp_orch_home();

        let dir_a = repo_state_dir("owner/repo-a").unwrap();
        let dir_b = repo_state_dir("owner/repo-b").unwrap();
        assert_ne!(dir_a, dir_b);

        restore_orch_home(prev);
    }

    #[test]
    fn home_subdirs_live_under_orch_home_and_are_created() {
        let (_temp, prev) = with_temp_orch_home();
        let home = orch_home().unwrap();
        let dirs = [
            ("state", state_dir().unwrap()),
            ("worktrees", worktrees_dir().unwrap()),
            ("contexts", contexts_dir().unwrap()),
            ("projects", projects_dir().unwrap()),
        ];
        for (name, dir) in dirs {
            assert_eq!(dir, home.join(name), "{name}");
            assert!(dir.is_dir(), "{name}");
        }
        restore_orch_home(prev);
    }

    #[tokio::test]
    async fn init_dirs_creates_the_standard_subdirectories() {
        let (_temp, prev) = with_temp_orch_home();
        init_dirs().await.unwrap();
        let home = orch_home().unwrap();
        for name in ["state", "worktrees", "contexts", "projects"] {
            assert!(home.join(name).is_dir(), "{name}");
        }
        restore_orch_home(prev);
    }

    #[tokio::test]
    async fn task_dir_async_matches_task_dir() {
        let (_temp, prev) = with_temp_orch_home();
        let sync = task_dir("owner/repo", "9").unwrap();
        let async_dir = task_dir_async("owner/repo", "9").await.unwrap();
        assert_eq!(sync, async_dir);
        assert!(async_dir.ends_with("owner/repo/tasks/9"));
        restore_orch_home(prev);
    }

    #[tokio::test]
    async fn task_attempt_dir_async_matches_task_attempt_dir() {
        let (_temp, prev) = with_temp_orch_home();
        let sync = task_attempt_dir("owner/repo", "9", 2).unwrap();
        let async_dir = task_attempt_dir_async("owner/repo", "9", 2).await.unwrap();
        assert_eq!(sync, async_dir);
        assert!(async_dir.ends_with("owner/repo/tasks/9/attempts/2"));
        restore_orch_home(prev);
    }

    #[test]
    fn pid_is_orch_serve_returns_false_for_nonexistent_pid() {
        assert!(!pid_is_orch_serve(99999));
    }

    #[test]
    fn command_line_is_orch_serve_matches_real_invocations() {
        assert!(command_line_is_orch_serve("/opt/homebrew/bin/orch serve"));
        assert!(command_line_is_orch_serve(
            "/opt/homebrew/Cellar/orch/0.73.18/bin/orch serve --foreground"
        ));
        assert!(!command_line_is_orch_serve("/opt/homebrew/bin/orch -V"));
        assert!(!command_line_is_orch_serve("/bin/sh -c orch serve"));
        assert!(!command_line_is_orch_serve("/tmp/not-orch serve"));
    }

    #[test]
    fn find_orch_serve_pids_does_not_panic() {
        let pids = find_orch_serve_pids(false);
        assert!(pids.iter().all(|pid| pid_is_orch_serve(*pid)));
    }

    #[test]
    fn find_orch_serve_pids_excludes_self() {
        let self_pid = process::id();
        let pids = find_orch_serve_pids(true);
        assert!(!pids.contains(&self_pid));
    }
}
