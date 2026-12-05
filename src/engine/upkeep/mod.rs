//! The daily cleanup of this machine's orch home: old template build output, old task artifacts,
//! templates of projects that left the config and free database pages, see docs/content/docs/cow-worktrees.md

mod artifacts;
mod templates;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::task;
use tokio::time;

use crate::config;
use crate::engine::git::trash;
use crate::engine::git::worktree::project_name;
use crate::store::TaskStore;
use crate::sys::home;

const DAY: Duration = Duration::from_hours(24);
// The first pass waits for startup work to settle
const FIRST_PASS_DELAY: Duration = Duration::from_mins(10);
const CHECK_EVERY: Duration = Duration::from_hours(1);
// Its mtime is the last pass, so a restart does not run a pass again the same day
const STAMP_FILE: &str = "upkeep.last";
const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

// Paths already named in the log as left by a project that is not in the config
static LOGGED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

/// What the cleanup removes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A build unit in a template that no build used for `template_artifact_days`
    TemplateArtifact,
    /// A template still over `template_max_gb`, which git-cow makes again from the default branch
    TemplateRebuild,
    /// A template of a project that is not in the config
    UnconfiguredTemplate,
    /// A file or folder of a task done for `task_artifact_days`
    TaskArtifact,
    /// The folder of a task the store no longer has
    MissingTask,
}

/// The ages and the size limit, from the `cleanup.*` config keys
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub template_artifact_days: u64,
    pub template_max_bytes: u64,
    pub task_artifact_days: u64,
    pub unconfigured_days: u64,
}

/// One path the cleanup removes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub path: PathBuf,
    /// The template or task folder the path belongs to
    pub scope: PathBuf,
    pub bytes: u64,
}

/// The configured projects, by template name and by repo
#[derive(Debug, Clone, Default)]
pub struct Configured {
    pub names: HashSet<String>,
    pub repos: HashSet<String>,
}

/// What a pass removes. A dry run prints it, a real run hands it to [`execute`]
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    pub removed: usize,
    pub bytes: u64,
    /// Entries left for the next pass: a template in use, or a unit a build used since the plan
    pub skipped: usize,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::TemplateArtifact => "old template build output",
            Self::TemplateRebuild => "template over the size limit",
            Self::UnconfiguredTemplate => "template of a project not in the config",
            Self::TaskArtifact => "old task artifact",
            Self::MissingTask => "artifacts of a task that no longer exists",
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            template_artifact_days: 14,
            template_max_bytes: 50 * GIB,
            task_artifact_days: 30,
            unconfigured_days: 30,
        }
    }
}

impl Settings {
    pub fn from_config() -> Self {
        let d = Self::default();
        let num = |key: &str, default: u64| {
            config::get(key)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(default)
        };
        Self {
            template_artifact_days: num("cleanup.template_artifact_days", d.template_artifact_days),
            template_max_bytes: num("cleanup.template_max_gb", d.template_max_bytes / GIB)
                .saturating_mul(GIB),
            task_artifact_days: num("cleanup.task_artifact_days", d.task_artifact_days),
            unconfigured_days: num("cleanup.unconfigured_project_days", d.unconfigured_days),
        }
    }
}

impl Configured {
    /// None when the config names no project, so nothing counts as left by one
    pub fn from_config() -> Option<Self> {
        let paths = config::get_project_paths().ok()?;
        let repos: HashSet<String> = config::get_projects_with_paths()
            .ok()?
            .into_iter()
            .map(|(repo, _)| repo)
            .collect();
        if paths.is_empty() || repos.is_empty() {
            return None;
        }
        let names = paths.iter().map(|p| project_name(Path::new(p))).collect();
        Some(Self { names, repos })
    }
}

impl Plan {
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.bytes).sum()
    }
}

/// Run one pass now: plan, remove, give database pages back, and log one line
pub async fn run_pass(store: &TaskStore, settings: Settings) -> anyhow::Result<Outcome> {
    let state = home::state_dir()?;
    let configured = Configured::from_config();
    let plan = plan(
        store,
        &state,
        configured.as_ref(),
        settings,
        SystemTime::now(),
    )
    .await?;
    let done = execute(&plan, settings, SystemTime::now()).await;
    let idle = !store.has_active_runs().await?;
    let db = store.reclaim_free_pages(idle).await.unwrap_or_else(|e| {
        tracing::warn!(err = %e, "could not give free database pages back");
        0
    });
    tracing::info!(
        removed = done.removed,
        freed_mb = done.bytes / MIB,
        skipped = done.skipped,
        db_freed_mb = db / MIB,
        "home cleanup pass"
    );
    Ok(Outcome {
        bytes: done.bytes + db,
        ..done
    })
}

/// Run [`run_pass`] once a day on this machine, apart from the engine tick
pub fn spawn(store: Arc<TaskStore>) {
    tokio::spawn(async move {
        time::sleep(FIRST_PASS_DELAY).await;
        loop {
            if due() {
                stamp();
                if let Err(e) = run_pass(&store, Settings::from_config()).await {
                    tracing::warn!(err = %e, "home cleanup pass failed");
                }
            }
            time::sleep(CHECK_EVERY).await;
        }
    });
}

fn stamp_path() -> Option<PathBuf> {
    home::state_dir().ok().map(|s| s.join(STAMP_FILE))
}

fn due() -> bool {
    stamp_path()
        .and_then(|p| fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age >= DAY)
}

fn stamp() {
    if let Some(p) = stamp_path()
        && let Err(e) = fs::write(&p, b"")
    {
        tracing::debug!(err = %e, "could not write the home cleanup stamp");
    }
}

/// What a pass would remove under `state`, the orch state folder
pub async fn plan(
    store: &TaskStore,
    state: &Path,
    configured: Option<&Configured>,
    settings: Settings,
    now: SystemTime,
) -> anyhow::Result<Plan> {
    let tasks = store.task_ages().await?;
    let state = state.to_path_buf();
    let configured = configured.cloned();
    let entries = task::spawn_blocking(move || {
        let mut entries = templates::plan(
            &state.join("templates"),
            configured.as_ref(),
            settings,
            now,
        );
        entries.extend(artifacts::plan(
            &state,
            &tasks,
            configured.as_ref(),
            settings,
            now,
        ));
        entries
    })
    .await?;
    Ok(Plan { entries })
}

/// Remove what `plan` lists. A template in use and a unit a build used since the plan stay
pub async fn execute(plan: &Plan, settings: Settings, now: SystemTime) -> Outcome {
    let entries = plan.entries.clone();
    task::spawn_blocking(move || {
        let mut out = templates::execute(&entries, settings, now);
        let tasks = entries
            .iter()
            .filter(|e| matches!(e.kind, Kind::TaskArtifact | Kind::MissingTask));
        for e in tasks {
            match discard(&e.path) {
                Ok(()) => {
                    out.removed += 1;
                    out.bytes += e.bytes;
                }
                Err(err) => {
                    tracing::warn!(path = %e.path.display(), %err, "could not remove a task artifact");
                    out.skipped += 1;
                }
            }
        }
        out
    })
    .await
    .unwrap_or_default()
}

// Rename into the trash folder, or delete in place when that is on another volume
fn discard(path: &Path) -> io::Result<()> {
    if trash::move_aside_blocking(path).is_ok() {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// Name a path left by a project that is not in the config once per process
fn log_unconfigured(path: &Path, what: &str) {
    let first = LOGGED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(path.to_path_buf());
    if first {
        tracing::info!(path = %path.display(), "{what} of a project not in the config");
    }
}

fn days_ago(now: SystemTime, days: u64) -> SystemTime {
    now.checked_sub(DAY * u32::try_from(days).unwrap_or(u32::MAX))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Bytes on disk and the newest access or modification time under `path`, links not followed
fn usage(path: &Path) -> (u64, SystemTime) {
    let Ok(md) = fs::symlink_metadata(path) else {
        return (0, SystemTime::UNIX_EPOCH);
    };
    let mut newest = used_at(&md);
    if !md.is_dir() {
        return (disk_bytes(&md), newest);
    }
    let mut bytes = 0;
    if let Ok(rd) = fs::read_dir(path) {
        for child in rd.filter_map(Result::ok) {
            let (b, t) = usage(&child.path());
            bytes += b;
            newest = newest.max(t);
        }
    }
    (bytes, newest)
}

fn used_at(md: &fs::Metadata) -> SystemTime {
    let m = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    // A directory's atime moves whenever it is listed, the cleanup's own walk included
    if md.is_dir() {
        return m;
    }
    md.accessed().map_or(m, |a| a.max(m))
}

#[cfg(unix)]
fn disk_bytes(md: &fs::Metadata) -> u64 {
    md.blocks() * 512
}

#[cfg(not(unix))]
fn disk_bytes(md: &fs::Metadata) -> u64 {
    md.len()
}
