//! Per-task state folders `state/<owner>/<repo>/tasks/<id>` and `<id>-review`, with every attempt's
//! prompts and output. The daily pass removes the ones nothing reads, never a worktree or a branch

use std::collections::{HashMap, HashSet};
use std::fs as std_fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use tokio::fs;
use tokio::task;

use super::{RUN_OUTPUT_RETENTION_DAYS, RUN_PRUNE_INTERVAL_SECS, STATE_ACTIVE_HOURS};
use crate::channels::tmux as tmux_channel;
use crate::config;
use crate::store::{TaskStatus, TaskStore};
use crate::sys::disk;
use crate::sys::home;
use crate::sys::tmux::TmuxManager;

// Process-local, so each machine sweeps its own state folder once a day
static LAST_SWEEP: Mutex<Option<SystemTime>> = Mutex::new(None);

/// Why a folder goes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// Its task has been done longer than the retention
    Done,
    /// No task in the database has its name, and nothing in it changed for the retention
    NoTask,
    /// Its project left the config, and nothing in it changed for the retention
    LeftConfig,
}

impl Why {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Done => "task done",
            Self::NoTask => "no task",
            Self::LeftConfig => "project not in the config",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Removal {
    pub path: PathBuf,
    pub bytes: u64,
    pub why: Why,
}

/// A task's status and when it last entered done
#[derive(Debug, Clone, Copy)]
pub(crate) struct Known {
    pub status: Option<TaskStatus>,
    pub done_at: Option<DateTime<Utc>>,
}

/// What the plan needs besides the folders
pub(crate) struct Inputs<'a> {
    /// Repos in the config, None when the config could not be read
    pub configured: Option<&'a HashSet<String>>,
    /// Keyed by `(repo, folder name without -review)`
    pub tasks: &'a HashMap<(String, String), Known>,
    pub now: SystemTime,
}

fn days(n: i32) -> Duration {
    Duration::from_secs(u64::try_from(n).unwrap_or(0) * 24 * 60 * 60)
}

fn older_than(now: SystemTime, time: Option<SystemTime>, age: Duration) -> bool {
    time.is_some_and(|t| now.duration_since(t).is_ok_and(|d| d > age))
}

/// The folders the pass removes. `is_live(repo, folder)` is true while an agent session runs for
/// the folder, and a task or review folder with a live twin is kept as well
pub(crate) fn plan(
    state: &Path,
    inputs: &Inputs<'_>,
    is_live: impl Fn(&str, &str) -> bool,
) -> Vec<Removal> {
    let retention = days(RUN_OUTPUT_RETENTION_DAYS);
    let active = Duration::from_secs(STATE_ACTIVE_HOURS * 60 * 60);
    let mut out = Vec::new();
    for (repo, tasks_dir) in task_roots(state) {
        let left_config = inputs.configured.is_some_and(|c| !c.contains(&repo));
        let Ok(entries) = std_fs::read_dir(&tasks_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let key = name.strip_suffix("-review").unwrap_or(&name).to_string();
            if is_live(&repo, &key) || is_live(&repo, &format!("{key}-review")) {
                continue;
            }

            let path = entry.path();
            let (bytes, newest) = disk::size_and_newest(&path);
            // A folder written lately may belong to an attempt that still runs
            if !older_than(inputs.now, newest, active) {
                continue;
            }

            let unchanged = older_than(inputs.now, newest, retention);
            let why = match inputs.tasks.get(&(repo.clone(), key)) {
                Some(k) if k.status != Some(TaskStatus::Done) => None,
                Some(k) if older_than(inputs.now, k.done_at.map(SystemTime::from), retention) => {
                    Some(Why::Done)
                }
                _ if left_config && unchanged => Some(Why::LeftConfig),
                Some(k) if k.done_at.is_none() && unchanged => Some(Why::Done),
                None if unchanged => Some(Why::NoTask),
                _ => None,
            };
            if let Some(why) = why {
                out.push(Removal { path, bytes, why });
            }
        }
    }

    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// `(owner/repo, its tasks folder)` for every repo under the state folder
fn task_roots(state: &Path) -> Vec<(String, PathBuf)> {
    let mut roots = Vec::new();
    for owner in subdirs(state) {
        for repo in subdirs(&owner) {
            let tasks = repo.join("tasks");
            if !tasks.is_dir() {
                continue;
            }
            let (Some(o), Some(r)) = (owner.file_name(), repo.file_name()) else {
                continue;
            };
            roots.push((
                format!("{}/{}", o.to_string_lossy(), r.to_string_lossy()),
                tasks,
            ));
        }
    }
    roots
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    std_fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Each task's status and done time, keyed as [`Inputs::tasks`]
pub(crate) async fn known_tasks(
    store: &TaskStore,
) -> anyhow::Result<HashMap<(String, String), Known>> {
    let rows = store.task_folder_index().await?;
    Ok(rows
        .into_iter()
        .map(|(repo, key, status, done_at)| {
            let known = Known {
                status: TaskStatus::from_str(&status),
                done_at: done_at
                    .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
                    .map(|t| t.with_timezone(&Utc)),
            };
            ((repo, key), known)
        })
        .collect())
}

/// The plan for this machine's state folder
pub(crate) async fn collect(store: &TaskStore) -> anyhow::Result<Vec<Removal>> {
    let state = home::state_dir()?;
    let tasks = known_tasks(store).await?;
    let configured: Option<HashSet<String>> = config::get_projects_with_paths()
        .ok()
        .filter(|p| !p.is_empty())
        .map(|p| p.into_iter().map(|(repo, _)| repo).collect());
    let sessions: HashSet<String> = tmux_channel::list_orch_sessions()
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();

    task::spawn_blocking(move || {
        let tmux = TmuxManager::new();
        let inputs = Inputs {
            configured: configured.as_ref(),
            tasks: &tasks,
            now: SystemTime::now(),
        };
        plan(&state, &inputs, |repo, folder| {
            sessions.contains(&tmux.session_name(repo, folder))
        })
    })
    .await
    .map_err(Into::into)
}

/// Remove the planned folders. Returns how many went and how many failed
pub(crate) async fn remove(removals: &[Removal]) -> (usize, usize) {
    let mut removed = 0;
    let mut failed = 0;
    for r in removals {
        match fs::remove_dir_all(&r.path).await {
            Ok(()) => removed += 1,
            Err(e) => {
                tracing::warn!(path = %r.path.display(), err = %e, "could not remove a task state folder");
                failed += 1;
            }
        }
    }
    (removed, failed)
}

fn sweep_due(now: SystemTime) -> bool {
    let mut last = LAST_SWEEP.lock().unwrap_or_else(PoisonError::into_inner);
    let interval = Duration::from_secs(u64::try_from(RUN_PRUNE_INTERVAL_SECS).unwrap_or(0));
    if last.is_some_and(|l| now.duration_since(l).is_ok_and(|d| d < interval)) {
        return false;
    }
    *last = Some(now);
    true
}

/// Remove the state folders nothing reads, once a day on every machine
pub(crate) async fn prune_state_folders(store: &TaskStore) -> anyhow::Result<()> {
    if !sweep_due(SystemTime::now()) {
        return Ok(());
    }

    let removals = collect(store).await?;
    if removals.is_empty() {
        return Ok(());
    }

    let state = home::state_dir()?;
    let before = disk::free_bytes(&state).await;
    let (removed, failed) = remove(&removals).await;
    let after = disk::free_bytes(&state).await;
    let gained = match (before, after) {
        (Some(b), Some(a)) => a.saturating_sub(b),
        _ => 0,
    };
    tracing::info!(
        removed,
        failed,
        gained_bytes = gained,
        "removed old task state folders"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    struct Fixture {
        _dir: tempfile::TempDir,
        state: PathBuf,
        now: SystemTime,
        tasks: HashMap<(String, String), Known>,
        configured: HashSet<String>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            std_fs::create_dir_all(&state).unwrap();
            Self {
                _dir: dir,
                state,
                now: SystemTime::now(),
                tasks: HashMap::new(),
                configured: HashSet::from(["o/r".to_string()]),
            }
        }

        /// A task folder with one attempt whose entries were last changed `age` ago
        fn folder(&self, repo: &str, name: &str, age: Duration) -> PathBuf {
            let path = self.state.join(repo).join("tasks").join(name);
            let attempts = path.join("attempts");
            let attempt = attempts.join("1");
            let output = attempt.join("output.json");
            std_fs::create_dir_all(&attempt).unwrap();
            std_fs::write(&output, "{}").unwrap();
            let when = self.now - age;
            File::options()
                .write(true)
                .open(&output)
                .unwrap()
                .set_modified(when)
                .unwrap();
            for p in [&attempt, &attempts, &path] {
                File::open(p).unwrap().set_modified(when).unwrap();
            }
            path
        }

        fn task(&mut self, repo: &str, key: &str, status: TaskStatus, done_ago: Option<Duration>) {
            let done_at = done_ago.map(|d| DateTime::<Utc>::from(self.now - d));
            self.tasks.insert(
                (repo.to_string(), key.to_string()),
                Known {
                    status: Some(status),
                    done_at,
                },
            );
        }

        fn inputs(&self) -> Inputs<'_> {
            Inputs {
                configured: Some(&self.configured),
                tasks: &self.tasks,
                now: self.now,
            }
        }

        fn plan(&self) -> Vec<PathBuf> {
            self.plan_live(|_, _| false)
        }

        fn plan_live(&self, is_live: impl Fn(&str, &str) -> bool) -> Vec<PathBuf> {
            plan(&self.state, &self.inputs(), is_live)
                .into_iter()
                .map(|r| r.path)
                .collect()
        }
    }

    #[test]
    fn a_task_done_over_the_retention_goes_with_its_review_folder() {
        let mut f = Fixture::new();
        let own = f.folder("o/r", "10", 40 * DAY);
        let review = f.folder("o/r", "10-review", 40 * DAY);
        f.task("o/r", "10", TaskStatus::Done, Some(31 * DAY));
        assert_eq!(f.plan(), vec![own, review]);
    }

    #[test]
    fn a_task_done_inside_the_retention_stays() {
        let mut f = Fixture::new();
        f.folder("o/r", "11", 40 * DAY);
        f.folder("o/r", "11-review", 40 * DAY);
        f.task("o/r", "11", TaskStatus::Done, Some(29 * DAY));
        assert!(f.plan().is_empty());
    }

    #[test]
    fn a_task_that_is_not_done_keeps_its_folders_whatever_their_age() {
        let mut f = Fixture::new();
        for (i, status) in [
            TaskStatus::Blocked,
            TaskStatus::Waiting,
            TaskStatus::New,
            TaskStatus::Routed,
            TaskStatus::InProgress,
            TaskStatus::NeedsReview,
            TaskStatus::InReview,
            TaskStatus::Approved,
        ]
        .into_iter()
        .enumerate()
        {
            let key = format!("{}", 100 + i);
            f.folder("o/r", &key, 400 * DAY);
            f.folder("o/r", &format!("{key}-review"), 400 * DAY);
            f.folder("gone/repo", &key, 400 * DAY);
            f.task("o/r", &key, status, None);
            f.task("gone/repo", &key, status, Some(400 * DAY));
        }
        assert!(f.plan().is_empty());
    }

    #[test]
    fn a_folder_with_no_task_goes_after_the_retention_without_a_change() {
        let f = Fixture::new();
        let old = f.folder("o/r", "internal:7", 31 * DAY);
        f.folder("o/r", "internal:8", 29 * DAY);
        assert_eq!(f.plan(), vec![old]);
    }

    #[test]
    fn every_folder_of_a_project_not_in_the_config_goes_after_the_retention() {
        let mut f = Fixture::new();
        let a = f.folder("gone/repo", "1", 31 * DAY);
        let b = f.folder("gone/repo", "1-review", 31 * DAY);
        let c = f.folder("gone/repo", "2", 31 * DAY);
        f.folder("gone/repo", "3", 10 * DAY);
        // Done lately, but nothing reads the folder of a project orch no longer runs
        f.task("gone/repo", "2", TaskStatus::Done, Some(DAY));
        assert_eq!(f.plan(), vec![a, b, c]);
    }

    #[test]
    fn a_running_attempt_keeps_its_folder_and_its_twin() {
        let mut f = Fixture::new();
        f.folder("o/r", "12", 40 * DAY);
        f.folder("o/r", "12-review", 40 * DAY);
        f.task("o/r", "12", TaskStatus::Done, Some(40 * DAY));
        assert!(f.plan_live(|_, folder| folder == "12-review").is_empty());
    }

    #[test]
    fn a_folder_written_in_the_last_hours_stays() {
        let mut f = Fixture::new();
        f.folder("o/r", "13", Duration::from_secs(60));
        f.task("o/r", "13", TaskStatus::Done, Some(40 * DAY));
        assert!(f.plan().is_empty());
    }

    #[tokio::test]
    async fn a_plan_removes_nothing_and_remove_deletes_what_it_lists() {
        let mut f = Fixture::new();
        let own = f.folder("o/r", "14", 40 * DAY);
        let keep = f.folder("o/r", "15", 40 * DAY);
        f.task("o/r", "14", TaskStatus::Done, Some(40 * DAY));
        f.task("o/r", "15", TaskStatus::Blocked, None);

        let planned = plan(&f.state, &f.inputs(), |_, _| false);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].path, own);
        assert_eq!(planned[0].why, Why::Done);
        assert!(planned[0].bytes > 0);
        assert!(own.exists(), "planning removes nothing");

        assert_eq!(remove(&planned).await, (1, 0));
        assert!(!own.exists());
        assert!(keep.exists());
    }

    #[test]
    fn the_sweep_runs_once_a_day() {
        let now = SystemTime::now() + 400 * DAY;
        assert!(sweep_due(now));
        assert!(!sweep_due(now + Duration::from_secs(60)));
        assert!(sweep_due(now + 2 * DAY));
    }

    #[tokio::test]
    async fn known_tasks_reads_status_and_done_time() {
        let store = TaskStore::open_memory().await.unwrap();
        let id = store
            .create_internal("o/r", "t", "b", "manual", "m:1", None)
            .await
            .unwrap();
        store.update_status(id, TaskStatus::Done).await.unwrap();
        let tasks = known_tasks(&store).await.unwrap();
        let key = store.get(id).await.unwrap().external_id.unwrap_or_default();
        let key = if key.is_empty() {
            format!("internal:{id}")
        } else {
            key
        };
        let known = tasks.get(&("o/r".to_string(), key)).unwrap();
        assert_eq!(known.status, Some(TaskStatus::Done));
        assert!(known.done_at.is_some());
    }
}
