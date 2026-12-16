//! Job scheduler — replaces `jobs_tick.sh`.
//!
//! Reads job definitions from `jobs.yml`, checks cron schedules against
//! the current time, and creates tasks for due jobs. Handles catch-up
//! for missed schedules (capped at 24h).
//!
//! Job types:
//! - `task`: creates a task (GitHub Issue or internal SQLite) and lets the engine dispatch it
//! - `bash`: runs a shell command directly (no LLM)
//! - `self-review`: analyzes task metrics and creates self-improvement issues
//!
//! For task jobs, the `external` field controls where the task is created:
//! - `external: false` (default): Creates an internal SQLite task
//! - `external: true`: Creates a GitHub Issue

pub mod cron;

use crate::backends::{ExternalBackend, ExternalId};
use crate::channels::notification::TaskNotification;
use crate::channels::transport::Transport;
use crate::config;
use crate::engine::chore;
use crate::engine::tasks::jobs::cron as crate_cron;
use crate::engine::tasks::unblock;
use crate::engine::tasks::unblock::Unblocked;
use crate::github::http::is_gone_or_missing;
use crate::store::TaskStore;
use crate::store::{JobState, TaskStatus};
use crate::sys::cmd as cmd_mod;
use crate::sys::home;
use anyhow::Context;
use dashmap::{DashMap, DashSet};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::result;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::task;
use tokio::time;

// Note: self-review analysis is now performed by scheduled tasks configured
// in `.orch.yml` and executed as regular `task` jobs. Hardcoded self-review
// logic was removed to keep this module a generic job dispatcher.

/// A scheduled job definition (from jobs.yml).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    #[serde(default = "default_job_type")]
    pub r#type: String,
    pub schedule: String,
    #[serde(default)]
    pub task: Option<TaskTemplate>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_external")]
    pub external: bool, // true = GitHub Issue, false (default) = internal SQLite task
    /// Send a Telegram notification when this job completes or fails.
    /// Uses `channels.telegram.chat_id` from config unless `notify_target` overrides it.
    #[serde(default)]
    pub notify: bool,
    /// Override the Telegram chat_id for this job's completion notification.
    /// Only used when `notify: true`. Falls back to `channels.telegram.chat_id`.
    #[serde(default)]
    pub notify_target: Option<String>,
    /// `Some(false)` runs this job's agent outside the OS sandbox, for a job that drives an app
    /// over Apple Events, which no sandboxed process may send. Unset follows the project
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    /// Path to the `prompts/jobs/*.md` file this job was loaded from, if any.
    ///
    /// `None` means the job was defined inline in `.orch.yml` / `config.yml`.
    /// Set by `scan_prompt_jobs`; skipped during serialization so it never
    /// leaks into config files.
    #[serde(skip)]
    pub prompt_file: Option<PathBuf>,
}

/// Template for creating a task from a job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskTemplate {
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Path to a file (typically markdown) whose contents are used as the
    /// task body. Resolved relative to the directory of the config file
    /// that defines this job. Mutually exclusive with `body`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub agent: Option<String>,
}

/// Resolve the body for a task template, reading from `prompt` if set.
///
/// `base_dir` is the directory containing the jobs config file (used to
/// resolve relative `prompt` paths).
pub fn resolve_template_body(template: &TaskTemplate, base_dir: &Path) -> anyhow::Result<String> {
    match template.prompt.as_deref() {
        Some(rel) => {
            let path = Path::new(rel);
            let full = if path.is_absolute() {
                path.to_path_buf()
            } else {
                base_dir.join(path)
            };
            fs::read_to_string(&full)
                .with_context(|| format!("reading prompt file {}", full.display()))
        }
        None => Ok(template.body.clone()),
    }
}

/// Working directory for a bash job, resolved against the project `base_dir`
fn resolve_job_dir(job: &Job, base_dir: &Path) -> PathBuf {
    match job.dir.as_deref().map(Path::new) {
        None => base_dir.to_path_buf(),
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => base_dir.join(path),
    }
}

fn default_job_type() -> String {
    "task".to_string()
}

fn default_enabled() -> bool {
    true
}

fn default_external() -> bool {
    false // Default to internal (SQLite) tasks
}

/// Top-level config structure (for reading jobs from .orch.yml / config.yml).
#[derive(Debug, Serialize, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    jobs: Vec<Job>,
    // Capture all other fields so we can round-trip them
    #[serde(flatten)]
    other: serde_norway::Mapping,
}

/// Resolve the config file that contains jobs.
///
/// Priority:
/// 1. `.orch.yml` in the current directory (project config)
/// 2. `.orch.yml` in any registered project directory (from global config)
/// 3. `~/.orch/config.yml` (global config)
pub fn resolve_jobs_path() -> PathBuf {
    // 1. Check cwd
    let project = PathBuf::from(".orch.yml");
    if project.exists() {
        return project;
    }

    // 2. Check registered project directories (handles brew service running from /)
    if let Ok(paths) = config::get_project_paths() {
        for path_str in &paths {
            let candidate = PathBuf::from(path_str).join(".orch.yml");
            if candidate.exists() {
                return candidate;
            }
        }
    }

    // 3. Fall back to global config
    home::config_path().unwrap_or_else(|_| PathBuf::from(".orch/config.yml"))
}

/// Load jobs from the orch config file plus any markdown prompt files
/// discovered under `<base_dir>/prompts/jobs/*.md`.
///
/// Inline `jobs:` in `.orch.yml` and discovered prompt files are merged;
/// duplicate ids across the two sources are rejected.
pub fn load_jobs(path: &PathBuf) -> anyhow::Result<Vec<Job>> {
    let base_dir = path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let mut jobs: Vec<Job> = if path.exists() {
        let content =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let file: ConfigFile = serde_norway::from_str(&content)
            .with_context(|| format!("parsing {}", path.display()))?;
        file.jobs
    } else {
        vec![]
    };

    let scanned = scan_prompt_jobs(&base_dir)?;
    let mut seen: HashSet<String> = jobs.iter().map(|j| j.id.clone()).collect();
    for job in scanned {
        if !seen.insert(job.id.clone()) {
            anyhow::bail!(
                "duplicate job id '{}' — defined in both '{}' and prompts/jobs/",
                job.id,
                path.display()
            );
        }
        jobs.push(job);
    }

    for job in &jobs {
        validate_job(job, &base_dir)?;
    }
    Ok(jobs)
}

fn validate_job(job: &Job, base_dir: &Path) -> anyhow::Result<()> {
    crate_cron::schedule(&job.schedule)
        .with_context(|| format!("job '{}': invalid cron schedule '{}'", job.id, job.schedule))?;
    if let Some(template) = job.task.as_ref() {
        if template.prompt.is_some() && !template.body.is_empty() {
            anyhow::bail!(
                "job '{}': set either 'task.body' or 'task.prompt', not both",
                job.id
            );
        }
        if let Some(rel) = template.prompt.as_deref() {
            let candidate = Path::new(rel);
            let full = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                base_dir.join(candidate)
            };
            if !full.exists() {
                anyhow::bail!(
                    "job '{}': prompt file not found: {}",
                    job.id,
                    full.display()
                );
            }
        }
    }
    Ok(())
}

/// Frontmatter schema for `prompts/jobs/*.md` files.
#[derive(Debug, Deserialize)]
struct JobFrontmatter {
    id: String,
    schedule: String,
    title: String,
    #[serde(default = "default_job_type")]
    r#type: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_external")]
    external: bool,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    notify: bool,
    #[serde(default)]
    notify_target: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    sandbox: Option<bool>,
}

/// Split a markdown file into (frontmatter, body). Returns `None` if the file
/// does not start with a `---` fence.
fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n"))?;
    let fm = &rest[..end];
    let after = &rest[end..];
    let body = after
        .strip_prefix("\n---\n")
        .or_else(|| after.strip_prefix("\n---\r\n"))
        .unwrap_or(after);
    Some((fm, body.trim_start_matches('\n')))
}

/// Scan `<base_dir>/prompts/jobs/*.md` for job-defining markdown files.
pub fn scan_prompt_jobs(base_dir: &Path) -> anyhow::Result<Vec<Job>> {
    let dir = base_dir.join("prompts").join("jobs");
    if !dir.is_dir() {
        return Ok(vec![]);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    entries.sort();

    let mut jobs = Vec::with_capacity(entries.len());
    for path in entries {
        let content =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let Some((fm, body)) = split_frontmatter(&content) else {
            continue; // No frontmatter → treat as a plain prompt referenced from .orch.yml
        };
        let meta: JobFrontmatter = serde_norway::from_str(fm)
            .with_context(|| format!("parsing frontmatter in {}", path.display()))?;
        jobs.push(Job {
            id: meta.id,
            r#type: meta.r#type,
            schedule: meta.schedule,
            task: Some(TaskTemplate {
                title: meta.title,
                body: body.to_string(),
                prompt: None,
                labels: meta.labels,
                agent: meta.agent,
            }),
            command: meta.command,
            dir: meta.dir,
            enabled: meta.enabled,
            external: meta.external,
            notify: meta.notify,
            notify_target: meta.notify_target,
            sandbox: meta.sandbox,
            prompt_file: Some(path.clone()),
        });
    }
    Ok(jobs)
}

/// Whether the job that started `task_id` turns the sandbox off. The jobs are read from the main
/// checkout, which the agent cannot write, so only a merged change can turn it off
pub async fn sandbox_off_for(
    store: &TaskStore,
    repo: &str,
    project_dir: &Path,
    task_id: &str,
) -> bool {
    let mut states = store.list_job_states(repo).await.unwrap_or_default();
    overlay_pending_job_states(repo, &mut states);
    let Some(job_id) = states
        .into_iter()
        .find(|s| s.active_task_id.as_deref() == Some(task_id))
        .map(|s| s.job_id)
    else {
        return false;
    };

    let path = project_dir.join(".orch.yml");
    let Ok(Ok(jobs)) = task::spawn_blocking(move || load_jobs(&path)).await else {
        return false;
    };

    jobs.iter()
        .any(|j| j.id == job_id && j.sandbox == Some(false))
}

/// Save jobs back to the config file, preserving all other keys.
pub fn save_jobs(path: &PathBuf, jobs: &[Job]) -> anyhow::Result<()> {
    // Read the existing file to preserve non-jobs keys
    let mut file: ConfigFile = if path.exists() {
        let content =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_norway::from_str(&content).with_context(|| format!("parsing {}", path.display()))?
    } else {
        ConfigFile {
            jobs: vec![],
            other: serde_norway::Mapping::new(),
        }
    };

    // Only persist inline jobs (those without a prompt_file source).
    // Prompt-based jobs live in prompts/jobs/*.md and must not be duplicated
    // into .orch.yml — doing so causes a "duplicate job id" error on the next
    // load_jobs call.
    file.jobs = jobs
        .iter()
        .filter(|j| j.prompt_file.is_none())
        .cloned()
        .collect();
    let content = serde_norway::to_string(&file)?;
    fs::write(path, content).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Update the `enabled:` field in the YAML frontmatter of a prompt-based job
/// file, preserving all other content unchanged.
///
/// The function rewrites only the `enabled:` line inside the opening `---`
/// fence.  If the field is absent it is inserted before the closing `---`.
pub fn set_frontmatter_enabled(path: &Path, enabled: bool) -> anyhow::Result<()> {
    let original =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;

    let value = if enabled { "true" } else { "false" };

    // Replace an existing `enabled: <anything>` line inside the frontmatter.
    // We only touch the first YAML block (between the opening and first closing
    // `---` fences) to avoid accidentally rewriting the body.
    let rewritten = rewrite_frontmatter_enabled(&original, value);
    fs::write(path, rewritten).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Rewrite the `enabled:` key inside the first `---` fence block of `content`.
///
/// If the key is present, its value is replaced.  If absent, it is appended
/// just before the closing `---` line.  The rest of the document is unchanged.
fn rewrite_frontmatter_enabled(content: &str, value: &str) -> String {
    // Locate the opening fence.
    let Some(rest) = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
    else {
        // No frontmatter: return unchanged.
        return content.to_string();
    };

    // Find the closing fence.
    let Some(close_pos) = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n")) else {
        return content.to_string();
    };

    let fm = &rest[..close_pos];
    let after_close = &rest[close_pos..]; // starts with "\n---\n" or "\n---\r\n"

    // Rebuild the frontmatter, replacing or inserting `enabled:`.
    let new_line = format!("enabled: {value}");
    let mut found = false;
    let new_fm: String = fm
        .lines()
        .map(|line| {
            if line == "enabled: true" || line == "enabled: false" || line.starts_with("enabled: ")
            {
                found = true;
                new_line.clone()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let new_fm = if found {
        new_fm
    } else {
        format!("{new_fm}\n{new_line}")
    };

    format!("---\n{new_fm}{after_close}")
}

/// Returns `true` if the error is a 404 or a 410 (deleted issue) response.
///
/// Used to distinguish permanent task deletion from transient API errors.
/// Either should clear `active_task_id`; other errors (rate limit, 5xx,
/// network timeout) should be retried next tick without losing the reference.
fn is_not_found_error(e: &anyhow::Error) -> bool {
    // The status is matched apart from the URL, which holds the issue number
    e.chain()
        .any(|cause| is_gone_or_missing(&cause.to_string()))
}

/// Check all jobs and execute due ones.
///
/// Runtime state (last_run, active_task_id, last_task_status) is stored in
/// SQLite via the `job_state` table, not in the YAML config file.
pub async fn tick(
    jobs_path: &Path,
    backend: &Arc<dyn ExternalBackend>,
    store: Option<&Arc<TaskStore>>,
    repo: &str,
    transport: Option<&Arc<Transport>>,
) -> anyhow::Result<()> {
    let jobs_path_clone = jobs_path.to_path_buf();
    let jobs = match task::spawn_blocking(move || load_jobs(&jobs_path_clone))
        .await
        .map_err(|e| anyhow::anyhow!("load_jobs panicked: {e}"))
        .and_then(|r| r)
    {
        Ok(j) => j,
        Err(e) => {
            tracing::error!(
                path = %jobs_path.display(),
                repo = %repo,
                ?e,
                "job config invalid — skipping scheduler tick for this project"
            );
            return Ok(());
        }
    };
    let now = chrono::Utc::now();

    for job in &jobs {
        if !job.enabled {
            continue;
        }

        // Load runtime state from SQLite
        let mut state = if let Some(s) = store {
            match s.get_job_state(repo, &job.id).await {
                Ok(Some(st)) => st,
                Ok(None) => JobState::new(repo, &job.id),
                Err(e) => {
                    tracing::error!(job_id = job.id, ?e, "failed to load job state, skipping");
                    continue;
                }
            }
        } else {
            JobState::new(repo, &job.id)
        };

        // Retry a lost post-create write even when the job is not due
        if let Some(pending) = pending_job_state(repo, &job.id) {
            state.active_task_id.clone_from(&pending.active_task_id);
            state.last_task_status.clone_from(&pending.last_task_status);
            if let Some(s) = store
                && persist_job_state(s, &pending).await.is_err()
            {
                continue;
            }
        }

        // Collect a bash job another node ran, see `chore`
        if job.r#type == "bash"
            && let Some(s) = store
        {
            match chore::poll(s, &chore::bash_key(repo, &job.id)).await {
                chore::Poll::Done(chore::Outcome::Bash { status }) => {
                    tracing::info!(job_id = job.id, status, "bash job finished on another node");
                    state.last_task_status = Some(status);
                    if let Err(e) = s.upsert_job_state(&state).await {
                        tracing::error!(
                            job_id = job.id,
                            ?e,
                            "failed to persist job state after execution"
                        );
                    }
                    notify_job_result(job, &state, repo, transport);
                    continue;
                }
                chore::Poll::Pending(node) => {
                    tracing::debug!(
                        job_id = job.id,
                        node,
                        "skipping: bash job still running on another node"
                    );
                    continue;
                }
                chore::Poll::Waiting => {
                    tracing::debug!(job_id = job.id, "skipping: cannot read the bash job row");
                    continue;
                }
                _ => {}
            }
        }

        // Check if schedule matches
        let is_due = match crate_cron::check(&job.schedule, state.last_run.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(
                    job_id = job.id,
                    schedule = job.schedule,
                    ?e,
                    "invalid cron expression, skipping"
                );
                continue;
            }
        };

        if !is_due {
            continue;
        }

        // Check if previous task is still active
        if let Some(ref task_id) = state.active_task_id
            && task_id.is_empty()
        {
            state.active_task_id = None;
        }

        if let Some(task_id) = state.active_task_id.clone() {
            match active_task(job, &task_id, backend, store, repo).await {
                ActiveTask::Running => {
                    tracing::debug!(
                        job_id = job.id,
                        task_id,
                        external = job.external,
                        "skipping: previous task still active"
                    );
                    continue;
                }
                ActiveTask::Unreadable => continue,
                ActiveTask::Gone { error_status } => {
                    if error_status {
                        state.last_task_status = Some("error".to_string());
                    }
                    state.active_task_id = None;
                }
                ActiveTask::Blocked { store_id } => {
                    if job.r#type == "task"
                        && let Some(s) = store
                    {
                        let target = BlockedTask {
                            task_id: &task_id,
                            store_id,
                        };
                        match retry_blocked_task(job, &mut state, backend, s, repo, &target, now)
                            .await
                        {
                            BlockedRetry::Retried | BlockedRetry::Skip => continue,
                            BlockedRetry::CreateNew => {}
                        }
                    }
                }
                ActiveTask::Finished => {}
            }
        }

        // A bash job needs a checkout, so on a leader that does not host the repo it goes to a
        // node that does. Waiting for one keeps last_run, so the next tick tries again
        let host = match (job.r#type == "bash", store) {
            (true, Some(s)) => chore::place(s, repo).await,
            _ => chore::Where::Here,
        };
        if host == chore::Where::Waiting {
            let note = chore::waiting_note(repo);
            if state.last_task_status.as_deref() != Some(note.as_str()) {
                tracing::info!(
                    job_id = job.id,
                    repo,
                    "bash job waits for a node with the repo"
                );
                state.last_task_status = Some(note);
                if let Some(s) = store
                    && let Err(e) = s.upsert_job_state(&state).await
                {
                    tracing::warn!(job_id = job.id, ?e, "failed to record the wait for a node");
                }
            }
            continue;
        }

        // Claim the slot before last_run so a still-running bash job is skipped
        // without bumping last_run, and a failed last_run write drops the guard
        let bash_guard = if job.r#type == "bash" && host == chore::Where::Here {
            let Some(guard) = RunningBash::try_acquire(repo, &job.id) else {
                tracing::debug!(job_id = job.id, "skipping: bash job still running");
                continue;
            };
            Some(guard)
        } else {
            None
        };

        tracing::info!(job_id = job.id, r#type = job.r#type, "job due, executing");

        // Persist last_run BEFORE execution to prevent catch-up on restart.
        // On restart the runtime state is loaded from SQLite, so writing
        // last_run here ensures a crash during execution won't cause the
        // job to be considered due again immediately.
        state.last_run = Some(now.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        if let Some(s) = store
            && let Err(e) = s.upsert_job_state(&state).await
        {
            tracing::error!(
                job_id = job.id,
                ?e,
                "failed to persist job state before execution — skipping this tick to preserve restart safety"
            );
            continue; // retry next tick instead of risking duplicate execution
        }

        if let (chore::Where::Node(node), Some(s)) = (&host, store) {
            tracing::info!(
                job_id = job.id,
                node,
                "bash job runs on a node that hosts the repo"
            );
            let request = chore::Request::Bash {
                job: Box::new(job.clone()),
            };
            if let Err(e) = chore::assign(s, repo, node, request).await {
                tracing::error!(job_id = job.id, ?e, "failed to hand the bash job to a node");
            }
            continue;
        }

        let base_dir = jobs_path.parent().unwrap_or_else(|| Path::new("."));
        if let Some(guard) = bash_guard {
            spawn_bash_job(
                guard,
                job.clone(),
                state,
                store.cloned(),
                repo.to_string(),
                transport.cloned(),
                base_dir.to_path_buf(),
            );
            continue;
        }

        execute_and_save(job, &mut state, backend, store, repo, transport, base_dir).await;
    }

    Ok(())
}

/// What a due job finds when it looks up its active task
#[derive(Debug, PartialEq, Eq)]
enum ActiveTask {
    /// Still running, skip this tick
    Running,
    /// Blocked, hand it to `retry_blocked_task`
    Blocked { store_id: Option<i64> },
    /// Done, create a new task
    Finished,
    /// Deleted, clear `active_task_id`. An external 404 also sets `last_task_status` to "error"
    Gone { error_status: bool },
    /// Transient or store error, skip this tick and keep `active_task_id`
    Unreadable,
}

/// Look up the job's active task on the backend for an external job, in the store otherwise
async fn active_task(
    job: &Job,
    task_id: &str,
    backend: &Arc<dyn ExternalBackend>,
    store: Option<&Arc<TaskStore>>,
    repo: &str,
) -> ActiveTask {
    if job.external {
        // Check external (GitHub) task
        match backend.get_task(&ExternalId(task_id.to_string())).await {
            Ok(task) => {
                let status = task.labels.iter().find(|l| l.starts_with("status:"));
                match status.map(String::as_str) {
                    Some(
                        "status:in_progress"
                        | "status:routed"
                        | "status:new"
                        | "status:needs_review"
                        | "status:in_review"
                        | "status:approved"
                        | "status:waiting",
                    )
                    | None => ActiveTask::Running, // no status label is treated as active
                    Some("status:blocked") => ActiveTask::Blocked { store_id: None },
                    Some(_) => ActiveTask::Finished, // Done
                }
            }
            Err(e) => {
                if is_not_found_error(&e) {
                    tracing::warn!(
                        job_id = job.id,
                        task_id,
                        "active task not found (404), clearing active_task_id"
                    );
                    ActiveTask::Gone { error_status: true }
                } else {
                    tracing::warn!(
                        job_id = job.id,
                        task_id,
                        ?e,
                        "transient error fetching active task, skipping tick (active_task_id preserved)"
                    );
                    ActiveTask::Unreadable
                }
            }
        }
    } else {
        // Check internal task via store
        let Some(s) = store else {
            return ActiveTask::Gone {
                error_status: false,
            };
        };
        match s.resolve_task_id(repo, task_id).await {
            Ok(Some(store_id)) => match s.get(store_id).await {
                Ok(task) => match task.status {
                    TaskStatus::New
                    | TaskStatus::Routed
                    | TaskStatus::InProgress
                    | TaskStatus::NeedsReview
                    | TaskStatus::InReview
                    | TaskStatus::Approved
                    | TaskStatus::Waiting => ActiveTask::Running,
                    TaskStatus::Blocked => ActiveTask::Blocked {
                        store_id: Some(store_id),
                    },
                    TaskStatus::Done => ActiveTask::Finished,
                },
                Err(e) => {
                    tracing::warn!(
                        job_id = job.id,
                        task_id,
                        ?e,
                        "transient error fetching internal task, skipping tick (active_task_id preserved)"
                    );
                    ActiveTask::Unreadable
                }
            },
            Ok(None) => {
                tracing::warn!(
                    job_id = job.id,
                    task_id,
                    "internal task not found in store, clearing active_task_id"
                );
                ActiveTask::Gone {
                    error_status: false,
                }
            }
            Err(e) => {
                tracing::warn!(
                    job_id = job.id,
                    task_id,
                    ?e,
                    "store error resolving internal task, skipping tick (active_task_id preserved)"
                );
                ActiveTask::Unreadable
            }
        }
    }
}

/// What a due job does with its blocked task
enum BlockedRetry {
    Retried,
    Skip,
    CreateNew,
}

/// The job's active task, found blocked
struct BlockedTask<'a> {
    task_id: &'a str,
    store_id: Option<i64>,
}

/// Unblock the job's blocked task instead of creating another. A PR closed unmerged means a
/// person rejected the work, so that task stays blocked and the job creates a new one
async fn retry_blocked_task(
    job: &Job,
    state: &mut JobState,
    backend: &Arc<dyn ExternalBackend>,
    store: &Arc<TaskStore>,
    repo: &str,
    blocked: &BlockedTask<'_>,
    now: chrono::DateTime<chrono::Utc>,
) -> BlockedRetry {
    let task_id = blocked.task_id;
    let store_id = match blocked.store_id {
        Some(id) => Some(id),
        None => match store.resolve_task_id(repo, task_id).await {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(
                    job_id = job.id,
                    task_id,
                    ?e,
                    "store error resolving blocked task, skipping tick"
                );
                return BlockedRetry::Skip;
            }
        },
    };

    let stored = match store_id {
        Some(id) => match store.get(id).await {
            Ok(task) => Some((task.status, task.pr_number)),
            Err(e) => {
                tracing::warn!(
                    job_id = job.id,
                    task_id,
                    ?e,
                    "store error reading blocked task, skipping tick"
                );
                return BlockedRetry::Skip;
            }
        },
        None => None,
    };
    // The store is the authority, a `status:blocked` label can outlive a merge or a restart
    match stored.map(|(status, _)| status) {
        Some(TaskStatus::Done) => {
            tracing::info!(
                job_id = job.id,
                task_id,
                "task is done in the store, ignoring its stale blocked label"
            );
            return BlockedRetry::CreateNew;
        }
        Some(status) if status != TaskStatus::Blocked => {
            tracing::info!(
                job_id = job.id,
                task_id,
                status = status.as_str(),
                "task is active in the store, ignoring its stale blocked label"
            );
            return BlockedRetry::Skip;
        }
        _ => {}
    }

    if let Some(pr) = stored.and_then(|(_, pr)| pr) {
        match backend.pull_request_completion(repo, i64::from(pr)).await {
            Ok(Some(pr_state)) if pr_state.closed && !pr_state.merged => {
                tracing::info!(
                    job_id = job.id,
                    task_id,
                    pr_number = pr,
                    "PR closed unmerged, leaving task blocked and creating a new one"
                );
                return BlockedRetry::CreateNew;
            }
            Ok(Some(pr_state)) if pr_state.merged => {
                tracing::info!(
                    job_id = job.id,
                    task_id,
                    pr_number = pr,
                    "PR merged, leaving the task for the merge path to mark done"
                );
                return BlockedRetry::Skip;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    job_id = job.id,
                    task_id,
                    pr_number = pr,
                    ?e,
                    "failed to read PR state of blocked task, skipping tick"
                );
                return BlockedRetry::Skip;
            }
        }
    }

    // last_run first, so a failed unblock still waits for the next schedule slot
    state.last_run = Some(now.format("%Y-%m-%dT%H:%M:%SZ").to_string());
    if let Err(e) = store.upsert_job_state(state).await {
        tracing::error!(
            job_id = job.id,
            ?e,
            "failed to persist job state before retrying blocked task"
        );
        return BlockedRetry::Skip;
    }

    let task_backend = job.external.then_some(backend);
    let status = match unblock::unblock_task(store, task_backend, repo, task_id, store_id).await {
        Ok(Unblocked::New) => "new",
        Ok(Unblocked::Waiting) => "waiting",
        Ok(Unblocked::NotBlocked(status)) => status.as_str(),
        Err(e) => {
            tracing::error!(
                job_id = job.id,
                task_id,
                ?e,
                "failed to unblock the job's blocked task"
            );
            "error"
        }
    };
    tracing::info!(
        job_id = job.id,
        task_id,
        status,
        "job due, retrying its blocked task"
    );
    state.last_task_status = Some(status.to_string());
    persist_job_state(store, state).await.ok();
    BlockedRetry::Retried
}

/// Bash jobs this process has spawned and not yet finished, keyed by repo and job id
static RUNNING_BASH: LazyLock<DashSet<(String, String)>> = LazyLock::new(DashSet::new);

// Created task id waiting for a successful job_state upsert
static PENDING_JOB_STATE: LazyLock<DashMap<(String, String), JobState>> =
    LazyLock::new(DashMap::new);

const JOB_STATE_PERSIST_ATTEMPTS: u32 = 2;

/// Releases the in-process slot when the spawned bash job ends
struct RunningBash {
    key: (String, String),
}

impl RunningBash {
    fn try_acquire(repo: &str, job_id: &str) -> Option<Self> {
        let key = (repo.to_string(), job_id.to_string());
        if RUNNING_BASH.insert(key.clone()) {
            Some(Self { key })
        } else {
            None
        }
    }
}

impl Drop for RunningBash {
    fn drop(&mut self) {
        RUNNING_BASH.remove(&self.key);
    }
}

fn spawn_bash_job(
    guard: RunningBash,
    job: Job,
    mut state: JobState,
    store: Option<Arc<TaskStore>>,
    repo: String,
    transport: Option<Arc<Transport>>,
    base_dir: PathBuf,
) {
    tokio::spawn(async move {
        let _guard = guard;
        apply_bash_result(&job, &mut state, &base_dir).await;
        if let Some(s) = &store
            && let Err(e) = s.upsert_job_state(&state).await
        {
            tracing::error!(
                job_id = job.id,
                ?e,
                "failed to persist job state after execution"
            );
        }
        notify_job_result(&job, &state, &repo, transport.as_ref());
    });
}

async fn apply_bash_result(job: &Job, state: &mut JobState, base_dir: &Path) {
    if job.command.is_some() {
        state.last_task_status = Some(run_bash_job(job, base_dir).await);
    }
}

/// Run a `bash` job's command in its directory under `base_dir`. Returns `done`, `failed` or
/// `timeout`, the value `job_state.last_task_status` holds
pub(crate) async fn run_bash_job(job: &Job, base_dir: &Path) -> String {
    let Some(cmd) = job.command.as_deref() else {
        return "failed".to_string();
    };
    // Unset `dir` and relative `dir` resolve against `base_dir`, the project dir.
    // The brew service cwd is `/`, so `"."` and `"scripts"` would otherwise run there
    let dir = resolve_job_dir(job, base_dir);
    tracing::info!(job_id = job.id, cmd, dir = %dir.display(), "running bash command");

    // Configurable timeout with 5-minute default. A hung command is killed so
    // the next cron period can start a fresh run
    let timeout_secs: u64 = config::get("jobs.bash_timeout_seconds")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let timeout = Duration::from_secs(timeout_secs);

    match run_bash(cmd, &dir, timeout).await {
        Ok(Ok(o)) if o.status.success() => "done".to_string(),
        Ok(Ok(o)) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            tracing::warn!(
                job_id = job.id,
                code = o.status.code(),
                %stderr,
                "bash command failed"
            );
            "failed".to_string()
        }
        Ok(Err(e)) => {
            tracing::error!(job_id = job.id, ?e, "bash command error");
            "failed".to_string()
        }
        Err(_) => {
            tracing::error!(
                job_id = job.id,
                secs = timeout_secs,
                "bash job timed out after {}s, child killed",
                timeout_secs
            );
            "timeout".to_string()
        }
    }
}

/// Runs `bash -c` under a timeout in its own process group, so a timeout kills the commands bash
/// forked too
async fn run_bash(
    cmd: &str,
    dir: &Path,
    timeout: Duration,
) -> result::Result<anyhow::Result<Output>, time::error::Elapsed> {
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return Ok(Err(anyhow::anyhow!("failed to execute `bash`: {e}"))),
    };
    let pgid = child.id();
    let out = time::timeout(timeout, child.wait_with_output()).await;

    #[cfg(unix)]
    if out.is_err()
        && let Some(pgid) = pgid
    {
        cmd_mod::kill_process_group(pgid);
    }

    out.map(|r| r.map_err(|e| anyhow::anyhow!("failed to execute `bash`: {e}")))
}

fn job_state_key(repo: &str, job_id: &str) -> (String, String) {
    (repo.to_string(), job_id.to_string())
}

fn pending_job_state(repo: &str, job_id: &str) -> Option<JobState> {
    PENDING_JOB_STATE
        .get(&job_state_key(repo, job_id))
        .map(|entry| (*entry).clone())
}

fn overlay_pending_job_states(repo: &str, states: &mut Vec<JobState>) {
    for entry in PENDING_JOB_STATE.iter() {
        let (key, pending) = entry.pair();
        if key.0 != repo {
            continue;
        }
        if let Some(existing) = states.iter_mut().find(|s| s.job_id == key.1) {
            existing.active_task_id.clone_from(&pending.active_task_id);
            existing
                .last_task_status
                .clone_from(&pending.last_task_status);
        } else {
            states.push(pending.clone());
        }
    }
}

async fn persist_job_state(store: &TaskStore, state: &JobState) -> anyhow::Result<()> {
    let mut last_err = None;
    for attempt in 1..=JOB_STATE_PERSIST_ATTEMPTS {
        match store.upsert_job_state(state).await {
            Ok(()) => {
                PENDING_JOB_STATE.remove(&job_state_key(&state.repo, &state.job_id));
                return Ok(());
            }
            Err(e) => {
                tracing::error!(
                    job_id = %state.job_id,
                    attempt,
                    ?e,
                    "failed to persist job state after execution"
                );
                last_err = Some(e);
            }
        }
    }
    if state.active_task_id.is_some() {
        PENDING_JOB_STATE.insert(job_state_key(&state.repo, &state.job_id), state.clone());
    }
    Err(last_err.expect("job state persist attempted at least once"))
}

/// Run the job and save its state, whose `active_task_id` is how the runner finds the job
/// behind a task, for `sandbox: false`
pub async fn execute_and_save(
    job: &Job,
    state: &mut JobState,
    backend: &Arc<dyn ExternalBackend>,
    store: Option<&Arc<TaskStore>>,
    repo: &str,
    transport: Option<&Arc<Transport>>,
    base_dir: &Path,
) {
    execute_job(job, state, backend, store, repo, transport, base_dir).await;

    if let Some(s) = store {
        persist_job_state(s, state).await.ok();
    }
}

pub async fn execute_job(
    job: &Job,
    state: &mut JobState,
    backend: &Arc<dyn ExternalBackend>,
    store: Option<&Arc<TaskStore>>,
    repo: &str,
    transport: Option<&Arc<Transport>>,
    base_dir: &Path,
) {
    match job.r#type.as_str() {
        "task" => {
            if let Some(ref template) = job.task {
                let body = match resolve_template_body(template, base_dir) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::error!(job_id = job.id, ?e, "failed to resolve task body");
                        state.last_task_status = Some("failed".to_string());
                        return;
                    }
                };

                if job.external {
                    let mut labels = template.labels.clone();
                    labels.push("scheduled".to_string());
                    labels.push(format!("job:{}", job.id));

                    if let Some(ref agent) = template.agent
                        && !agent.is_empty()
                    {
                        labels.push(format!("agent:{agent}"));
                    }

                    match backend.create_task(&template.title, &body, &labels).await {
                        Ok(ext_id) => {
                            tracing::info!(
                                job_id = job.id,
                                task_id = ext_id.0,
                                "created external task"
                            );
                            state.active_task_id = Some(ext_id.0);
                            state.last_task_status = Some("new".to_string());
                        }
                        Err(e) => {
                            tracing::error!(job_id = job.id, ?e, "failed to create external task");
                            state.last_task_status = Some("failed".to_string());
                        }
                    }
                } else if let Some(s) = store {
                    match s
                        .create_internal(repo, &template.title, &body, "cron", &job.id, None)
                        .await
                    {
                        Ok(internal_id) => {
                            let task_id = format!("internal:{internal_id}");
                            tracing::info!(job_id = job.id, task_id, "created internal task");
                            state.active_task_id = Some(task_id);
                            state.last_task_status = Some("new".to_string());
                        }
                        Err(e) => {
                            tracing::error!(job_id = job.id, ?e, "failed to create internal task");
                            state.last_task_status = Some("failed".to_string());
                        }
                    }
                } else {
                    tracing::error!(
                        job_id = job.id,
                        "no store available for internal task creation"
                    );
                    state.last_task_status = Some("failed".to_string());
                }
            }
        }
        "bash" => {
            apply_bash_result(job, state, base_dir).await;
        }
        // Note: previous versions supported a special-case "self-review"
        // job type with embedded analysis logic. That logic has been removed
        // — self-review work should be configured as a regular `task` job in
        // `.orch.yml` and executed by agents. Unknown job types fall through
        // to the warning handler below.
        other => {
            tracing::warn!(job_id = job.id, r#type = other, "unknown job type");
        }
    }

    notify_job_result(job, state, repo, transport);
}

fn notify_job_result(job: &Job, state: &JobState, repo: &str, transport: Option<&Arc<Transport>>) {
    if job.notify
        && let Some(t) = transport
    {
        let status = state
            .last_task_status
            .as_deref()
            .unwrap_or("unknown")
            .to_string();
        let summary = match status.as_str() {
            "done" => format!("Job `{}` completed successfully.", job.id),
            "failed" => format!("Job `{}` failed.", job.id),
            "new" => format!("Job `{}` created a new task.", job.id),
            other => format!("Job `{}` finished with status: {other}.", job.id),
        };
        // Resolve target chat_id: job override → config default
        let target = job
            .notify_target
            .clone()
            .or_else(|| config::get("channels.telegram.chat_id").ok());
        let notification = TaskNotification {
            task_id: job.id.clone(),
            title: format!("Job: {}", job.id),
            status,
            agent: "scheduler".to_string(),
            duration_seconds: 0.0,
            summary,
            repo: Some(repo.to_string()),
            notify_target: target,
            pr_number: None,
        };
        t.push_notification(notification);
    }
}

// NOTE: self-review analysis is handled by scheduled `task` jobs configured
// in `.orch.yml` and executed by agents. There is no embedded Rust logic
// here — this module remains a generic job dispatcher.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::test_helpers::NoopBackend;
    use crate::backends::{
        Conversation, ExternalTask, MergeState, PullRequestCompletion, Status, TaskReader,
        TaskWriter, Tracker,
    };
    use crate::store::{DepSource, NewDependency};
    use async_trait::async_trait;
    use std::env;
    use std::fs;
    use std::sync::Mutex;
    use tempfile::tempdir;

    fn write_config(dir: &Path, content: &str) -> PathBuf {
        let path = dir.join(".orch.yml");
        fs::write(&path, content).unwrap();
        path
    }

    #[tokio::test]
    async fn run_bash_timeout_kills_the_child() {
        let tmp = tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let cmd = format!("sleep 60 & echo $! > {}; wait", pid_file.display());

        let out = run_bash(&cmd, Path::new("."), Duration::from_secs(1)).await;
        assert!(out.is_err(), "expected a timeout");

        let pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..20 {
            if cmd_mod::raw_kill(pid, 0) != 0 {
                gone = true;
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
        assert!(gone, "grandchild {pid} still running after timeout");
    }

    fn bash_job(id: &str, command: String, dir: Option<&str>) -> Job {
        Job {
            id: id.to_string(),
            r#type: "bash".to_string(),
            schedule: "* * * * *".to_string(),
            task: None,
            command: Some(command),
            dir: dir.map(str::to_string),
            enabled: true,
            external: false,
            notify: false,
            notify_target: None,
            sandbox: None,
            prompt_file: None,
        }
    }

    async fn execute_bash(job: &Job, base_dir: &Path) -> JobState {
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);
        let mut state = JobState::new("owner/repo", &job.id);
        execute_job(
            job,
            &mut state,
            &backend,
            None,
            "owner/repo",
            None,
            base_dir,
        )
        .await;
        state
    }

    fn read_recorded_cwd(path: &Path) -> PathBuf {
        let raw = fs::read_to_string(path).expect("bash command should have written cwd.txt");
        fs::canonicalize(raw.trim()).unwrap()
    }

    #[tokio::test]
    async fn bash_job_runs_in_project_dir_not_process_cwd() {
        let project = tempdir().unwrap();
        let process_cwd = fs::canonicalize(env::current_dir().unwrap()).unwrap();
        let project_dir = fs::canonicalize(project.path()).unwrap();
        assert_ne!(
            process_cwd, project_dir,
            "setup: process cwd must differ from the project dir"
        );

        let out_default = project.path().join("cwd-default.txt");
        let job = bash_job(
            "default-dir",
            format!("pwd > '{}'", out_default.display()),
            None,
        );
        let state = execute_bash(&job, project.path()).await;
        assert_eq!(
            state.last_task_status.as_deref(),
            Some("done"),
            "bash job with no dir should succeed in the project dir"
        );
        assert_eq!(
            read_recorded_cwd(&out_default),
            project_dir,
            "bash job with no dir must run in the project dir"
        );

        let scripts = project.path().join("scripts");
        fs::create_dir(&scripts).unwrap();
        let out_relative = project.path().join("cwd-relative.txt");
        let job = bash_job(
            "relative-dir",
            format!("pwd > '{}'", out_relative.display()),
            Some("scripts"),
        );
        let state = execute_bash(&job, project.path()).await;
        assert_eq!(
            state.last_task_status.as_deref(),
            Some("done"),
            "bash job should succeed when relative dir resolves to an existing path"
        );
        assert_eq!(
            read_recorded_cwd(&out_relative),
            fs::canonicalize(&scripts).unwrap(),
            "relative dir must resolve against the project dir"
        );

        let abs = tempdir().unwrap();
        let out_abs = project.path().join("cwd-absolute.txt");
        let job = bash_job(
            "absolute-dir",
            format!("pwd > '{}'", out_abs.display()),
            Some(abs.path().to_str().unwrap()),
        );
        let state = execute_bash(&job, project.path()).await;
        assert_eq!(
            state.last_task_status.as_deref(),
            Some("done"),
            "bash job should succeed when dir is an absolute path"
        );
        assert_eq!(
            read_recorded_cwd(&out_abs),
            fs::canonicalize(abs.path()).unwrap(),
            "absolute dir must be used as-is"
        );
    }

    async fn tick_with_store(path: &Path, store: &Arc<TaskStore>, repo: &str) {
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);
        tick(path, &backend, Some(store), repo, None).await.unwrap();
    }

    async fn wait_for_job_status(
        store: &TaskStore,
        repo: &str,
        job_id: &str,
        want: &str,
    ) -> Option<String> {
        for _ in 0..300 {
            let status = store
                .get_job_state(repo, job_id)
                .await
                .unwrap()
                .and_then(|s| s.last_task_status);
            if status.as_deref() == Some(want) {
                return status;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
        store
            .get_job_state(repo, job_id)
            .await
            .unwrap()
            .and_then(|s| s.last_task_status)
    }

    #[tokio::test]
    async fn bash_job_tick_returns_before_the_command_ends() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: slow
    type: bash
    schedule: "* * * * *"
    command: "sleep 5"
"#,
        );
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "tick-returns/repo";
        let started = time::Instant::now();
        tick_with_store(&cfg, &store, repo).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "tick waited for the bash command, elapsed {:?}",
            started.elapsed()
        );
        let early = store.get_job_state(repo, "slow").await.unwrap().unwrap();
        assert!(
            early.last_run.is_some(),
            "last_run must be written before the command ends"
        );
        assert_ne!(
            early.last_task_status.as_deref(),
            Some("done"),
            "job state must not already be done when tick returns"
        );
        let status = wait_for_job_status(&store, repo, "slow", "done").await;
        assert_eq!(status.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn bash_job_tick_starts_only_one_run() {
        let tmp = tempdir().unwrap();
        let log = tmp.path().join("runs.log");
        let go = tmp.path().join("go");
        let cfg = write_config(
            tmp.path(),
            &format!(
                r#"
jobs:
  - id: once
    type: bash
    schedule: "* * * * *"
    command: "echo x >> '{log}'; while [ ! -f '{go}' ]; do sleep 0.05; done"
"#,
                log = log.display(),
                go = go.display(),
            ),
        );
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "tick-one-run/repo";
        tick_with_store(&cfg, &store, repo).await;

        for _ in 0..100 {
            if log.exists() {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        assert!(log.exists(), "first bash job never started");

        let mut state = store
            .get_job_state(repo, "once")
            .await
            .unwrap()
            .expect("last_run written before spawn");
        let past = chrono::Utc::now() - chrono::Duration::minutes(2);
        state.last_run = Some(past.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        store.upsert_job_state(&state).await.unwrap();

        tick_with_store(&cfg, &store, repo).await;
        fs::write(&go, "").unwrap();
        let status = wait_for_job_status(&store, repo, "once", "done").await;
        assert_eq!(status.as_deref(), Some("done"));
        let body = fs::read_to_string(&log).unwrap();
        assert_eq!(
            body.matches('x').count(),
            1,
            "started a second copy: {body:?}"
        );
    }

    #[test]
    fn load_jobs_reads_prompt_from_file() {
        let tmp = tempdir().unwrap();
        fs::create_dir(tmp.path().join("prompts")).unwrap();
        fs::write(tmp.path().join("prompts/hello.md"), "hello from file").unwrap();
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: with-prompt
    schedule: "0 9 * * *"
    task:
      title: "Daily"
      prompt: prompts/hello.md
"#,
        );

        let jobs = load_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        let body = resolve_template_body(jobs[0].task.as_ref().unwrap(), tmp.path()).unwrap();
        assert_eq!(body, "hello from file");
    }

    #[test]
    fn load_jobs_rejects_both_body_and_prompt() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("p.md"), "x").unwrap();
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: conflict
    schedule: "0 9 * * *"
    task:
      title: "x"
      body: "inline"
      prompt: p.md
"#,
        );

        let err = load_jobs(&cfg).unwrap_err().to_string();
        assert!(err.contains("not both"), "unexpected error: {err}");
    }

    #[test]
    fn load_jobs_rejects_missing_prompt_file() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: missing
    schedule: "0 9 * * *"
    task:
      title: "x"
      prompt: does-not-exist.md
"#,
        );

        let err = load_jobs(&cfg).unwrap_err().to_string();
        assert!(
            err.contains("prompt file not found"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_template_body_falls_back_to_inline_body() {
        let tmp = tempdir().unwrap();
        let template = TaskTemplate {
            title: "t".to_string(),
            body: "inline body".to_string(),
            prompt: None,
            labels: vec![],
            agent: None,
        };
        assert_eq!(
            resolve_template_body(&template, tmp.path()).unwrap(),
            "inline body"
        );
    }

    fn write_prompt_job(dir: &Path, name: &str, content: &str) {
        let jobs_dir = dir.join("prompts").join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fs::write(jobs_dir.join(name), content).unwrap();
    }

    #[test]
    fn scan_prompt_jobs_picks_up_frontmatter_files() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "morning.md",
            "---\nid: morning\nschedule: '0 9 * * *'\ntitle: Morning\nlabels: [daily]\nagent: claude\n---\n\nDo morning stuff.\n",
        );
        let jobs = scan_prompt_jobs(tmp.path()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "morning");
        assert_eq!(jobs[0].schedule, "0 9 * * *");
        let task = jobs[0].task.as_ref().unwrap();
        assert_eq!(task.title, "Morning");
        assert_eq!(task.body, "Do morning stuff.\n");
        assert_eq!(task.labels, vec!["daily".to_string()]);
        assert_eq!(task.agent.as_deref(), Some("claude"));
    }

    #[test]
    fn load_jobs_merges_inline_and_scanned() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "scanned.md",
            "---\nid: scanned\nschedule: '0 9 * * *'\ntitle: Scanned\n---\n\nbody\n",
        );
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: inline
    schedule: "0 10 * * *"
    task:
      title: "Inline"
      body: "x"
"#,
        );
        let jobs = load_jobs(&cfg).unwrap();
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert!(ids.contains(&"inline"));
        assert!(ids.contains(&"scanned"));
        assert_eq!(jobs.len(), 2);
    }

    #[test]
    fn load_jobs_rejects_duplicate_id_across_sources() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "dup.md",
            "---\nid: dup\nschedule: '0 9 * * *'\ntitle: Dup\n---\n\nbody\n",
        );
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: dup
    schedule: "0 10 * * *"
    task:
      title: "Dup inline"
      body: "x"
"#,
        );
        let err = load_jobs(&cfg).unwrap_err().to_string();
        assert!(err.contains("duplicate job id"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn a_job_run_by_hand_links_its_task_so_sandbox_false_applies() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path().join("prompts/jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fs::write(
            jobs_dir.join("mail.md"),
            "---\nid: mail\nschedule: '0 8 * * *'\ntitle: Mail\nsandbox: false\n---\n\nbody\n",
        )
        .unwrap();
        let job = load_jobs(&dir.path().join(".orch.yml")).unwrap().remove(0);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);
        let mut state = JobState::new("owner/repo", "mail");

        execute_and_save(
            &job,
            &mut state,
            &backend,
            Some(&store),
            "owner/repo",
            None,
            dir.path(),
        )
        .await;

        let task = state
            .active_task_id
            .clone()
            .expect("the run creates a task");
        let saved = store
            .get_job_state("owner/repo", "mail")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.active_task_id.as_deref(), Some(task.as_str()));
        assert!(sandbox_off_for(&store, "owner/repo", dir.path(), &task).await);
    }

    #[tokio::test]
    async fn a_job_with_sandbox_false_turns_it_off_for_its_task_only() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path().join("prompts/jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fs::write(
            jobs_dir.join("mail.md"),
            "---\nid: mail\nschedule: '0 8 * * *'\ntitle: Mail\nsandbox: false\n---\n\nbody\n",
        )
        .unwrap();
        fs::write(
            jobs_dir.join("other.md"),
            "---\nid: other\nschedule: '0 8 * * *'\ntitle: Other\n---\n\nbody\n",
        )
        .unwrap();
        let store = TaskStore::open_memory().await.unwrap();
        for (job, task) in [("mail", "internal:1"), ("other", "internal:2")] {
            let mut state = JobState::new("owner/repo", job);
            state.active_task_id = Some(task.to_string());
            store.upsert_job_state(&state).await.unwrap();
        }

        assert!(sandbox_off_for(&store, "owner/repo", dir.path(), "internal:1").await);
        assert!(!sandbox_off_for(&store, "owner/repo", dir.path(), "internal:2").await);
        assert!(!sandbox_off_for(&store, "owner/repo", dir.path(), "internal:3").await);
    }

    #[test]
    fn scan_prompt_jobs_ignores_files_without_frontmatter() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "plain.md",
            "just a prompt body, no frontmatter\n",
        );
        let jobs = scan_prompt_jobs(tmp.path()).unwrap();
        assert_eq!(jobs.len(), 0);
    }

    #[test]
    fn load_jobs_works_without_config_file_when_directory_present() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "solo.md",
            "---\nid: solo\nschedule: '0 9 * * *'\ntitle: Solo\n---\n\nbody\n",
        );
        let missing_cfg = tmp.path().join(".orch.yml");
        let jobs = load_jobs(&missing_cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "solo");
    }

    // ──── Issue #3193: frontmatter `enabled: false` must be respected ────────

    #[test]
    fn scan_prompt_jobs_respects_enabled_false() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "disabled.md",
            "---\nid: disabled\nschedule: '0 9 * * *'\ntitle: Disabled\nenabled: false\n---\n\nbody\n",
        );
        let jobs = scan_prompt_jobs(tmp.path()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(!jobs[0].enabled, "job should be disabled via frontmatter");
    }

    #[test]
    fn scan_prompt_jobs_sets_prompt_file() {
        let tmp = tempdir().unwrap();
        write_prompt_job(
            tmp.path(),
            "morning.md",
            "---\nid: morning\nschedule: '0 9 * * *'\ntitle: Morning\n---\n\nbody\n",
        );
        let jobs = scan_prompt_jobs(tmp.path()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(
            jobs[0].prompt_file.is_some(),
            "prompt_file should be set for frontmatter jobs"
        );
    }

    #[test]
    fn save_jobs_does_not_persist_prompt_based_jobs() {
        let tmp = tempdir().unwrap();
        // A prompt-based job
        write_prompt_job(
            tmp.path(),
            "prompt.md",
            "---\nid: from-prompt\nschedule: '0 9 * * *'\ntitle: Prompt Job\n---\n\nbody\n",
        );
        // An inline job in .orch.yml
        let cfg = write_config(
            tmp.path(),
            "jobs:\n  - id: inline\n    schedule: \"0 10 * * *\"\n    task:\n      title: Inline\n      body: x\n",
        );
        let jobs = load_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 2);

        // save_jobs should only write the inline job, not the prompt-based one
        save_jobs(&cfg, &jobs).unwrap();

        let saved = load_jobs(&cfg).unwrap();
        assert_eq!(saved.len(), 2, "both jobs should still be loadable");
        let ids: Vec<&str> = saved.iter().map(|j| j.id.as_str()).collect();
        assert!(ids.contains(&"inline"));
        assert!(ids.contains(&"from-prompt"));
    }

    #[test]
    fn rewrite_frontmatter_enabled_replaces_existing_value() {
        let input = "---\nid: foo\nschedule: daily\nenabled: true\ntitle: Foo\n---\n\nbody\n";
        let out = rewrite_frontmatter_enabled(input, "false");
        assert!(
            out.contains("enabled: false"),
            "should replace enabled: true"
        );
        assert!(!out.contains("enabled: true"), "old value must be gone");
        assert!(out.contains("body"), "body must be preserved");
    }

    #[test]
    fn rewrite_frontmatter_enabled_inserts_when_absent() {
        let input = "---\nid: foo\nschedule: daily\ntitle: Foo\n---\n\nbody\n";
        let out = rewrite_frontmatter_enabled(input, "false");
        assert!(
            out.contains("enabled: false"),
            "should insert enabled: false"
        );
        assert!(out.contains("body"), "body must be preserved");
    }

    #[test]
    fn set_frontmatter_enabled_writes_file() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("job.md");
        fs::write(
            &path,
            "---\nid: foo\nschedule: daily\ntitle: Foo\nenabled: true\n---\n\nbody\n",
        )
        .unwrap();
        set_frontmatter_enabled(&path, false).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("enabled: false"));
        assert!(!content.contains("enabled: true"));
    }

    #[tokio::test]
    async fn tick_keeps_active_task_id_when_the_store_lookup_fails() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: nightly
    type: bash
    schedule: "* * * * *"
    command: "true"
"#,
        );
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let mut state = JobState::new("owner/repo", "nightly");
        state.active_task_id = Some("internal:1".to_string());
        store.upsert_job_state(&state).await.unwrap();
        // Job state still reads, the task lookup now fails with a query error
        sqlx::query("DROP TABLE tasks")
            .execute(store.pool())
            .await
            .unwrap();

        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);
        tick(&cfg, &backend, Some(&store), "owner/repo", None)
            .await
            .unwrap();

        let after = store
            .get_job_state("owner/repo", "nightly")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.active_task_id.as_deref(), Some("internal:1"));
        assert_eq!(after.last_run, None, "the job must not run again");
    }

    #[tokio::test]
    async fn tick_does_not_create_another_task_when_job_state_write_fails() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(
            tmp.path(),
            r#"
jobs:
  - id: mail
    schedule: "* * * * *"
    sandbox: false
    task:
      title: Mail
      body: body
"#,
        );
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "issue-4228/lost-persist";
        store.fail_next_job_state_writes(8);

        tick_with_store(&cfg, &store, repo).await;

        let tasks = store.list_all_internal(repo).await.unwrap();
        assert_eq!(tasks.len(), 1, "first tick should create one task");
        let task_id = format!("internal:{}", tasks[0].id);
        let saved = store
            .get_job_state(repo, "mail")
            .await
            .unwrap()
            .expect("last_run written before execute");
        assert_eq!(
            saved.active_task_id, None,
            "the created id must not be in SQLite after the upsert failed"
        );
        assert!(
            sandbox_off_for(&store, repo, tmp.path(), &task_id).await,
            "sandbox:false must still match the created task"
        );

        let mut state = saved;
        let past = chrono::Utc::now() - chrono::Duration::minutes(2);
        state.last_run = Some(past.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        store.upsert_job_state(&state).await.unwrap();

        tick_with_store(&cfg, &store, repo).await;

        let tasks = store.list_all_internal(repo).await.unwrap();
        assert_eq!(
            tasks.len(),
            1,
            "next period must not create another task while persist is outstanding"
        );
        assert!(sandbox_off_for(&store, repo, tmp.path(), &task_id).await);
    }

    /// Backend whose task has fixed labels, recording status moves and creates
    #[derive(Default)]
    struct RecordingBackend {
        labels: Vec<String>,
        get_error: Option<String>,
        pull: Option<PullRequestCompletion>,
        moves: Mutex<Vec<(String, Status)>>,
        creates: Mutex<u32>,
    }

    #[async_trait]
    impl TaskReader for RecordingBackend {
        async fn get_task(&self, id: &ExternalId) -> anyhow::Result<ExternalTask> {
            if let Some(e) = &self.get_error {
                anyhow::bail!("{e}");
            }
            let mut task = NoopBackend.get_task(id).await?;
            task.labels.clone_from(&self.labels);
            Ok(task)
        }

        async fn list_by_status(&self, _s: Status) -> anyhow::Result<Vec<ExternalTask>> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl TaskWriter for RecordingBackend {
        async fn create_task(
            &self,
            _t: &str,
            _b: &str,
            _l: &[String],
        ) -> anyhow::Result<ExternalId> {
            *self.creates.lock().unwrap() += 1;
            Ok(ExternalId("99".into()))
        }

        async fn set_labels(&self, _id: &ExternalId, _l: &[String]) -> anyhow::Result<()> {
            Ok(())
        }

        async fn remove_label(&self, _id: &ExternalId, _l: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn get_sub_issues(&self, _id: &ExternalId) -> anyhow::Result<Vec<ExternalId>> {
            Ok(vec![])
        }

        async fn update_status(&self, id: &ExternalId, status: Status) -> anyhow::Result<()> {
            self.moves.lock().unwrap().push((id.0.clone(), status));
            Ok(())
        }
    }

    #[async_trait]
    impl Conversation for RecordingBackend {
        async fn post_comment(&self, _id: &ExternalId, _b: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl MergeState for RecordingBackend {
        async fn pull_request_completion(
            &self,
            _repo: &str,
            _pr_number: i64,
        ) -> anyhow::Result<Option<PullRequestCompletion>> {
            Ok(self.pull.clone())
        }
    }

    #[async_trait]
    impl Tracker for RecordingBackend {
        fn name(&self) -> &'static str {
            "recording"
        }

        async fn health_check(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    const TASK_JOB: &str = r#"
jobs:
  - id: weekly
    schedule: "* * * * *"
    task:
      title: Weekly
      body: body
"#;

    const EXTERNAL_TASK_JOB: &str = r#"
jobs:
  - id: weekly
    schedule: "* * * * *"
    external: true
    task:
      title: Weekly
      body: body
"#;

    /// An internal task of the job in `status`, recorded as its active task
    async fn job_task(store: &TaskStore, repo: &str, status: TaskStatus) -> i64 {
        let id = store
            .create_internal(repo, "Weekly", "body", "cron", "weekly", None)
            .await
            .unwrap();
        store.update_status(id, status).await.unwrap();
        let mut state = JobState::new(repo, "weekly");
        state.active_task_id = Some(format!("internal:{id}"));
        store.upsert_job_state(&state).await.unwrap();
        id
    }

    async fn job_state(store: &TaskStore, repo: &str) -> JobState {
        store.get_job_state(repo, "weekly").await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn due_job_unblocks_its_blocked_internal_task() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let id = job_task(&store, repo, TaskStatus::Blocked).await;
        store.increment(id, "route_attempts").await.unwrap();
        store.increment(id, "attempts").await.unwrap();

        tick_with_store(&cfg, &store, repo).await;

        let task = store.get(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::New);
        assert_eq!(task.route_attempts, 0);
        assert_eq!(task.attempts, 0);
        let state = job_state(&store, repo).await;
        assert_eq!(state.active_task_id, Some(format!("internal:{id}")));
        assert!(state.last_run.is_some());
        assert_eq!(state.last_task_status.as_deref(), Some("new"));
        assert_eq!(store.list_all_internal(repo).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn due_job_moves_its_blocked_external_task_to_new() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), EXTERNAL_TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let mut state = JobState::new(repo, "weekly");
        state.active_task_id = Some("42".to_string());
        store.upsert_job_state(&state).await.unwrap();
        let recording = Arc::new(RecordingBackend {
            labels: vec!["status:blocked".to_string()],
            ..RecordingBackend::default()
        });
        let backend: Arc<dyn ExternalBackend> = Arc::clone(&recording) as _;

        tick(&cfg, &backend, Some(&store), repo, None)
            .await
            .unwrap();

        assert_eq!(
            *recording.moves.lock().unwrap(),
            vec![("42".to_string(), Status::New)]
        );
        assert_eq!(*recording.creates.lock().unwrap(), 0);
        let state = job_state(&store, repo).await;
        assert_eq!(state.active_task_id.as_deref(), Some("42"));
        assert!(state.last_run.is_some());
    }

    /// An external task `42` of the job, `status` in the store, with a `status:blocked` label
    async fn stale_blocked_external(
        store: &TaskStore,
        repo: &str,
        status: TaskStatus,
    ) -> (i64, Arc<RecordingBackend>) {
        let id = store
            .upsert_external(&crate::store::UpsertExternal {
                repo,
                ext_id: "42",
                title: "Weekly",
                body: "body",
                author: "",
                url: "",
                labels: &[],
                origin: "github",
            })
            .await
            .unwrap();
        store.update_status(id, status).await.unwrap();
        store.increment(id, "attempts").await.unwrap();
        let mut state = JobState::new(repo, "weekly");
        state.active_task_id = Some("42".to_string());
        store.upsert_job_state(&state).await.unwrap();
        let recording = Arc::new(RecordingBackend {
            labels: vec!["status:blocked".to_string()],
            ..RecordingBackend::default()
        });
        (id, recording)
    }

    #[tokio::test]
    async fn due_job_leaves_a_done_task_with_a_stale_blocked_label_done() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), EXTERNAL_TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let (id, recording) = stale_blocked_external(&store, repo, TaskStatus::Done).await;
        let backend: Arc<dyn ExternalBackend> = Arc::clone(&recording) as _;

        tick(&cfg, &backend, Some(&store), repo, None)
            .await
            .unwrap();

        let task = store.get(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Done);
        assert_eq!(task.attempts, 1);
        assert!(recording.moves.lock().unwrap().is_empty());
        assert_eq!(*recording.creates.lock().unwrap(), 1);
        assert_eq!(
            job_state(&store, repo).await.active_task_id.as_deref(),
            Some("99")
        );
    }

    #[tokio::test]
    async fn due_job_leaves_a_running_task_with_a_stale_blocked_label_running() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), EXTERNAL_TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let (id, recording) = stale_blocked_external(&store, repo, TaskStatus::InProgress).await;
        let backend: Arc<dyn ExternalBackend> = Arc::clone(&recording) as _;

        tick(&cfg, &backend, Some(&store), repo, None)
            .await
            .unwrap();

        let task = store.get(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::InProgress);
        assert_eq!(task.attempts, 1);
        assert!(recording.moves.lock().unwrap().is_empty());
        assert_eq!(*recording.creates.lock().unwrap(), 0);
        assert_eq!(
            job_state(&store, repo).await.active_task_id.as_deref(),
            Some("42")
        );
    }

    #[tokio::test]
    async fn due_job_leaves_a_task_in_review_with_a_stale_blocked_label_waiting_for_review() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), EXTERNAL_TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let (id, recording) = stale_blocked_external(&store, repo, TaskStatus::NeedsReview).await;
        let backend: Arc<dyn ExternalBackend> = Arc::clone(&recording) as _;

        tick(&cfg, &backend, Some(&store), repo, None)
            .await
            .unwrap();

        let task = store.get(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::NeedsReview);
        assert_eq!(task.attempts, 1);
        assert!(recording.moves.lock().unwrap().is_empty());
        assert_eq!(*recording.creates.lock().unwrap(), 0);
        assert_eq!(
            job_state(&store, repo).await.active_task_id.as_deref(),
            Some("42")
        );
    }

    #[tokio::test]
    async fn due_job_leaves_a_blocked_task_whose_pr_merged_for_the_merge_path() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let id = job_task(&store, repo, TaskStatus::Blocked).await;
        store
            .set_fields_silent(id, &[("pr_number", serde_json::json!(7))])
            .await
            .unwrap();
        let backend: Arc<dyn ExternalBackend> = Arc::new(RecordingBackend {
            pull: Some(PullRequestCompletion {
                merged: true,
                base_ref: "main".into(),
                default_branch: "main".into(),
                approved: true,
                closed: true,
            }),
            ..RecordingBackend::default()
        });

        tick(&cfg, &backend, Some(&store), repo, None)
            .await
            .unwrap();

        assert_eq!(store.get(id).await.unwrap().status, TaskStatus::Blocked);
        assert_eq!(store.list_all_internal(repo).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn due_job_creates_a_task_when_the_blocked_task_pr_was_closed_unmerged() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let id = job_task(&store, repo, TaskStatus::Blocked).await;
        store
            .set_fields_silent(id, &[("pr_number", serde_json::json!(7))])
            .await
            .unwrap();
        let backend: Arc<dyn ExternalBackend> = Arc::new(RecordingBackend {
            pull: Some(PullRequestCompletion {
                merged: false,
                base_ref: "main".into(),
                default_branch: "main".into(),
                approved: false,
                closed: true,
            }),
            ..RecordingBackend::default()
        });

        tick(&cfg, &backend, Some(&store), repo, None)
            .await
            .unwrap();

        assert_eq!(store.get(id).await.unwrap().status, TaskStatus::Blocked);
        let tasks = store.list_all_internal(repo).await.unwrap();
        assert_eq!(tasks.len(), 2);
        let created = tasks.iter().find(|t| t.id != id).unwrap();
        assert_eq!(
            job_state(&store, repo).await.active_task_id,
            Some(format!("internal:{}", created.id))
        );
    }

    #[tokio::test]
    async fn due_job_leaves_a_blocked_task_with_an_open_dependency_waiting() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let id = job_task(&store, repo, TaskStatus::Blocked).await;
        store
            .replace_dependencies(
                id,
                &[NewDependency {
                    repo: repo.to_string(),
                    number: 9,
                    source: DepSource::Cli,
                }],
            )
            .await
            .unwrap();

        tick_with_store(&cfg, &store, repo).await;

        assert_eq!(store.get(id).await.unwrap().status, TaskStatus::Waiting);
        assert_eq!(store.list_all_internal(repo).await.unwrap().len(), 1);
        let state = job_state(&store, repo).await;
        assert_eq!(state.active_task_id, Some(format!("internal:{id}")));
        assert_eq!(state.last_task_status.as_deref(), Some("waiting"));
    }

    #[tokio::test]
    async fn job_not_due_leaves_its_blocked_task_alone() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let id = job_task(&store, repo, TaskStatus::Blocked).await;
        store.increment(id, "route_attempts").await.unwrap();
        let mut state = job_state(&store, repo).await;
        let ahead = chrono::Utc::now() + chrono::Duration::minutes(1);
        let last_run = ahead.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        state.last_run = Some(last_run.clone());
        store.upsert_job_state(&state).await.unwrap();

        tick_with_store(&cfg, &store, repo).await;

        let task = store.get(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.route_attempts, 1);
        assert_eq!(job_state(&store, repo).await.last_run, Some(last_run));
        assert_eq!(store.list_all_internal(repo).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn due_job_creates_a_task_after_its_task_is_done() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let id = job_task(&store, repo, TaskStatus::Done).await;

        tick_with_store(&cfg, &store, repo).await;

        let tasks = store.list_all_internal(repo).await.unwrap();
        assert_eq!(tasks.len(), 2);
        let created = tasks.iter().find(|t| t.id != id).unwrap();
        assert_eq!(created.status, TaskStatus::New);
        assert_eq!(
            job_state(&store, repo).await.active_task_id,
            Some(format!("internal:{}", created.id))
        );
    }

    const NOT_FOUND: &str = "GitHub API GET https://api.github.com/repos/o/r/issues/42 failed (404 Not Found): Not Found";

    const SERVER_ERROR: &str = "GitHub API GET https://api.github.com/repos/o/r/issues/42 failed (500 Internal Server Error): boom";

    /// An external job with no task template, so running it leaves `last_task_status` alone
    const EXTERNAL_EMPTY_JOB: &str = r#"
jobs:
  - id: weekly
    schedule: "* * * * *"
    external: true
"#;

    /// Records `active_task_id` for the job and ticks once with `backend`
    async fn tick_external(
        config: &str,
        active_task_id: &str,
        backend: RecordingBackend,
    ) -> (JobState, Arc<RecordingBackend>) {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), config);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let mut state = JobState::new(repo, "weekly");
        state.active_task_id = Some(active_task_id.to_string());
        store.upsert_job_state(&state).await.unwrap();
        let recording = Arc::new(backend);
        let dyn_backend: Arc<dyn ExternalBackend> = Arc::clone(&recording) as _;

        tick(&cfg, &dyn_backend, Some(&store), repo, None)
            .await
            .unwrap();

        (job_state(&store, repo).await, recording)
    }

    #[tokio::test]
    async fn due_job_skips_while_its_internal_task_is_active() {
        for status in [TaskStatus::InProgress, TaskStatus::Waiting] {
            let tmp = tempdir().unwrap();
            let cfg = write_config(tmp.path(), TASK_JOB);
            let store = Arc::new(TaskStore::open_memory().await.unwrap());
            let repo = "owner/repo";
            let id = job_task(&store, repo, status).await;

            tick_with_store(&cfg, &store, repo).await;

            assert_eq!(store.list_all_internal(repo).await.unwrap().len(), 1);
            assert_eq!(store.get(id).await.unwrap().status, status);
            let state = job_state(&store, repo).await;
            assert_eq!(state.active_task_id, Some(format!("internal:{id}")));
            assert_eq!(state.last_run, None, "{status:?} must not run the job");
        }
    }

    #[tokio::test]
    async fn due_job_creates_a_task_when_its_internal_task_is_missing() {
        let tmp = tempdir().unwrap();
        let cfg = write_config(tmp.path(), TASK_JOB);
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let repo = "owner/repo";
        let mut state = JobState::new(repo, "weekly");
        state.active_task_id = Some("internal:999".to_string());
        store.upsert_job_state(&state).await.unwrap();

        tick_with_store(&cfg, &store, repo).await;

        let tasks = store.list_all_internal(repo).await.unwrap();
        assert_eq!(tasks.len(), 1);
        let state = job_state(&store, repo).await;
        assert_eq!(
            state.active_task_id,
            Some(format!("internal:{}", tasks[0].id))
        );
        assert!(state.last_run.is_some());
    }

    #[tokio::test]
    async fn due_job_clears_an_external_task_that_returns_404() {
        let backend = RecordingBackend {
            get_error: Some(NOT_FOUND.to_string()),
            ..RecordingBackend::default()
        };
        let (state, _) = tick_external(EXTERNAL_EMPTY_JOB, "42", backend).await;

        assert_eq!(state.active_task_id, None);
        assert_eq!(state.last_task_status.as_deref(), Some("error"));
        assert!(state.last_run.is_some());
    }

    #[tokio::test]
    async fn due_job_creates_a_task_after_its_external_task_returns_404() {
        let backend = RecordingBackend {
            get_error: Some(NOT_FOUND.to_string()),
            ..RecordingBackend::default()
        };
        let (state, recording) = tick_external(EXTERNAL_TASK_JOB, "42", backend).await;

        assert_eq!(*recording.creates.lock().unwrap(), 1);
        assert_eq!(state.active_task_id.as_deref(), Some("99"));
        assert_eq!(state.last_task_status.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn due_job_keeps_its_external_task_on_a_transient_error() {
        let backend = RecordingBackend {
            get_error: Some(SERVER_ERROR.to_string()),
            ..RecordingBackend::default()
        };
        let (state, recording) = tick_external(EXTERNAL_TASK_JOB, "42", backend).await;

        assert_eq!(*recording.creates.lock().unwrap(), 0);
        assert_eq!(state.active_task_id.as_deref(), Some("42"));
        assert_eq!(state.last_run, None);
        assert_eq!(state.last_task_status, None);
    }

    #[tokio::test]
    async fn due_job_treats_an_external_task_without_a_status_label_as_active() {
        let (state, recording) =
            tick_external(EXTERNAL_TASK_JOB, "42", RecordingBackend::default()).await;

        assert_eq!(*recording.creates.lock().unwrap(), 0);
        assert!(recording.moves.lock().unwrap().is_empty());
        assert_eq!(state.active_task_id.as_deref(), Some("42"));
        assert_eq!(state.last_run, None);
    }

    #[tokio::test]
    async fn due_job_treats_an_empty_active_task_id_as_none() {
        // A lookup would fail and skip the tick, so a created task shows none ran
        let backend = RecordingBackend {
            get_error: Some(SERVER_ERROR.to_string()),
            ..RecordingBackend::default()
        };
        let (state, recording) = tick_external(EXTERNAL_TASK_JOB, "", backend).await;

        assert_eq!(*recording.creates.lock().unwrap(), 1);
        assert_eq!(state.active_task_id.as_deref(), Some("99"));
        assert!(state.last_run.is_some());
    }

    fn weekly_job(external: bool) -> Job {
        Job {
            id: "weekly".to_string(),
            r#type: "task".to_string(),
            schedule: "* * * * *".to_string(),
            task: None,
            command: None,
            dir: None,
            enabled: true,
            external,
            notify: false,
            notify_target: None,
            sandbox: None,
            prompt_file: None,
        }
    }

    async fn external_active_task(backend: RecordingBackend) -> ActiveTask {
        let backend: Arc<dyn ExternalBackend> = Arc::new(backend);
        active_task(&weekly_job(true), "42", &backend, None, "owner/repo").await
    }

    async fn internal_active_task(status: TaskStatus) -> (i64, ActiveTask) {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let id = job_task(&store, "owner/repo", status).await;
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);
        let found = active_task(
            &weekly_job(false),
            &format!("internal:{id}"),
            &backend,
            Some(&store),
            "owner/repo",
        )
        .await;
        (id, found)
    }

    #[tokio::test]
    async fn active_task_reads_external_status_labels() {
        let labelled = |label: &str| RecordingBackend {
            labels: vec!["other".to_string(), label.to_string()],
            ..RecordingBackend::default()
        };
        for label in ["status:in_progress", "status:waiting", "status:approved"] {
            assert_eq!(
                external_active_task(labelled(label)).await,
                ActiveTask::Running
            );
        }
        assert_eq!(
            external_active_task(RecordingBackend::default()).await,
            ActiveTask::Running
        );
        assert_eq!(
            external_active_task(labelled("status:blocked")).await,
            ActiveTask::Blocked { store_id: None }
        );
        assert_eq!(
            external_active_task(labelled("status:done")).await,
            ActiveTask::Finished
        );
    }

    #[tokio::test]
    async fn active_task_tells_an_external_404_from_a_transient_error() {
        let failing = |e: &str| RecordingBackend {
            get_error: Some(e.to_string()),
            ..RecordingBackend::default()
        };
        assert_eq!(
            external_active_task(failing(NOT_FOUND)).await,
            ActiveTask::Gone { error_status: true }
        );
        assert_eq!(
            external_active_task(failing(SERVER_ERROR)).await,
            ActiveTask::Unreadable
        );
    }

    #[tokio::test]
    async fn active_task_reads_the_internal_task_status() {
        for status in [
            TaskStatus::New,
            TaskStatus::Routed,
            TaskStatus::InProgress,
            TaskStatus::NeedsReview,
            TaskStatus::InReview,
            TaskStatus::Approved,
            TaskStatus::Waiting,
        ] {
            assert_eq!(
                internal_active_task(status).await.1,
                ActiveTask::Running,
                "{status:?}"
            );
        }
        let (id, found) = internal_active_task(TaskStatus::Blocked).await;
        assert_eq!(found, ActiveTask::Blocked { store_id: Some(id) });
        assert_eq!(
            internal_active_task(TaskStatus::Done).await.1,
            ActiveTask::Finished
        );
    }

    #[tokio::test]
    async fn active_task_clears_an_internal_task_it_cannot_find() {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);
        let job = weekly_job(false);
        let gone = ActiveTask::Gone {
            error_status: false,
        };

        let missing = active_task(&job, "internal:999", &backend, Some(&store), "owner/repo").await;
        assert_eq!(missing, gone);
        let no_store = active_task(&job, "internal:1", &backend, None, "owner/repo").await;
        assert_eq!(no_store, gone);
    }

    #[tokio::test]
    async fn active_task_is_unreadable_when_the_store_fails() {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        sqlx::query("DROP TABLE tasks")
            .execute(store.pool())
            .await
            .unwrap();
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);

        let found = active_task(
            &weekly_job(false),
            "internal:1",
            &backend,
            Some(&store),
            "owner/repo",
        )
        .await;
        assert_eq!(found, ActiveTask::Unreadable);
    }

    #[test]
    fn not_found_error_ignores_a_404_inside_the_issue_number() {
        let transient = anyhow::anyhow!(
            "GitHub API GET https://api.github.com/repos/o/r/issues/1404 failed (500 Internal Server Error): boom"
        );
        assert!(!is_not_found_error(&transient));
        let missing = anyhow::anyhow!(
            "GitHub API GET https://api.github.com/repos/o/r/issues/1404 failed (404 Not Found): Not Found"
        );
        assert!(is_not_found_error(&missing));
    }

    #[test]
    fn not_found_error_is_true_for_a_deleted_issue() {
        let deleted = anyhow::anyhow!(
            "GitHub API GET https://api.github.com/repos/o/r/issues/7 failed (410 Gone): This issue was deleted"
        );
        assert!(is_not_found_error(&deleted));
        let in_number = anyhow::anyhow!(
            "GitHub API GET https://api.github.com/repos/o/r/issues/1410 failed (502 Bad Gateway): boom"
        );
        assert!(!is_not_found_error(&in_number));
    }
}
