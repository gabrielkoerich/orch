//! Git worktree management for task execution.
//!
//! Each task runs in an isolated worktree to prevent conflicts.
//! Worktrees are stored at `~/.orch/worktrees/<project>/<branch>/`.

use crate::engine::git::git_ops;
use crate::engine::git::git_ops::RebaseOutcome;
use crate::engine::git::git_ops::StashRebaseOpts;
use crate::engine::git::trash;
use crate::github::http::GhHttp;
use crate::store;
use crate::store::TaskStore;
use crate::sys::cmd::CommandErrorContext;
use crate::sys::home;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::process::Command;
use tokio::task;

/// Result of worktree setup.
#[derive(Debug)]
pub struct WorktreeSetup {
    /// The directory where the agent will work
    pub work_dir: PathBuf,
    /// The branch name
    pub branch: String,
    /// The default branch of the repository
    pub default_branch: String,
    /// The main project directory (original, not worktree)
    pub main_project_dir: PathBuf,
}

/// Canonical project name used under `~/.orch/worktrees/`.
pub fn project_name(project_dir: &Path) -> String {
    project_dir
        .file_name()
        .map_or_else(
            || "project".to_string(),
            |s| s.to_string_lossy().to_string(),
        )
        .trim_end_matches(".git")
        .to_string()
}

/// Folder name of a project under `~/.orch/worktrees/` and `state/templates/`: `<owner>.<repo>`
/// for a repo slug, so two projects whose folders share a name never share a folder (#4349).
/// A GitHub owner has no dot, so the first dot splits the key. Without a slug, the folder name
pub fn project_key(repo: &str, project_dir: &Path) -> String {
    match repo.trim_end_matches(".git").split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            format!("{owner}.{name}")
        }
        _ => project_name(project_dir),
    }
}

/// Base worktrees directory for a project's new worktrees
pub fn project_worktrees_dir(repo: &str, project_dir: &Path) -> PathBuf {
    home::worktrees_dir()
        .unwrap_or_default()
        .join(project_key(repo, project_dir))
}

/// The folder older orch versions used, keyed by the project folder name alone. Other projects
/// with the same folder name share it, so check each worktree there with `belongs_to_other_repo`
pub fn legacy_worktrees_dir(project_dir: &Path) -> PathBuf {
    home::worktrees_dir()
        .unwrap_or_default()
        .join(project_name(project_dir))
}

/// The worktree folders of a project, in its own folder and in the legacy folder. A folder in the
/// legacy folder that points at another repository is left out
pub async fn list_project_worktrees(
    repo: &str,
    project_dir: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let own = project_worktrees_dir(repo, project_dir);
    let legacy = legacy_worktrees_dir(project_dir);
    let mut worktrees = list_dirs(&own).await?;
    if legacy != own {
        for wt in list_dirs(&legacy).await? {
            if belongs_to_other_repo(&wt, project_dir).await {
                tracing::debug!(worktree = %wt.display(), repo, "worktree of another repository in the shared folder, skipping");
                continue;
            }
            worktrees.push(wt);
        }
    }
    Ok(worktrees)
}

async fn list_dirs(base: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    if fs::metadata(base).await.is_err() {
        return Ok(dirs);
    }
    let mut entries = fs::read_dir(base).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.metadata().await.is_ok_and(|m| m.is_dir()) {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// The git common dir a worktree folder points at, read from its `.git` file without running git,
/// so a worktree whose gitdir is gone still names its repository. None for a `.git` directory or
/// a folder with no `.git`
pub async fn worktree_common_dir(wt: &Path) -> Option<PathBuf> {
    let git = wt.join(".git");
    if !fs::symlink_metadata(&git).await.ok()?.is_file() {
        return None;
    }
    let content = fs::read_to_string(&git).await.ok()?;
    let gitdir = content.lines().next()?.strip_prefix("gitdir:")?.trim();
    let gitdir = wt.join(gitdir);
    let common = if let Ok(rel) = fs::read_to_string(gitdir.join("commondir")).await {
        gitdir.join(rel.trim())
    } else {
        // Without the gitdir, its path is `<common>/worktrees/<name>`
        let parent = gitdir.parent()?;
        if parent.file_name()? != "worktrees" {
            return None;
        }
        parent.parent()?.to_path_buf()
    };
    Some(canonical(&common).await)
}

/// The git common dir of a repository, its `.git` directory or the bare clone
pub async fn repo_common_dir(repo_root: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output_with_context()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if dir.is_empty() {
        return None;
    }
    Some(canonical(Path::new(&dir)).await)
}

/// Whether `wt` is a worktree of a repository other than `repo_root`. False when either side is
/// unknown, so a folder with a broken `.git` file stays cleanup's to remove
pub async fn belongs_to_other_repo(wt: &Path, repo_root: &Path) -> bool {
    let Some(theirs) = worktree_common_dir(wt).await else {
        return false;
    };
    repo_common_dir(repo_root)
        .await
        .is_some_and(|ours| ours != theirs)
}

// A path that does not exist yet keeps its lexical normalisation, so `a/b/../..` still compares
async fn canonical(path: &Path) -> PathBuf {
    if let Ok(p) = fs::canonicalize(path).await {
        return p;
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Extract a task ID from a worktree directory name.
pub fn task_id_from_worktree_name(name: &str) -> Option<String> {
    if let Some(rest) = name.strip_prefix("internal-") {
        let num = rest.split('-').next()?;
        return num.parse::<u64>().ok().map(|n| format!("internal:{n}"));
    }

    for prefix in ["gh-issue-", "gh-task-"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            let task_part = rest.split('-').next()?;
            if task_part == "internal" {
                let num = rest.split('-').nth(1)?;
                return num.parse::<u64>().ok().map(|n| format!("internal:{n}"));
            }
            return Some(task_part.to_string());
        }
    }

    None
}

/// A content conflict is for the agent when auto_merge already retried or a PR exists
pub fn keep_conflicted_rebase(merge_conflict_retries: i32, pr_number: Option<i32>) -> bool {
    merge_conflict_retries > 0 || pr_number.is_some()
}

/// Abort any rebase in progress for a worktree.
pub async fn abort_worktree_rebase(worktree_dir: &Path) {
    let _ = Command::new("git")
        .args(["rebase", "--abort"])
        .current_dir(worktree_dir)
        .output_with_context()
        .await;
}

/// Rebase a worktree on top of `origin/{default_branch}`.
///
/// Stashes any uncommitted changes before rebasing to avoid failing the
/// rebase due to "You have unstaged changes".  The stash is restored after
/// the rebase succeeds; on failure the stash is preserved for manual recovery.
pub async fn rebase_worktree_on_origin_main(
    worktree_dir: &Path,
    default_branch: &str,
) -> anyhow::Result<()> {
    let origin_branch = format!("origin/{default_branch}");

    match git_ops::stash_rebase_restore(worktree_dir, &origin_branch, StashRebaseOpts::default())
        .await?
    {
        RebaseOutcome::Succeeded | RebaseOutcome::Skipped(_) => Ok(()),
        RebaseOutcome::Failed(e) => {
            anyhow::bail!("git rebase {origin_branch} failed: {e}")
        }
    }
}

/// Generate a branch name from task ID and title.
///
/// Format: `internal-{id}-{slug}` for internal tasks, `gh-issue-{id}-{slug}` for external.
/// Slug is lowercase, non-alphanum→`-`, max 40 chars.
pub fn branch_name(task_id: &str, title: &str) -> String {
    let (prefix, sanitized_id) = if let Some(num) = task_id.strip_prefix("internal:") {
        ("internal", num.to_string())
    } else {
        ("gh-issue", sanitize_task_id(task_id))
    };

    let raw: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();

    // Collapse consecutive dashes and trim
    let mut slug = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for c in raw.chars() {
        if c == '-' {
            if !prev_dash {
                slug.push('-');
            }
            prev_dash = true;
        } else {
            slug.push(c);
            prev_dash = false;
        }
    }
    let slug = slug.trim_matches('-').to_string();

    // Truncate slug to 40 chars
    let slug = if slug.len() > 40 { &slug[..40] } else { &slug };
    let slug = slug.trim_end_matches('-');

    if slug.is_empty() {
        format!("{prefix}-{sanitized_id}")
    } else {
        format!("{prefix}-{sanitized_id}-{slug}")
    }
}

/// Replace characters in `task_id` that are not safe for branch/worktree names.
fn sanitize_task_id(task_id: &str) -> String {
    task_id.replace(':', "-")
}

/// Normalize a git ref output to a plain branch name.
///
/// Handles the various output formats that different git versions and
/// configurations can produce for remote HEAD refs:
/// - `origin/main` → `main`
/// - `refs/remotes/origin/main` → `main`
/// - `remotes/origin/main` → `main`
/// - `main` → `main`
fn normalize_branch_name(raw: &str) -> Option<String> {
    let branch = raw.trim();
    if branch.is_empty() {
        return None;
    }

    // Strip known prefixes in order of specificity.
    let cleaned = branch
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| branch.strip_prefix("remotes/origin/"))
        .or_else(|| branch.strip_prefix("refs/heads/"))
        .or_else(|| branch.strip_prefix("origin/"))
        .unwrap_or(branch);

    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.to_string())
}

/// Detect the default branch of a repository.
///
/// Tries multiple strategies and normalizes the result so callers always
/// receive a clean branch name like `"main"`, never a raw ref path.
pub async fn detect_default_branch(project_dir: &Path) -> String {
    // Strategy 1: symbolic-ref (fast, works when origin/HEAD is set).
    let symref = Command::new("git")
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    if let Ok(o) = &symref
        && o.status.success()
    {
        let raw = String::from_utf8_lossy(&o.stdout);
        if let Some(branch) = normalize_branch_name(&raw) {
            return branch;
        }
    }

    // Strategy 2: rev-parse --abbrev-ref (resolves symref to target).
    let revparse = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "refs/remotes/origin/HEAD"])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    if let Ok(o) = &revparse
        && o.status.success()
    {
        let raw = String::from_utf8_lossy(&o.stdout);
        if let Some(branch) = normalize_branch_name(&raw) {
            return branch;
        }
    }

    // Strategy 3: parse `git remote show origin` output.
    let remote_show = Command::new("git")
        .args(["remote", "show", "origin"])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    if let Ok(o) = &remote_show
        && o.status.success()
    {
        let stdout = String::from_utf8_lossy(&o.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("HEAD branch:")
                && let Some(branch) = trimmed.split(':').nth(1)
            {
                let branch = branch.trim();
                if !branch.is_empty() && branch != "(unknown)" {
                    return branch.to_string();
                }
            }
        }
    }

    tracing::warn!(
        project_dir = %project_dir.display(),
        "could not detect default branch from git, falling back to 'main'"
    );
    "main".to_string()
}

/// Resolve PROJECT_DIR to the main repo if it's inside a worktree.
///
/// This prevents nested worktrees when subtasks inherit a parent's worktree dir.
pub async fn resolve_main_repo(project_dir: &Path) -> PathBuf {
    let output = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    if let Ok(o) = output
        && o.status.success()
    {
        let stdout = String::from_utf8_lossy(&o.stdout);
        if let Some(first_line) = stdout.lines().next()
            && let Some(path) = first_line.strip_prefix("worktree ")
        {
            let main_path = PathBuf::from(path);
            if main_path != project_dir {
                tracing::info!(
                    worktree = %project_dir.display(),
                    main = %main_path.display(),
                    "resolved worktree to main repo"
                );
                return main_path;
            }
        }
    }

    project_dir.to_path_buf()
}

/// Resolve the starting point for creating a new local branch.
///
/// Preference order:
/// 1. `origin/<branch>` if it exists — cleanup kept the remote branch after
///    deleting the local one, so resume from the agent's committed work.
/// 2. `origin/<default_branch>` if it exists — anchors on the pushed tip of
///    the default branch so unpushed local commits in the operator's main
///    checkout don't leak into the worktree.
/// 3. `default_branch` as a last resort (no origin remote / never fetched).
pub(super) async fn resolve_branch_start_point(
    repo_root: &str,
    branch: &str,
    default_branch: &str,
) -> String {
    let verify = |reference: String| async move {
        Command::new("git")
            .args(["-C", repo_root, "rev-parse", "--verify", &reference])
            .output_with_context()
            .await
            .is_ok_and(|o| o.status.success())
    };

    let origin_branch_ref = format!("origin/{branch}");
    if verify(origin_branch_ref.clone()).await {
        return origin_branch_ref;
    }

    let origin_default_ref = format!("origin/{default_branch}");
    if verify(origin_default_ref.clone()).await {
        return origin_default_ref;
    }

    default_branch.to_string()
}

/// Validate that a worktree directory has a working gitdir link.
///
/// In a git worktree, `.git` is a file containing `gitdir: /path/to/.git/worktrees/<name>`.
/// Returns `false` when the `.git` file is missing or points to a non-existent gitdir,
/// indicating the worktree metadata is broken and the directory should be cleaned up.
pub async fn validate_worktree_gitdir(worktree_dir: &Path) -> bool {
    let git_file = worktree_dir.join(".git");
    // Use tokio::fs::metadata for async-safe existence check
    if fs::metadata(&git_file).await.is_err() {
        return false;
    }
    // In a linked worktree .git is a file; in the main repo it's a directory (always valid).
    if fs::metadata(&git_file).await.is_ok_and(|m| m.is_dir()) {
        return true;
    }

    let Ok(content) = fs::read_to_string(&git_file).await else {
        return false;
    };
    // Expected format: "gitdir: /absolute/path/to/.git/worktrees/<name>\n"
    // Use spawn_blocking for the final exists check on the resolved path
    if let Some(gitdir_path) = content
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir: "))
    {
        // Use async metadata for the gitdir check too.
        return fs::metadata(gitdir_path.trim())
            .await
            .is_ok_and(|m| m.is_dir());
    }
    false
}

/// Resolve the branch and worktree directory from a parent task, if available.
///
/// When a child task is created from a mention on a PR, it should work on the
/// parent task's branch so changes are committed to the existing PR rather than
/// a new one being opened.
#[expect(
    clippy::ref_option,
    reason = "the store helper it calls takes the store as &Option"
)]
async fn resolve_parent_branch(
    store: &Option<Arc<TaskStore>>,
    parent_id: Option<i64>,
    worktrees_base: &Path,
) -> Option<(String, PathBuf)> {
    let parent_id = parent_id?;
    let parent = store::opt_store_get_task_by_id(store, parent_id).await?;
    if parent.branch.is_empty() {
        return None;
    }
    let wt = if parent.worktree.is_empty() {
        worktrees_base.join(&parent.branch)
    } else {
        // Use async metadata to avoid blocking the reactor thread.
        let exists = fs::metadata(&parent.worktree)
            .await
            .is_ok_and(|m| m.is_dir());
        if exists {
            PathBuf::from(&parent.worktree)
        } else {
            worktrees_base.join(&parent.branch)
        }
    };
    tracing::info!(
        parent_id,
        branch = %parent.branch,
        worktree = %wt.display(),
        "child task inheriting parent branch"
    );
    Some((parent.branch, wt))
}

/// Set up a worktree for task execution.
///
/// Returns the working directory, branch name, and default branch.
pub async fn setup_worktree(
    task_id: &str,
    title: &str,
    project_dir: &Path,
    store: &Option<Arc<TaskStore>>,
    repo: &str,
) -> anyhow::Result<WorktreeSetup> {
    // Resolve to main repo (avoid nested worktrees)
    let main_dir = resolve_main_repo(project_dir).await;
    let default_branch = detect_default_branch(&main_dir).await;

    let worktrees_base = project_worktrees_dir(repo, &main_dir);
    fs::create_dir_all(&worktrees_base).await?;
    let legacy_base = legacy_worktrees_dir(&main_dir);

    // Check if we have a saved branch/worktree in store
    let task_record = store::opt_store_get_task(store, repo, task_id).await;
    let (saved_branch, saved_worktree, parent_id) =
        task_record.as_ref().map_or((None, None, None), |t| {
            (
                Some(t.branch.clone()),
                Some(t.worktree.clone()),
                t.parent_id,
            )
        });

    let mut force_fresh = false;
    if let (Some(store), Some(record)) = (store.as_ref(), task_record.as_ref()) {
        let key = store::worktree_refresh_key(record.id);
        if matches!(store.kv_get(&key).await, Ok(Some(_))) {
            let _ = store.kv_delete(&key).await;
            force_fresh = true;
            tracing::info!(
                task_id,
                "dependency merged, discarding the old worktree so the next run starts at the default branch"
            );
        }
    }

    let (branch_name_str, worktree_dir) = if force_fresh {
        if let Some(existing_dir) =
            find_project_worktree(&main_dir, &worktrees_base, &legacy_base, task_id).await
        {
            discard_worktree(&main_dir, &existing_dir).await;
        }
        if let Some(saved) = saved_worktree.as_ref().filter(|path| !path.is_empty()) {
            let saved_path = PathBuf::from(saved);
            if fs::metadata(&saved_path).await.is_ok() {
                discard_worktree(&main_dir, &saved_path).await;
            }
        }
        let bn = branch_name(task_id, title);
        (bn.clone(), worktrees_base.join(&bn))
    } else if let Some(ref saved) = saved_branch {
        if !saved.is_empty() {
            // Use spawn_blocking for blocking Path::exists call in async context
            let wt = match &saved_worktree {
                Some(wt) if !wt.is_empty() => {
                    let wt_str = wt.clone();
                    let exists = task::spawn_blocking(move || Path::new(&wt_str).exists())
                        .await
                        .unwrap_or(false);
                    if exists {
                        PathBuf::from(wt)
                    } else {
                        branch_dir(&main_dir, &worktrees_base, &legacy_base, saved).await
                    }
                }
                _ => branch_dir(&main_dir, &worktrees_base, &legacy_base, saved).await,
            };
            (saved.clone(), wt)
        } else if let Some((parent_branch, parent_wt)) =
            resolve_parent_branch(store, parent_id, &worktrees_base).await
        {
            // Child task with no saved branch: inherit parent's branch so we
            // commit onto the existing PR instead of opening a new one.
            (parent_branch, parent_wt)
        } else {
            let bn = branch_name(task_id, title);
            (bn.clone(), worktrees_base.join(&bn))
        }
    } else {
        // No store record — check parent branch, then existing worktree by prefix
        if let Some((parent_branch, parent_wt)) =
            resolve_parent_branch(store, parent_id, &worktrees_base).await
        {
            (parent_branch, parent_wt)
        } else {
            let existing =
                find_project_worktree(&main_dir, &worktrees_base, &legacy_base, task_id).await;
            if let Some(existing_dir) = existing {
                let bn = existing_dir
                    .file_name()
                    .filter(|n| !n.is_empty())
                    .map_or_else(
                        || branch_name(task_id, title),
                        |n| n.to_string_lossy().to_string(),
                    );
                tracing::info!(task_id, worktree = %existing_dir.display(), "found existing worktree");
                (bn, existing_dir)
            } else {
                let bn = branch_name(task_id, title);
                (bn.clone(), worktrees_base.join(&bn))
            }
        }
    };

    if branch_name_str.is_empty() {
        anyhow::bail!("empty branch name for task {task_id}");
    }

    // Abort a leftover rebase unless auto_merge left a content conflict for the agent
    // Use tokio::fs for async-safe existence check
    if fs::metadata(&worktree_dir).await.is_ok() {
        let keep_rebase = task_record
            .as_ref()
            .is_some_and(|t| keep_conflicted_rebase(t.merge_conflict_retries, t.pr_number))
            && git_ops::rebase_in_progress(&worktree_dir).await;
        if keep_rebase {
            tracing::info!(
                task_id,
                "keeping the conflicted rebase auto_merge left for the agent"
            );
        } else {
            let _ = Command::new("git")
                .args(["rebase", "--abort"])
                .current_dir(&worktree_dir)
                .output_with_context()
                .await;
        }

        // Check for a corrupted git index (e.g. "error: could not write index").
        // `git status` reads the index; a non-zero exit with index-related stderr
        // indicates corruption that will cause every subsequent git operation to
        // fail, leading to an infinite stuck-recovery loop.  When detected, nuke
        // the worktree and recreate it from scratch below.
        let index_ok = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&worktree_dir)
            .output_with_context()
            .await
            .is_ok_and(|o| o.status.success());

        if !index_ok {
            let stderr_hint = Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(&worktree_dir)
                .output_with_context()
                .await
                .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                .unwrap_or_default();
            tracing::warn!(
                task_id,
                worktree = %worktree_dir.display(),
                stderr = %stderr_hint,
                "corrupted worktree index detected — removing and recreating worktree"
            );
            discard_worktree(&main_dir, &worktree_dir).await;
        }
    }

    // Create worktree if it doesn't exist
    if fs::metadata(&worktree_dir).await.is_err() {
        tracing::info!(task_id, worktree = %worktree_dir.display(), "creating worktree");

        // Fetch latest so `origin/<default_branch>` (and any pre-existing
        // remote task branch) is fresh. We deliberately do NOT `git pull` on
        // the operator's checkout: branching from `origin/<default_branch>`
        // means unpushed local commits or in-progress work on `main` never
        // leak into the new worktree.
        let _ = git_ops::git()
            .await
            .args([
                "-C",
                &main_dir.to_string_lossy(),
                "fetch",
                "--prune",
                "origin",
            ])
            .output_with_context()
            .await;

        // Create local branch. Prefer `origin/<branch>` when it already exists
        // (recovery case: cleanup deleted local branch but kept the remote),
        // so the new worktree starts from the agent's committed work instead
        // of the default branch tip.
        let start_point = resolve_branch_start_point(
            &main_dir.to_string_lossy(),
            &branch_name_str,
            &default_branch,
        )
        .await;
        let _ = Command::new("git")
            .args([
                "-C",
                &main_dir.to_string_lossy(),
                "branch",
                &branch_name_str,
                &start_point,
            ])
            .output_with_context()
            .await;

        // Create worktree
        if let Some(parent) = worktree_dir.parent() {
            fs::create_dir_all(parent).await?;
        }

        let template_start = resolve_branch_start_point(
            &main_dir.to_string_lossy(),
            &default_branch,
            &default_branch,
        )
        .await;
        let cloned = super::cow::create_worktree(
            &main_dir,
            &project_key(repo, &main_dir),
            &worktree_dir,
            &branch_name_str,
            &template_start,
        )
        .await?;
        if cloned {
            tracing::info!(task_id, "worktree cloned with copy-on-write");
        }

        if !cloned {
            let output = Command::new("git")
                .args([
                    "-C",
                    &main_dir.to_string_lossy(),
                    "worktree",
                    "add",
                    &worktree_dir.to_string_lossy(),
                    &branch_name_str,
                ])
                .output_with_context()
                .await?;

            if !output.status.success() && fs::metadata(&worktree_dir).await.is_err() {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                // Retry: prune and recreate
                tracing::warn!(
                    task_id,
                    stdout = %stdout,
                    stderr = %stderr,
                    "worktree creation failed, retrying after prune"
                );

                let _ = Command::new("git")
                    .args(["-C", &main_dir.to_string_lossy(), "worktree", "prune"])
                    .output_with_context()
                    .await;

                let _ = Command::new("git")
                    .args([
                        "-C",
                        &main_dir.to_string_lossy(),
                        "branch",
                        "-D",
                        &branch_name_str,
                    ])
                    .output_with_context()
                    .await;

                let _ = Command::new("git")
                    .args([
                        "-C",
                        &main_dir.to_string_lossy(),
                        "branch",
                        &branch_name_str,
                        &start_point,
                    ])
                    .output_with_context()
                    .await;

                let retry_output = Command::new("git")
                    .args([
                        "-C",
                        &main_dir.to_string_lossy(),
                        "worktree",
                        "add",
                        &worktree_dir.to_string_lossy(),
                        &branch_name_str,
                    ])
                    .output_with_context()
                    .await;

                let mut retry_stdout = String::new();
                let mut retry_stderr = String::new();
                let mut retry_error = String::new();
                match retry_output {
                    Ok(output) => {
                        retry_stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                        retry_stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                        tracing::warn!(
                            task_id,
                            stdout = %retry_stdout,
                            stderr = %retry_stderr,
                            "worktree creation retry failed"
                        );
                    }
                    Err(err) => {
                        retry_error = err.to_string();
                        tracing::warn!(
                            task_id,
                            error = %retry_error,
                            "worktree creation retry failed to run"
                        );
                    }
                }

                if fs::metadata(&worktree_dir).await.is_err() {
                    anyhow::bail!(
                        "failed to create worktree at {} for task {} (stdout: {}, stderr: {}, retry stdout: {}, retry stderr: {}, retry error: {})",
                        worktree_dir.display(),
                        task_id,
                        stdout,
                        stderr,
                        retry_stdout,
                        retry_stderr,
                        retry_error
                    );
                }
            }
        }
    }

    // Link issue to branch via GitHub API (Development sidebar).
    // Must happen before the agent pushes — createLinkedBranch only works
    // for branches that don't yet exist on GitHub.
    if !task_id.starts_with("internal:")
        && let Ok(issue_num) = task_id.parse::<u64>()
        && let Ok(gh) = GhHttp::new()
    {
        match gh
            .link_issue_to_branch(repo, issue_num, &branch_name_str)
            .await
        {
            Ok(id) => {
                tracing::info!(task_id, branch = %branch_name_str, linked = %id, "linked issue to branch");
            }
            Err(e) => {
                tracing::debug!(task_id, error = %e, "failed to link issue to branch (non-fatal)");
            }
        }
    }

    // Save worktree info to store
    if let Err(e) = store::store_set_result(
        store,
        repo,
        task_id,
        &[
            (
                "worktree",
                serde_json::json!(worktree_dir.display().to_string()),
            ),
            ("branch", serde_json::json!(branch_name_str)),
        ],
    )
    .await
    {
        tracing::warn!(task_id, err = %e, "failed to save worktree info to store (non-fatal)");
    }

    tracing::info!(
        task_id,
        worktree = %worktree_dir.display(),
        branch = %branch_name_str,
        "worktree ready"
    );

    Ok(WorktreeSetup {
        work_dir: worktree_dir,
        branch: branch_name_str,
        default_branch,
        main_project_dir: main_dir,
    })
}

/// Find an existing worktree by task ID prefix.
// A rename into the trash is one file event, prune then drops the worktree's metadata
async fn discard_worktree(main_dir: &Path, worktree_dir: &Path) {
    if trash::move_aside(worktree_dir).await.is_err() {
        let _ = Command::new("git")
            .args([
                "-C",
                &main_dir.to_string_lossy(),
                "worktree",
                "remove",
                "--force",
                &worktree_dir.to_string_lossy(),
            ])
            .output_with_context()
            .await;
        if fs::metadata(worktree_dir).await.is_ok() {
            let _ = fs::remove_dir_all(worktree_dir).await;
        }
    }
    let _ = Command::new("git")
        .args(["-C", &main_dir.to_string_lossy(), "worktree", "prune"])
        .output_with_context()
        .await;
}

// The folder of `branch`, in the legacy folder when an older orch made it there for this project
async fn branch_dir(main_dir: &Path, base: &Path, legacy: &Path, branch: &str) -> PathBuf {
    let own = base.join(branch);
    let old = legacy.join(branch);
    if fs::metadata(&own).await.is_err()
        && fs::metadata(&old).await.is_ok()
        && !belongs_to_other_repo(&old, main_dir).await
    {
        return old;
    }
    own
}

// A task's worktree in the project's folder, then in the legacy folder when it is this project's
async fn find_project_worktree(
    main_dir: &Path,
    base: &Path,
    legacy: &Path,
    task_id: &str,
) -> Option<PathBuf> {
    if let Some(wt) = find_existing_worktree(base, task_id).await {
        return Some(wt);
    }
    if legacy == base || fs::metadata(legacy).await.is_err() {
        return None;
    }
    let wt = find_existing_worktree(legacy, task_id).await?;
    if belongs_to_other_repo(&wt, main_dir).await {
        tracing::debug!(task_id, worktree = %wt.display(), "worktree of another repository in the shared folder, skipping");
        return None;
    }
    Some(wt)
}

async fn find_existing_worktree(worktrees_base: &Path, task_id: &str) -> Option<PathBuf> {
    let (prefix_new, legacy_prefixes) = if let Some(num) = task_id.strip_prefix("internal:") {
        (
            format!("internal-{num}-"),
            vec![
                format!("gh-task-internal-{num}-"),
                format!("gh-issue-internal-{num}-"),
            ],
        )
    } else {
        let sanitized_id = sanitize_task_id(task_id);
        (
            format!("gh-issue-{sanitized_id}-"),
            vec![format!("gh-task-{sanitized_id}-")],
        )
    };

    let mut entries = match fs::read_dir(worktrees_base).await {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %worktrees_base.display(),
                "failed to read worktrees directory while searching for existing worktree"
            );
            return None;
        }
    };
    loop {
        let next_entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(e) => {
                // Log the error but continue scanning - a single entry error shouldn't stop us
                tracing::warn!(error = %e, "failed to read directory entry while searching for worktree");
                continue;
            }
        };

        let name = next_entry.file_name().to_string_lossy().to_string();
        let matches =
            name.starts_with(&prefix_new) || legacy_prefixes.iter().any(|p| name.starts_with(p));
        if matches {
            match next_entry.metadata().await {
                Ok(metadata) if metadata.is_dir() => return Some(next_entry.path()),
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = %next_entry.path().display(),
                        "failed to read metadata for candidate worktree entry"
                    );
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use futures::future;
    use tokio::time;

    use std::env;
    use std::fs as std_fs;
    use std::future::Future;
    use std::process;
    use std::time::Duration;

    use super::*;

    #[test]
    fn keep_conflicted_rebase_when_retries_or_pr() {
        assert!(keep_conflicted_rebase(1, None));
        assert!(keep_conflicted_rebase(0, Some(12)));
        assert!(keep_conflicted_rebase(2, Some(12)));
        assert!(!keep_conflicted_rebase(0, None));
    }

    #[test]
    fn project_key_names_the_owner_and_the_repo() {
        let dir = Path::new("/x/app");
        assert_eq!(project_key("owner-a/app", dir), "owner-a.app");
        assert_eq!(project_key("owner-b/app.git", dir), "owner-b.app");
        assert_ne!(
            project_key("owner-a/app", dir),
            project_key("owner-b/app", dir)
        );
        assert_eq!(project_key("", Path::new("/x/app.git")), "app");
        assert_eq!(project_key("a/b/c", dir), "app");
    }

    fn repo_with_worktree(name: &str, wt: &Path) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-b", "main"]);
        git(
            repo.path(),
            &[
                "-c",
                "user.email=t@t.com",
                "-c",
                "user.name=T",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git(
            repo.path(),
            &["worktree", "add", "-b", name, wt.to_str().unwrap()],
        );
        repo
    }

    #[tokio::test]
    async fn belongs_to_other_repo_tells_the_owner_of_a_worktree() {
        let shared = tempfile::tempdir().unwrap();
        let wt_a = shared.path().join("internal-1-a");
        let wt_b = shared.path().join("internal-2-b");
        let repo_a = repo_with_worktree("internal-1-a", &wt_a);
        let repo_b = repo_with_worktree("internal-2-b", &wt_b);

        assert!(!belongs_to_other_repo(&wt_a, repo_a.path()).await);
        assert!(belongs_to_other_repo(&wt_b, repo_a.path()).await);
        assert!(belongs_to_other_repo(&wt_a, repo_b.path()).await);

        // With its gitdir gone, the `.git` file still names the repository
        std_fs::remove_dir_all(repo_b.path().join(".git/worktrees/internal-2-b")).unwrap();
        assert!(belongs_to_other_repo(&wt_b, repo_a.path()).await);
        assert!(!belongs_to_other_repo(&wt_b, repo_b.path()).await);

        // A folder with no `.git` has no known owner
        let plain = shared.path().join("plain");
        std_fs::create_dir_all(&plain).unwrap();
        assert!(!belongs_to_other_repo(&plain, repo_a.path()).await);
    }

    /// Helper: run a git command in `dir`, panicking on failure.
    fn git(dir: &Path, args: &[&str]) {
        let mut cmd = process::Command::new("git");
        cmd.current_dir(dir);
        // Global commit.gpgsign calls the operator's signer (1Password)
        if args.first() == Some(&"commit") {
            cmd.args(["-c", "commit.gpgsign=false"]);
        }
        let out = cmd
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} failed to start: {e}"));
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// When `origin/<branch>` exists, `resolve_branch_start_point` should
    /// return `"origin/<branch>"` so that the worktree starts from the
    /// already-committed work, not from the default branch tip.
    #[tokio::test]
    async fn resolve_branch_start_point_prefers_remote_over_default() {
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);

        // Set up a working clone to push branches to the remote.
        let setup = tempfile::tempdir().unwrap();
        git(
            setup.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(setup.path(), &["config", "user.email", "t@t.com"]);
        git(setup.path(), &["config", "user.name", "T"]);

        // Initial commit on main.
        std_fs::write(setup.path().join("README.md"), "main").unwrap();
        git(setup.path(), &["add", "."]);
        git(setup.path(), &["commit", "-m", "init"]);
        git(setup.path(), &["push", "origin", "HEAD:main"]);

        // Feature branch with a distinct commit.
        git(
            setup.path(),
            &["checkout", "-b", "gh-issue-42-fix-login-bug"],
        );
        std_fs::write(setup.path().join("feature.txt"), "work").unwrap();
        git(setup.path(), &["add", "."]);
        git(setup.path(), &["commit", "-m", "feature work"]);
        git(
            setup.path(),
            &["push", "origin", "gh-issue-42-fix-login-bug"],
        );

        // Local repo: clone + fetch, but NO local branch (simulates cleanup
        // with keep_remote_branch=true where local branch was deleted).
        let local = tempfile::tempdir().unwrap();
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.email", "t@t.com"]);
        git(local.path(), &["config", "user.name", "T"]);
        git(local.path(), &["fetch", "--all"]);
        // Confirm the local branch does NOT exist; only the remote tracking ref.
        let has_local = process::Command::new("git")
            .args([
                "-C",
                local.path().to_str().unwrap(),
                "rev-parse",
                "--verify",
                "gh-issue-42-fix-login-bug",
            ])
            .output()
            .unwrap()
            .status
            .success();
        assert!(!has_local, "local branch should not exist before the test");

        let repo_root = local.path().to_str().unwrap();

        // With remote branch present → should prefer origin/<branch>.
        let start =
            resolve_branch_start_point(repo_root, "gh-issue-42-fix-login-bug", "main").await;
        assert_eq!(
            start, "origin/gh-issue-42-fix-login-bug",
            "should use remote branch as start point when origin/<branch> exists"
        );
    }

    /// When `origin/<branch>` does NOT exist but `origin/<default_branch>` does,
    /// `resolve_branch_start_point` should anchor on the remote default branch
    /// so unpushed local commits on `main` don't leak into the worktree.
    #[tokio::test]
    async fn resolve_branch_start_point_prefers_origin_default_over_local() {
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);

        let local = tempfile::tempdir().unwrap();
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.email", "t@t.com"]);
        git(local.path(), &["config", "user.name", "T"]);

        // Commit something so origin/main exists.
        std_fs::write(local.path().join("README.md"), "main").unwrap();
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "init"]);
        git(local.path(), &["push", "origin", "HEAD:main"]);
        git(local.path(), &["fetch", "--all"]);

        let repo_root = local.path().to_str().unwrap();

        // Branch "no-such-branch" has never been pushed, but origin/main exists.
        let start = resolve_branch_start_point(repo_root, "no-such-branch", "main").await;
        assert_eq!(
            start, "origin/main",
            "should anchor on origin/<default_branch> instead of local default"
        );
    }

    /// Capture stdout of a git command in `dir`.
    fn git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} failed to start: {e}"));
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// End-to-end guard for the operator-main-leak fix: when the operator's
    /// local `main` has commits that are not yet pushed, `setup_worktree`
    /// must branch from `origin/main` and produce a worktree whose HEAD is
    /// the pushed tip — never the local-only tip.
    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_anchors_on_origin_not_local_main() {
        // Isolate ORCH_HOME so the worktree lands in a temp dir.
        let orch_home_dir = tempfile::tempdir().unwrap();
        let prev_orch_home = env::var("ORCH_HOME").ok();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", orch_home_dir.path()) };

        // Bare "remote".
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);

        // Operator's project clone.
        let project = tempfile::tempdir().unwrap();
        git(
            project.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(project.path(), &["config", "user.email", "t@t.com"]);
        git(project.path(), &["config", "user.name", "T"]);

        // Pushed baseline on main.
        std_fs::write(project.path().join("README.md"), "pushed\n").unwrap();
        git(project.path(), &["add", "."]);
        git(project.path(), &["commit", "-m", "pushed baseline"]);
        git(project.path(), &["push", "origin", "HEAD:main"]);
        let pushed_sha = git_stdout(project.path(), &["rev-parse", "HEAD"]);

        // Ensure origin/HEAD is set so detect_default_branch resolves "main".
        git(project.path(), &["remote", "set-head", "origin", "main"]);

        // Operator's WIP: an unpushed local commit on top of main.
        std_fs::write(project.path().join("LOCAL_ONLY.md"), "unpushed\n").unwrap();
        git(project.path(), &["add", "."]);
        git(project.path(), &["commit", "-m", "local unpushed commit"]);
        let local_sha = git_stdout(project.path(), &["rev-parse", "HEAD"]);
        assert_ne!(
            pushed_sha, local_sha,
            "precondition: local main must be ahead of origin/main"
        );

        // Run setup_worktree for a fresh internal task (skips GitHub linking).
        let setup = setup_worktree(
            "internal:1",
            "leak guard",
            project.path(),
            &None,
            "test/repo",
        )
        .await
        .expect("setup_worktree should succeed");

        // Worktree must sit on the pushed tip, not the local-only tip.
        let wt_sha = git_stdout(&setup.work_dir, &["rev-parse", "HEAD"]);
        assert_eq!(
            wt_sha, pushed_sha,
            "worktree HEAD must equal origin/main, not local main"
        );
        assert_ne!(
            wt_sha, local_sha,
            "worktree must NOT include the operator's unpushed commit"
        );
        assert!(
            !setup.work_dir.join("LOCAL_ONLY.md").exists(),
            "unpushed-only file must not appear in the worktree"
        );

        // Restore ORCH_HOME.
        match prev_orch_home {
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            Some(v) => unsafe { env::set_var("ORCH_HOME", v) },
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            None => unsafe { env::remove_var("ORCH_HOME") },
        }
    }

    /// auto_merge leaves a conflicted rebase for the agent, dispatch must not abort it.
    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_keeps_the_conflicted_rebase_for_a_conflict_task() {
        let orch_home_dir = tempfile::tempdir().unwrap();
        let prev_orch_home = env::var("ORCH_HOME").ok();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", orch_home_dir.path()) };

        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        let project = tempfile::tempdir().unwrap();
        git(
            project.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(project.path(), &["config", "user.email", "t@t.com"]);
        git(project.path(), &["config", "user.name", "T"]);
        std_fs::write(project.path().join("f.txt"), "base\n").unwrap();
        git(project.path(), &["add", "."]);
        git(project.path(), &["commit", "-m", "base"]);
        git(project.path(), &["push", "origin", "HEAD:main"]);
        git(project.path(), &["remote", "set-head", "origin", "main"]);

        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let id = store
            .create_internal("test/repo", "conflict", "", "test", "1", None)
            .await
            .unwrap();
        let task_id = format!("internal:{id}");
        let opt = Some(Arc::clone(&store));

        let setup = setup_worktree(&task_id, "conflict", project.path(), &opt, "test/repo")
            .await
            .unwrap();
        let wt = setup.work_dir.clone();
        git(&wt, &["config", "user.email", "t@t.com"]);
        git(&wt, &["config", "user.name", "T"]);
        std_fs::write(wt.join("f.txt"), "agent\n").unwrap();
        git(&wt, &["commit", "-am", "agent change"]);
        git(&wt, &["push", "origin", "HEAD"]);

        // main moves on with a conflicting change, then the rebase stops on it
        std_fs::write(project.path().join("f.txt"), "main\n").unwrap();
        git(project.path(), &["commit", "-am", "main change"]);
        git(project.path(), &["push", "origin", "HEAD:main"]);
        git(&wt, &["fetch", "origin"]);
        let rebase = process::Command::new("git")
            .args(["rebase", "origin/main"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(!rebase.status.success(), "precondition: rebase conflicts");
        assert!(git_ops::rebase_in_progress(&wt).await);

        store.increment(id, "merge_conflict_retries").await.unwrap();

        setup_worktree(&task_id, "conflict", project.path(), &opt, "test/repo")
            .await
            .unwrap();
        git_ops::rebase_on_default(&wt, "main").await;
        assert!(
            git_ops::rebase_in_progress(&wt).await,
            "the rebase auto_merge left must survive dispatch"
        );

        match prev_orch_home {
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            Some(v) => unsafe { env::set_var("ORCH_HOME", v) },
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            None => unsafe { env::remove_var("ORCH_HOME") },
        }
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_keeps_the_conflicted_rebase_when_the_task_has_a_pr() {
        let orch_home_dir = tempfile::tempdir().unwrap();
        let prev_orch_home = env::var("ORCH_HOME").ok();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", orch_home_dir.path()) };

        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        let project = tempfile::tempdir().unwrap();
        git(
            project.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(project.path(), &["config", "user.email", "t@t.com"]);
        git(project.path(), &["config", "user.name", "T"]);
        std_fs::write(project.path().join("f.txt"), "base\n").unwrap();
        git(project.path(), &["add", "."]);
        git(project.path(), &["commit", "-m", "base"]);
        git(project.path(), &["push", "origin", "HEAD:main"]);
        git(project.path(), &["remote", "set-head", "origin", "main"]);

        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let id = store
            .create_internal("test/repo", "conflict", "", "test", "1", None)
            .await
            .unwrap();
        let task_id = format!("internal:{id}");
        let opt = Some(Arc::clone(&store));

        let setup = setup_worktree(&task_id, "conflict", project.path(), &opt, "test/repo")
            .await
            .unwrap();
        let wt = setup.work_dir.clone();
        git(&wt, &["config", "user.email", "t@t.com"]);
        git(&wt, &["config", "user.name", "T"]);
        std_fs::write(wt.join("f.txt"), "agent\n").unwrap();
        git(&wt, &["commit", "-am", "agent change"]);
        git(&wt, &["push", "origin", "HEAD"]);

        std_fs::write(project.path().join("f.txt"), "main\n").unwrap();
        git(project.path(), &["commit", "-am", "main change"]);
        git(project.path(), &["push", "origin", "HEAD:main"]);
        git(&wt, &["fetch", "origin"]);
        let rebase = process::Command::new("git")
            .args(["rebase", "origin/main"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(!rebase.status.success(), "precondition: rebase conflicts");
        assert!(git_ops::rebase_in_progress(&wt).await);

        store
            .set_fields(id, &[("pr_number", serde_json::json!(7))])
            .await
            .unwrap();

        setup_worktree(&task_id, "conflict", project.path(), &opt, "test/repo")
            .await
            .unwrap();
        git_ops::rebase_on_default(&wt, "main").await;
        assert!(
            git_ops::rebase_in_progress(&wt).await,
            "the rebase auto_merge left must survive dispatch when the task has a PR"
        );

        match prev_orch_home {
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            Some(v) => unsafe { env::set_var("ORCH_HOME", v) },
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            None => unsafe { env::remove_var("ORCH_HOME") },
        }
    }

    // A project checkout with a pushed `main` and a pushed `branch` holding `file`
    fn project_with_branch(branch: &str, file: &str) -> (tempfile::TempDir, tempfile::TempDir) {
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        let project = tempfile::tempdir().unwrap();
        git(
            project.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(project.path(), &["config", "user.email", "t@t.com"]);
        git(project.path(), &["config", "user.name", "T"]);
        std_fs::write(project.path().join("f.txt"), "base\n").unwrap();
        git(project.path(), &["add", "."]);
        git(project.path(), &["commit", "-m", "base"]);
        git(project.path(), &["push", "origin", "HEAD:main"]);
        git(project.path(), &["remote", "set-head", "origin", "main"]);
        git(project.path(), &["checkout", "-q", "-b", branch]);
        std_fs::write(project.path().join(file), "work\n").unwrap();
        git(project.path(), &["add", "."]);
        git(project.path(), &["commit", "-m", "work"]);
        git(project.path(), &["push", "origin", branch]);
        git(project.path(), &["checkout", "-q", "main"]);
        git(project.path(), &["branch", "-D", branch]);
        (remote, project)
    }

    // Runs `body` with ORCH_HOME in a temp dir, and with copy-on-write off when `cow` is false
    async fn with_orch_home<F: Future<Output = ()>>(cow: bool, body: impl FnOnce(PathBuf) -> F) {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        if !cow {
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            unsafe { env::set_var("ORCH_COW_WORKTREES", "0") };
        }
        body(home.path().to_path_buf()).await;
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_COW_WORKTREES") };
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    async fn resumes_a_saved_branch(cow: bool) {
        let (_remote, project) = project_with_branch("saved-br", "saved.txt");
        let dir = project.path().to_path_buf();
        with_orch_home(cow, |_| async move {
            let store = Arc::new(TaskStore::open_memory().await.unwrap());
            let id = store
                .create_internal("test/repo", "resume", "", "test", "1", None)
                .await
                .unwrap();
            store
                .set_fields(id, &[("branch", serde_json::json!("saved-br"))])
                .await
                .unwrap();
            let opt = Some(store);
            let setup =
                setup_worktree(&format!("internal:{id}"), "resume", &dir, &opt, "test/repo")
                    .await
                    .unwrap();
            assert_eq!(setup.branch, "saved-br");
            assert_eq!(
                git_stdout(&setup.work_dir, &["symbolic-ref", "--short", "HEAD"]),
                "saved-br"
            );
            assert!(setup.work_dir.join("saved.txt").exists());
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_resumes_a_saved_branch() {
        resumes_a_saved_branch(true).await;
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_resumes_a_saved_branch_with_a_plain_worktree() {
        resumes_a_saved_branch(false).await;
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_gives_a_child_task_its_parent_branch() {
        let (_remote, project) = project_with_branch("parent-br", "parent.txt");
        let dir = project.path().to_path_buf();
        with_orch_home(true, |_| async move {
            let store = Arc::new(TaskStore::open_memory().await.unwrap());
            let parent = store
                .create_internal("test/repo", "parent", "", "test", "1", None)
                .await
                .unwrap();
            store
                .set_fields(parent, &[("branch", serde_json::json!("parent-br"))])
                .await
                .unwrap();
            let child = store
                .create_internal("test/repo", "child", "", "test", "2", Some(parent))
                .await
                .unwrap();
            let opt = Some(store);
            let setup = setup_worktree(
                &format!("internal:{child}"),
                "child",
                &dir,
                &opt,
                "test/repo",
            )
            .await
            .unwrap();
            assert_eq!(setup.branch, "parent-br");
            assert_eq!(
                git_stdout(&setup.work_dir, &["symbolic-ref", "--short", "HEAD"]),
                "parent-br"
            );
            assert!(setup.work_dir.join("parent.txt").exists());
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn setup_worktree_falls_back_to_a_plain_worktree_on_a_new_branch() {
        let (_remote, project) = project_with_branch("other", "other.txt");
        let dir = project.path().to_path_buf();
        with_orch_home(false, |home| async move {
            let setup = setup_worktree("internal:7", "plain", &dir, &None, "test/repo")
                .await
                .unwrap();
            assert_eq!(
                git_stdout(&setup.work_dir, &["symbolic-ref", "--short", "HEAD"]),
                setup.branch
            );
            assert_eq!(
                std_fs::read_to_string(setup.work_dir.join("f.txt")).unwrap(),
                "base\n"
            );
            assert!(!setup.work_dir.join("other.txt").exists());
            assert!(!home.join("state/templates").exists());
        })
        .await;
    }

    /// When neither `origin/<branch>` nor `origin/<default_branch>` exist,
    /// fall back to the local default branch name as a last resort.
    #[tokio::test]
    async fn resolve_branch_start_point_falls_back_to_local_default() {
        let local = tempfile::tempdir().unwrap();
        git(local.path(), &["init"]);
        git(local.path(), &["config", "user.email", "t@t.com"]);
        git(local.path(), &["config", "user.name", "T"]);
        git(local.path(), &["checkout", "-b", "main"]);
        std_fs::write(local.path().join("README.md"), "main").unwrap();
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "init"]);

        let repo_root = local.path().to_str().unwrap();

        // No remote at all → fall back to "main".
        let start = resolve_branch_start_point(repo_root, "no-such-branch", "main").await;
        assert_eq!(
            start, "main",
            "should fall back to local default_branch when no remote refs exist"
        );
    }

    #[test]
    fn branch_name_basic() {
        let name = branch_name("42", "Fix login bug");
        assert_eq!(name, "gh-issue-42-fix-login-bug");
    }

    #[test]
    fn branch_name_internal_task() {
        let name = branch_name("internal:8", "Fix login bug");
        assert_eq!(name, "internal-8-fix-login-bug");
    }

    #[test]
    fn branch_name_special_chars() {
        let name = branch_name("7", "Add OAuth2/OIDC (Google & GitHub)");
        assert_eq!(name, "gh-issue-7-add-oauth2-oidc-google-github");
    }

    #[test]
    fn branch_name_truncates_long_slug() {
        let title =
            "This is a very long task title that should be truncated to forty characters maximum";
        let name = branch_name("1", title);
        // slug part should be max 40 chars
        let slug = name.strip_prefix("gh-issue-1-").unwrap();
        assert!(slug.len() <= 40, "slug length {} > 40", slug.len());
    }

    #[test]
    fn branch_name_trims_trailing_dashes() {
        let name = branch_name("5", "Fix bug---");
        assert!(
            !name.ends_with('-'),
            "branch name should not end with dash: {name}"
        );
    }

    #[test]
    fn branch_name_empty_title() {
        let name = branch_name("99", "");
        assert_eq!(name, "gh-issue-99");
    }

    #[test]
    fn branch_name_empty_title_internal() {
        let name = branch_name("internal:99", "");
        assert_eq!(name, "internal-99");
    }

    #[test]
    fn branch_name_all_special_chars() {
        let name = branch_name("10", "--- ??? ---");
        assert_eq!(name, "gh-issue-10");
        assert_ne!(name, "");
    }

    #[test]
    fn branch_name_chinese_chars_no_panic() {
        let name = branch_name("265", "implement 用户认证 user auth");
        assert!(name.starts_with("gh-issue-265-"));
        assert_ne!(name, "");
        let slug = name.strip_prefix("gh-issue-265-").unwrap();
        assert!(slug.len() <= 40, "slug too long: {}", slug.len());
        assert!(slug.is_ascii(), "slug contains non-ASCII: {slug}");
    }

    #[test]
    fn task_id_from_worktree_name_parses_issue_branches() {
        assert_eq!(
            task_id_from_worktree_name("gh-issue-42-fix-login"),
            Some("42".to_string())
        );
        assert_eq!(
            task_id_from_worktree_name("gh-task-42-fix-login"),
            Some("42".to_string())
        );
    }

    #[test]
    fn task_id_from_worktree_name_parses_internal_branches() {
        assert_eq!(
            task_id_from_worktree_name("internal-8-fix-login"),
            Some("internal:8".to_string())
        );
        assert_eq!(
            task_id_from_worktree_name("gh-issue-internal-8-fix-login"),
            Some("internal:8".to_string())
        );
    }

    #[test]
    fn task_id_from_worktree_name_returns_none_for_unknown_names() {
        assert!(task_id_from_worktree_name("random-worktree").is_none());
    }

    #[test]
    fn branch_name_emoji_no_panic() {
        let name = branch_name("265", "fix 🚀 deployment pipeline 🔥");
        assert!(name.starts_with("gh-issue-265-"));
        let slug = name.strip_prefix("gh-issue-265-").unwrap();
        assert!(slug.is_ascii(), "slug contains non-ASCII: {slug}");
    }

    #[test]
    fn branch_name_all_non_ascii_falls_back_to_task_id() {
        let name = branch_name("265", "用户认证 실행 тест");
        assert_eq!(name, "gh-issue-265");
    }

    #[tokio::test]
    async fn find_existing_worktree_returns_none_for_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find_existing_worktree(dir.path(), "42").await.is_none());
    }

    #[tokio::test]
    async fn find_existing_worktree_matches_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = dir.path().join("gh-issue-42-fix-login-bug");
        fs::create_dir(&wt_dir).await.unwrap();

        let result = find_existing_worktree(dir.path(), "42").await;
        assert_eq!(result, Some(wt_dir));
    }

    #[tokio::test]
    async fn find_existing_worktree_matches_internal_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = dir.path().join("internal-8-fix");
        fs::create_dir(&wt_dir).await.unwrap();

        let result = find_existing_worktree(dir.path(), "internal:8").await;
        assert_eq!(result, Some(wt_dir));
    }

    #[tokio::test]
    async fn find_existing_worktree_matches_legacy_gh_task_prefix() {
        // Old worktrees created before the rename should still be found
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = dir.path().join("gh-task-internal-8-fix");
        fs::create_dir(&wt_dir).await.unwrap();

        let result = find_existing_worktree(dir.path(), "internal:8").await;
        assert_eq!(result, Some(wt_dir));
    }

    #[tokio::test]
    async fn find_existing_worktree_matches_legacy_external_prefix() {
        // Old external worktrees with gh-task- prefix should still be found
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = dir.path().join("gh-task-42-fix-login-bug");
        fs::create_dir(&wt_dir).await.unwrap();

        let result = find_existing_worktree(dir.path(), "42").await;
        assert_eq!(result, Some(wt_dir));
    }

    #[tokio::test]
    async fn find_existing_worktree_ignores_other_tasks() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("gh-issue-43-other-task"))
            .await
            .unwrap();

        assert!(find_existing_worktree(dir.path(), "42").await.is_none());
    }

    // --- resolve_parent_branch tests ---

    /// No store → always returns None.
    #[tokio::test]
    async fn resolve_parent_branch_no_store_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = resolve_parent_branch(&None, Some(1), dir.path()).await;
        assert!(result.is_none());
    }

    /// parent_id = None → always returns None regardless of store.
    #[tokio::test]
    async fn resolve_parent_branch_no_parent_id_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = resolve_parent_branch(&None, None, dir.path()).await;
        assert!(result.is_none());
    }

    /// Parent exists but has empty branch → returns None so child gets its own branch.
    #[tokio::test]
    async fn resolve_parent_branch_empty_parent_branch_returns_none() {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let store = Arc::new(TaskStore::open_single(&db_path).await.unwrap());

        // Create parent task — branch defaults to empty string
        let parent_id = store
            .create_internal("owner/repo", "parent task", "", "issue", "99", None)
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store_opt = Some(store);
        let result = resolve_parent_branch(&store_opt, Some(parent_id), dir.path()).await;
        assert!(result.is_none());
    }

    /// Parent has a branch set → child inherits that branch and worktree path.
    #[tokio::test]
    async fn resolve_parent_branch_returns_parent_branch_and_worktree() {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let store = Arc::new(TaskStore::open_single(&db_path).await.unwrap());

        // Create parent task and set its branch
        let parent_id = store
            .create_internal("owner/repo", "parent task", "", "issue", "99", None)
            .await
            .unwrap();
        store
            .set_fields(
                parent_id,
                &[("branch", serde_json::json!("gh-issue-99-parent-task"))],
            )
            .await
            .unwrap();

        let worktrees_base = tempfile::tempdir().unwrap();
        let store_opt = Some(store);
        let result =
            resolve_parent_branch(&store_opt, Some(parent_id), worktrees_base.path()).await;

        let (branch, wt) = result.expect("should return parent branch");
        assert_eq!(branch, "gh-issue-99-parent-task");
        assert_eq!(wt, worktrees_base.path().join("gh-issue-99-parent-task"));
    }

    /// When parent has both branch and a worktree path that exists, use the worktree path.
    #[tokio::test]
    async fn resolve_parent_branch_prefers_existing_worktree_path() {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let store = Arc::new(TaskStore::open_single(&db_path).await.unwrap());

        let worktrees_base = tempfile::tempdir().unwrap();
        // Create the parent worktree directory
        let parent_wt_dir = worktrees_base.path().join("custom-worktree-path");
        fs::create_dir_all(&parent_wt_dir).await.unwrap();

        let parent_id = store
            .create_internal("owner/repo", "parent task", "", "issue", "99", None)
            .await
            .unwrap();
        store
            .set_fields(
                parent_id,
                &[
                    ("branch", serde_json::json!("gh-issue-99-parent-task")),
                    (
                        "worktree",
                        serde_json::json!(parent_wt_dir.to_string_lossy().as_ref()),
                    ),
                ],
            )
            .await
            .unwrap();

        let store_opt = Some(store);
        let result =
            resolve_parent_branch(&store_opt, Some(parent_id), worktrees_base.path()).await;

        let (branch, wt) = result.expect("should return parent branch");
        assert_eq!(branch, "gh-issue-99-parent-task");
        assert_eq!(wt, parent_wt_dir);
    }

    /// Regression test: concurrent calls to list_project_worktrees and
    /// validate_worktree_gitdir should not starve the Tokio worker thread
    /// pool. This was broken by blocking Path::exists/is_dir calls in async
    /// functions (issue #2467).
    #[tokio::test]
    async fn concurrent_worktree_checks_no_starvation() {
        let temp_dir = tempfile::tempdir().unwrap();
        let worktrees_base = temp_dir.path().join("worktrees");
        fs::create_dir_all(&worktrees_base).await.unwrap();

        // Create a fake worktree with valid gitdir
        let wt_dir = worktrees_base.join("gh-issue-123-test");
        fs::create_dir_all(&wt_dir).await.unwrap();
        // Create .git as a file pointing to a real directory (worktree link)
        let gitdir_target = temp_dir
            .path()
            .join(".git")
            .join("worktrees")
            .join("gh-issue-123-test");
        fs::create_dir_all(&gitdir_target).await.unwrap();
        let git_file = wt_dir.join(".git");
        fs::write(&git_file, format!("gitdir: {}\n", gitdir_target.display()))
            .await
            .unwrap();

        // Spawn many concurrent tasks - if any use blocking calls, they'll
        // block the worker thread and cause timeout or deadlock.
        let handles: Vec<_> = (0..20)
            .map(|i| {
                let wb = worktrees_base.clone();
                let wd = wt_dir.clone();
                tokio::spawn(async move {
                    if i % 2 == 0 {
                        list_project_worktrees("", &wb).await.ok();
                    } else {
                        validate_worktree_gitdir(&wd).await;
                    }
                })
            })
            .collect();

        // Wait with timeout to detect starvation
        let results = time::timeout(Duration::from_secs(10), async {
            future::join_all(handles).await
        })
        .await;

        assert!(
            results.is_ok(),
            "concurrent worktree checks timed out (starvation?)"
        );
    }

    // --- normalize_branch_name tests ---

    #[test]
    fn normalize_branch_name_strips_origin_prefix() {
        assert_eq!(
            normalize_branch_name("origin/main"),
            Some("main".to_string())
        );
        assert_eq!(
            normalize_branch_name("origin/develop"),
            Some("develop".to_string())
        );
    }

    #[test]
    fn normalize_branch_name_strips_full_ref_path() {
        assert_eq!(
            normalize_branch_name("refs/remotes/origin/main"),
            Some("main".to_string())
        );
        assert_eq!(
            normalize_branch_name("refs/remotes/origin/develop"),
            Some("develop".to_string())
        );
    }

    #[test]
    fn normalize_branch_name_strips_remotes_prefix() {
        assert_eq!(
            normalize_branch_name("remotes/origin/main"),
            Some("main".to_string())
        );
    }

    #[test]
    fn normalize_branch_name_passes_through_plain_branch() {
        assert_eq!(normalize_branch_name("main"), Some("main".to_string()));
        assert_eq!(normalize_branch_name("master"), Some("master".to_string()));
        assert_eq!(
            normalize_branch_name("feature/foo"),
            Some("feature/foo".to_string())
        );
    }

    #[test]
    fn normalize_branch_name_rejects_empty_and_refs_only() {
        assert_eq!(normalize_branch_name(""), None);
        assert_eq!(normalize_branch_name("   "), None);
        assert_eq!(
            normalize_branch_name("refs/heads/main"),
            Some("main".to_string())
        );
    }
}
