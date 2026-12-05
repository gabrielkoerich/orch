use super::dispatch::block_task_without_project;
use super::dispatch::group_orphaned_routed_tasks;
use super::dispatch::route_is_pinned;
use super::tests::MockBackend;
use super::*;
use crate::channels::transport::Transport;
use crate::cooldown;
use crate::engine::router::Router;
use crate::engine::router::RouterConfig;
use crate::engine::runner::NoProjectDir;
use crate::engine::runner::TaskRunner;
use crate::engine::runner::WeightSignal;
use crate::engine::tasks::TaskManager;
use crate::engine::tasks::dispatch_guard::DispatchGuard;
use crate::store::DepSource;
use crate::store::NewDependency;
use crate::store::StoreRoute;
use crate::store::Task;
use crate::store::TaskStatus as DbStatus;
use crate::store::TaskStatus;
use crate::store::TaskStore;
use crate::store::UpsertExternal;
use crate::sys::tmux::TmuxManager;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::RwLock;
use tokio::time;
use tracing::subscriber;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::MakeWriter;

struct DispatchHarness {
    store: Arc<TaskStore>,
    backend: Arc<dyn ExternalBackend>,
    task_manager: Arc<TaskManager>,
    tmux: Arc<TmuxManager>,
    runner: Arc<TaskRunner>,
    capture: Arc<CaptureService>,
    semaphore: Arc<Semaphore>,
    weight_tx: mpsc::Sender<WeightSignal>,
    dispatching: Arc<DashMap<String, String>>,
}

impl DispatchHarness {
    async fn new() -> Self {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let backend: Arc<dyn ExternalBackend> = Arc::new(MockBackend::new());
        let task_manager = Arc::new(TaskManager::with_store(
            Arc::clone(&backend),
            Arc::clone(&store),
            "owner/repo".to_string(),
        ));
        let transport = Arc::new(Transport::new());
        let (weight_tx, _weight_rx) = mpsc::channel(16);
        Self {
            store,
            backend,
            task_manager,
            tmux: Arc::new(TmuxManager::new()),
            runner: Arc::new(TaskRunner::new("owner/repo".to_string())),
            capture: Arc::new(CaptureService::new(transport)),
            semaphore: Arc::new(Semaphore::new(4)),
            weight_tx,
            dispatching: Arc::new(DashMap::new()),
        }
    }

    async fn insert_routed(
        &self,
        ext_id: &str,
        agent: &str,
        model: &str,
        reason: &str,
        extra: &[(&str, serde_json::Value)],
    ) -> i64 {
        let id = self
            .store
            .upsert_external(&UpsertExternal {
                repo: "owner/repo",
                ext_id,
                title: "Routed task",
                body: "",
                author: "user",
                url: &format!("https://github.com/owner/repo/issues/{ext_id}"),
                labels: &[],
                origin: "github",
            })
            .await
            .unwrap();
        self.store
            .store_route(&StoreRoute {
                id,
                agent,
                model: Some(model),
                complexity: "medium",
                estimate: 0,
                reason,
                profile: "{}",
            })
            .await
            .unwrap();
        if !extra.is_empty() {
            self.store.set_fields(id, extra).await.unwrap();
        }
        self.store
            .update_status(id, DbStatus::Routed)
            .await
            .unwrap();
        id
    }

    async fn dispatch(&self) {
        let dispatch_mode = DispatchMode {
            is_degraded: false,
            healthy_agents: 1,
            threshold: 1,
        };
        tick_dispatch_tasks(
            &self.backend,
            &self.tmux,
            "owner/repo",
            &self.runner,
            &self.capture,
            &self.semaphore,
            &self.task_manager,
            &self.weight_tx,
            dispatch_mode,
            &self.dispatching,
            &self.store,
            &HashMap::new(),
        )
        .await
        .unwrap();
    }

    fn hold_preparation(&mut self, limit: Duration, step: &str) {
        self.runner = Arc::new(
            TaskRunner::new("owner/repo".to_string())
                .with_store(Arc::clone(&self.store))
                .with_prep_limit(limit)
                .with_prep_hold(step),
        );
    }

    async fn internal_routed(&self, title: &str) -> (i64, String) {
        let id = self
            .store
            .create_internal("owner/repo", title, "", "test", "1", None)
            .await
            .unwrap();
        self.store
            .store_route(&StoreRoute {
                id,
                agent: "claude",
                model: Some("sonnet"),
                complexity: "medium",
                estimate: 0,
                reason: "test",
                profile: "{}",
            })
            .await
            .unwrap();
        self.store
            .update_status(id, DbStatus::Routed)
            .await
            .unwrap();
        (id, format!("internal:{id}"))
    }

    async fn wait_for_prep_timeout(&self, id: i64, task_id: &str) -> Task {
        let key = format!("owner/repo/{task_id}");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let task = self.store.get(id).await.unwrap();
            if !self.dispatching.contains_key(&key)
                && task.status == DbStatus::Routed
                && task
                    .last_error
                    .contains("preparation timed out at step guards")
            {
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "preparation did not return the task to routed: status={:?} error={} held={}",
                task.status,
                task.last_error,
                self.dispatching.contains_key(&key)
            );
            time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Regression test for #1361: tick_dispatch_tasks previously accepted
/// `&Arc<RwLock<Router>>` and called `router_arc.read().await` internally.
/// The main loop already held a write lock on the same RwLock, so the read
/// could never be acquired — guaranteed deadlock on every tick with routed
/// tasks.
///
/// The fix changed the signature to accept `&Router` directly (the caller
/// already has the dereferenced guard), eliminating the lock re-acquisition.
///
/// This test verifies the function completes within 2 seconds when the
/// caller holds the write lock — the old code would deadlock here.
#[tokio::test]
async fn dispatch_does_not_deadlock_under_write_lock() {
    let store = Arc::new(TaskStore::open_memory().await.unwrap());
    let mock = MockBackend::new();
    let backend: Arc<dyn ExternalBackend> = Arc::new(mock);
    let task_manager = Arc::new(TaskManager::with_store(
        Arc::clone(&backend),
        Arc::clone(&store),
        "owner/repo".to_string(),
    ));
    let tmux = Arc::new(TmuxManager::new());
    let semaphore = Arc::new(Semaphore::new(4));
    let (weight_tx, _weight_rx) = mpsc::channel(16);
    let dispatching = Arc::new(DashMap::new());
    let transport = Arc::new(Transport::new());
    let capture = Arc::new(CaptureService::new(transport));

    let router_config = RouterConfig::default();
    let router = Router::new_for_test(router_config, vec!["claude".to_string()]);
    let router_arc = Arc::new(RwLock::new(router));

    // Simulate what the main loop does: hold a write lock, snapshot
    // dispatch mode, then call tick_dispatch_tasks without passing any
    // lock guard into async dispatch work.
    let write_guard = router_arc.write().await;
    let dispatch_mode = dispatch_mode_from_router(&write_guard);

    let result = time::timeout(
        Duration::from_secs(2),
        tick_dispatch_tasks(
            &backend,
            &tmux,
            "owner/repo",
            &Arc::new(TaskRunner::new("owner/repo".to_string())),
            &capture,
            &semaphore,
            &task_manager,
            &weight_tx,
            dispatch_mode,
            &dispatching,
            &store,
            &HashMap::new(),
        ),
    )
    .await;

    assert!(
        result.is_ok(),
        "tick_dispatch_tasks deadlocked! It tried to acquire a read lock \
             on router_arc while a write lock was already held (issue #1361)"
    );
}

#[test]
fn route_is_pinned_detects_label_and_retry_force() {
    assert!(route_is_pinned("label agent:claude"));
    assert!(route_is_pinned("forced via retry --agent grok"));
    assert!(!route_is_pinned("round_robin (index 0 of 2 agents)"));
    assert!(!route_is_pinned("re-dispatch after review changes"));
    assert!(!route_is_pinned("test"));
}

/// An unpinned route that cooled after routing goes back to New (#3599, #4203)
#[tokio::test]
async fn dispatch_resets_a_cooled_unpinned_route_to_new() {
    let harness = DispatchHarness::new().await;
    let id = harness
        .insert_routed(
            "999",
            "minimax",
            "opus",
            "test",
            &[
                ("branch", serde_json::json!("gh-issue-999")),
                ("worktree", serde_json::json!("/tmp/wt-999")),
                ("pr_number", serde_json::json!(42)),
                ("attempts", serde_json::json!(2)),
                ("route_attempts", serde_json::json!(1)),
            ],
        )
        .await;

    cooldown::set_model_cooldown("minimax", "opus", 300, "rate_limit_usage_window").await;

    harness.dispatch().await;

    let task = harness.store.get(id).await.unwrap();
    assert_eq!(
        task.status,
        DbStatus::New,
        "unpinned cooled route must go back to New so the next route pass can pick a free agent"
    );
    assert!(task.agent.is_none(), "stored agent must be cleared");
    assert!(task.model.is_none(), "stored model must be cleared");
    assert!(
        task.route_reason.is_empty(),
        "stored route reason must be cleared"
    );
    assert_eq!(task.branch, "gh-issue-999");
    assert_eq!(task.worktree, "/tmp/wt-999");
    assert_eq!(task.pr_number, Some(42));
    assert_eq!(task.attempts, 2);
    assert_eq!(task.route_attempts, 1);
    assert!(
        harness.dispatching.is_empty(),
        "dispatch guard must be released when resetting a stale-cooldown task"
    );
}

/// An empty stored model with no label and no map entry for this complexity goes back to New (#4314)
#[tokio::test]
#[serial_test::serial(orch_home)]
async fn dispatch_resets_a_routed_task_with_no_model_to_new() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.yml"),
        "model_map:\n  simple:\n    claude: haiku\n",
    )
    .unwrap();
    // SAFETY: nextest runs each test in its own process, so no other test touches the environment
    unsafe { env::set_var("ORCH_HOME", home.path()) };

    let harness = DispatchHarness::new().await;
    let id = harness
        .insert_routed(
            "4314",
            "claude",
            "",
            "test",
            &[("attempts", serde_json::json!(1))],
        )
        .await;

    harness.dispatch().await;

    let task = harness.store.get(id).await.unwrap();
    // SAFETY: nextest runs each test in its own process, so no other test touches the environment
    unsafe { env::remove_var("ORCH_HOME") };

    assert_eq!(
        task.status,
        DbStatus::New,
        "a routed task with no model must go back to New so routing can pick one"
    );
    assert!(task.agent.is_none(), "stored agent must be cleared");
    assert!(task.model.is_none() || task.model.as_deref() == Some(""));
    assert!(
        task.route_reason.is_empty(),
        "stored route reason must be cleared"
    );
    assert_eq!(task.attempts, 1);
    assert!(harness.dispatching.is_empty());
}

/// An `agent:` label pin waits out the cooled agent instead of re-routing
#[tokio::test]
async fn dispatch_keeps_a_label_pinned_task_waiting_on_a_cooled_agent() {
    let harness = DispatchHarness::new().await;
    let id = harness
        .insert_routed(
            "1001",
            "pinned-agent",
            "pinned-model",
            "label agent:pinned-agent",
            &[],
        )
        .await;

    cooldown::set_model_cooldown(
        "pinned-agent",
        "pinned-model",
        300,
        "rate_limit_usage_window",
    )
    .await;

    harness.dispatch().await;
    let first = harness.store.get(id).await.unwrap();
    assert_eq!(first.status, DbStatus::Routed);
    assert_eq!(first.agent.as_deref(), Some("pinned-agent"));
    assert_eq!(first.model.as_deref(), Some("pinned-model"));
    assert!(
        first.last_error.starts_with("waiting for cooled "),
        "first wait must record last_error so later ticks can stay quiet: {}",
        first.last_error
    );
    let recorded = first.last_error.clone();

    harness.dispatch().await;
    let second = harness.store.get(id).await.unwrap();
    assert_eq!(second.status, DbStatus::Routed);
    assert_eq!(second.agent.as_deref(), Some("pinned-agent"));
    assert_eq!(second.last_error, recorded);
    assert!(harness.dispatching.is_empty());
}

/// After dispatch resets a cooled route, the next route pass picks a free agent
#[tokio::test]
async fn cooled_routed_task_is_rerouted_to_a_free_agent_within_two_ticks() {
    let harness = DispatchHarness::new().await;
    let id = harness
        .insert_routed(
            "1002",
            "cooled-agent",
            "cool-model",
            "round_robin (index 0 of 2 agents)",
            &[],
        )
        .await;

    cooldown::set_agent_cooldown("cooled-agent", 3600).await;
    harness.dispatch().await;
    assert_eq!(
        harness.store.get(id).await.unwrap().status,
        DbStatus::New,
        "first tick must clear the cooled route"
    );

    let mut tier = HashMap::new();
    tier.insert("cooled-agent".into(), vec!["cool-model".into()]);
    tier.insert("free-agent".into(), vec!["free-model".into()]);
    let mut model_map = HashMap::new();
    for complexity in ["simple", "medium", "complex"] {
        model_map.insert(complexity.to_string(), tier.clone());
    }
    let config = RouterConfig {
        mode: "round_robin".into(),
        agents: vec!["cooled-agent".into(), "free-agent".into()],
        model_map,
        ..Default::default()
    };
    let mut router = Router::new_for_test(config, vec!["cooled-agent".into(), "free-agent".into()]);
    let mut quota = RoutingTickQuota::new(10);
    tick_route_tasks(
        &harness.backend,
        &harness.task_manager,
        &mut router,
        &harness.store,
        "owner/repo",
        &mut quota,
    )
    .await
    .unwrap();

    let task = harness.store.get(id).await.unwrap();
    assert_eq!(task.status, DbStatus::Routed);
    assert_eq!(
        task.agent.as_deref(),
        Some("free-agent"),
        "second tick must route the unpinned task to the free agent"
    );
}

#[tokio::test]
async fn dispatch_skips_a_task_with_an_open_dependency() {
    let store = Arc::new(TaskStore::open_memory().await.unwrap());
    let mock = MockBackend::new();
    let backend: Arc<dyn ExternalBackend> = Arc::new(mock);
    let task_manager = Arc::new(TaskManager::with_store(
        Arc::clone(&backend),
        Arc::clone(&store),
        "owner/repo".to_string(),
    ));
    let tmux = Arc::new(TmuxManager::new());
    let runner = Arc::new(TaskRunner::new("owner/repo".to_string()));
    let semaphore = Arc::new(Semaphore::new(4));
    let (weight_tx, _weight_rx) = mpsc::channel(16);
    let dispatching: Arc<DashMap<String, String>> = Arc::new(DashMap::new());
    let transport = Arc::new(Transport::new());
    let capture = Arc::new(CaptureService::new(transport));

    let id = store
        .upsert_external(&UpsertExternal {
            repo: "owner/repo",
            ext_id: "42",
            title: "Waiting routed task",
            body: "",
            author: "user",
            url: "https://github.com/owner/repo/issues/42",
            labels: &[],
            origin: "github",
        })
        .await
        .unwrap();
    store
        .replace_dependencies(
            id,
            &[NewDependency {
                repo: "owner/repo".into(),
                number: 7,
                source: DepSource::Github,
            }],
        )
        .await
        .unwrap();
    store
        .store_route(&StoreRoute {
            id,
            agent: "claude",
            model: Some("haiku"),
            complexity: "simple",
            estimate: 0,
            reason: "test",
            profile: "{}",
        })
        .await
        .unwrap();
    store.update_status(id, DbStatus::Routed).await.unwrap();

    let dispatch_mode = DispatchMode {
        is_degraded: false,
        healthy_agents: 1,
        threshold: 1,
    };
    tick_dispatch_tasks(
        &backend,
        &tmux,
        "owner/repo",
        &runner,
        &capture,
        &semaphore,
        &task_manager,
        &weight_tx,
        dispatch_mode,
        &dispatching,
        &store,
        &HashMap::new(),
    )
    .await
    .unwrap();

    let task = store.get(id).await.unwrap();
    assert_eq!(task.status, DbStatus::Waiting);
    assert!(dispatching.is_empty());
}

/// A task of a repo with no project directory ends `blocked` with a reason that names
/// the cause, never `needs_review` (#4024)
#[tokio::test]
async fn block_task_without_project_blocks_with_the_cause() {
    let store = Arc::new(TaskStore::open_memory().await.unwrap());
    let backend: Arc<dyn ExternalBackend> = Arc::new(MockBackend::new());
    let task_manager = Arc::new(TaskManager::with_store(
        backend,
        Arc::clone(&store),
        "removed/repo".to_string(),
    ));
    let id = store
        .create_internal("removed/repo", "Orphan", "", "cron", "1", None)
        .await
        .unwrap();
    store.update_status(id, TaskStatus::Routed).await.unwrap();

    block_task_without_project(
        &task_manager,
        &store,
        "removed/repo",
        &format!("internal:{id}"),
    )
    .await;

    let task = store.get(id).await.unwrap();
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(
        task.block_reason.as_deref(),
        Some(NoProjectDir::BLOCK_REASON)
    );
}

/// Regression test for #3413: tasks routed for an inactive/removed repo were
/// stuck in `routed` indefinitely because `tick_dispatch_tasks` is repo-scoped.
///
/// `group_orphaned_routed_tasks` must select tasks whose repo != the active
/// repo, group them by repo, and leave active-repo tasks out entirely.
#[tokio::test]
async fn group_orphaned_routed_tasks_selects_inactive_repo_tasks() {
    async fn make_routed(store: &TaskStore, repo: &str, ext_id: &str) -> i64 {
        let id = store
            .upsert_external(&UpsertExternal {
                repo,
                ext_id,
                title: "Routed task",
                body: "",
                author: "user",
                url: &format!("https://github.com/{repo}/issues/{ext_id}"),
                labels: &[],
                origin: "github",
            })
            .await
            .unwrap();
        store
            .store_route(&StoreRoute {
                id,
                agent: "claude",
                model: Some("sonnet"),
                complexity: "medium",
                estimate: 0,
                reason: "test",
                profile: "{}",
            })
            .await
            .unwrap();
        store.update_status(id, TaskStatus::Routed).await.unwrap();
        id
    }

    let store = Arc::new(TaskStore::open_memory().await.unwrap());

    let active_id = make_routed(&store, "active/repo", "1").await;
    let inactive_id_a = make_routed(&store, "inactive/repo", "2").await;
    let other_inactive_id = make_routed(&store, "other-inactive/repo", "3").await;
    let inactive_id_b = make_routed(&store, "inactive/repo", "4").await;

    let all_routed = store
        .list_all_by_status_global(TaskStatus::Routed)
        .await
        .unwrap();
    let active_repos: HashSet<String> = ["active/repo".to_string()].into_iter().collect();
    let by_repo = group_orphaned_routed_tasks(all_routed, &active_repos);

    assert!(
        !by_repo.contains_key("active/repo"),
        "global sweep must not select tasks for the active repo"
    );
    let inactive_ids: HashSet<i64> = by_repo
        .get("inactive/repo")
        .expect("inactive/repo must be selected")
        .iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        inactive_ids,
        [inactive_id_a, inactive_id_b].into_iter().collect(),
        "global sweep must group all orphaned tasks for a repo together"
    );
    assert_eq!(
        by_repo
            .get("other-inactive/repo")
            .map(|tasks| tasks.iter().map(|t| t.id).collect::<Vec<_>>()),
        Some(vec![other_inactive_id])
    );

    // Sanity: the active-repo task really was created and routed, it's just
    // excluded from the selection above.
    assert_eq!(
        store.get(active_id).await.unwrap().status,
        TaskStatus::Routed
    );
}

/// Regression test for the PR #3413 review finding: a single `current_repo` string is
/// the wrong exclusion — repo B's routed tasks must not look "orphaned" during repo A's
/// dispatch just because A != B.
/// `group_orphaned_routed_tasks` must exclude every repo in the full active set.
#[tokio::test]
async fn group_orphaned_routed_tasks_excludes_all_active_repos_not_just_current() {
    async fn make_routed(store: &TaskStore, repo: &str, ext_id: &str) -> i64 {
        let id = store
            .upsert_external(&UpsertExternal {
                repo,
                ext_id,
                title: "Routed task",
                body: "",
                author: "user",
                url: &format!("https://github.com/{repo}/issues/{ext_id}"),
                labels: &[],
                origin: "github",
            })
            .await
            .unwrap();
        store
            .store_route(&StoreRoute {
                id,
                agent: "claude",
                model: Some("sonnet"),
                complexity: "medium",
                estimate: 0,
                reason: "test",
                profile: "{}",
            })
            .await
            .unwrap();
        store.update_status(id, TaskStatus::Routed).await.unwrap();
        id
    }

    let store = Arc::new(TaskStore::open_memory().await.unwrap());

    let repo_a_id = make_routed(&store, "active/repo-a", "1").await;
    let repo_b_id = make_routed(&store, "active/repo-b", "2").await;
    let orphaned_id = make_routed(&store, "inactive/repo", "3").await;

    let all_routed = store
        .list_all_by_status_global(TaskStatus::Routed)
        .await
        .unwrap();
    // Simulate repo A's tick: current repo is "active/repo-a", but the full
    // active project set also includes "active/repo-b".
    let active_repos: HashSet<String> = ["active/repo-a".to_string(), "active/repo-b".to_string()]
        .into_iter()
        .collect();
    let by_repo = group_orphaned_routed_tasks(all_routed, &active_repos);

    assert!(
        !by_repo.contains_key("active/repo-a"),
        "the current repo's own tasks must not be swept"
    );
    assert!(
        !by_repo.contains_key("active/repo-b"),
        "another active repo's tasks must not be swept during repo A's tick"
    );
    assert_eq!(
        by_repo
            .get("inactive/repo")
            .map(|tasks| tasks.iter().map(|t| t.id).collect::<Vec<_>>()),
        Some(vec![orphaned_id]),
        "a genuinely inactive repo's tasks must still be swept"
    );

    // Sanity: repo A and repo B tasks were really created and routed, just excluded.
    assert_eq!(
        store.get(repo_a_id).await.unwrap().status,
        TaskStatus::Routed
    );
    assert_eq!(
        store.get(repo_b_id).await.unwrap().status,
        TaskStatus::Routed
    );
}

/// Tasks with the `no-agent` label must be skipped by the global dispatch sweep.
#[tokio::test]
async fn global_dispatch_sweep_skips_no_agent_tasks() {
    let store = Arc::new(TaskStore::open_memory().await.unwrap());

    let id = store
        .upsert_external(&UpsertExternal {
            repo: "inactive/repo",
            ext_id: "99",
            title: "No-agent routed task",
            body: "",
            author: "user",
            url: "https://github.com/inactive/repo/issues/99",
            labels: &["no-agent".to_string()],
            origin: "github",
        })
        .await
        .unwrap();
    store
        .store_route(&StoreRoute {
            id,
            agent: "claude",
            model: Some("sonnet"),
            complexity: "medium",
            estimate: 0,
            reason: "test",
            profile: "{}",
        })
        .await
        .unwrap();
    store.update_status(id, TaskStatus::Routed).await.unwrap();

    // Safe to call the full sweep here: with the only orphaned task filtered
    // out by the no-agent label, `group_orphaned_routed_tasks` returns an
    // empty map and `dispatch_routed_tasks_global` returns before ever
    // constructing a backend or spawning a runner.
    let tmux = Arc::new(TmuxManager::new());
    let transport = Arc::new(Transport::new());
    let capture = Arc::new(CaptureService::new(transport));
    let semaphore = Arc::new(Semaphore::new(4));
    let (weight_tx, _weight_rx) = mpsc::channel(16);
    let dispatching = Arc::new(DashMap::new());
    let dispatch_mode = DispatchMode {
        is_degraded: false,
        healthy_agents: 1,
        threshold: 1,
    };

    let active_repos: HashSet<String> = ["active/repo".to_string()].into_iter().collect();
    dispatch_routed_tasks_global(
        &tmux,
        &capture,
        &semaphore,
        &weight_tx,
        dispatch_mode,
        &dispatching,
        &store,
        &HashMap::new(),
        &active_repos,
    )
    .await
    .unwrap();

    assert_eq!(
        store.get(id).await.unwrap().status,
        TaskStatus::Routed,
        "no-agent tasks must not be dispatched"
    );
}

struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CaptureWriter(Arc::clone(&self.0))
    }
}

#[tokio::test]
async fn preparation_that_never_finishes_returns_the_task_to_routed() {
    cooldown::reset_global_state().await;
    let mut harness = DispatchHarness::new().await;
    harness.hold_preparation(Duration::from_millis(200), "guards");
    let (id, task_id) = harness.internal_routed("Hung preparation").await;

    harness.dispatch().await;

    let task = harness.wait_for_prep_timeout(id, &task_id).await;
    assert_eq!(task.attempts, 0);
    assert!(!cooldown::is_agent_in_cooldown("claude"));
    assert!(!cooldown::is_model_in_cooldown("claude", "sonnet"));
}

#[tokio::test(flavor = "current_thread")]
async fn stale_dispatch_claim_is_freed_and_the_task_runs() {
    cooldown::reset_global_state().await;
    let mut harness = DispatchHarness::new().await;
    harness.hold_preparation(Duration::from_millis(200), "guards");
    let (id, task_id) = harness.internal_routed("Stale claim").await;
    let key = format!("owner/repo/{task_id}");
    // Generation 0 at the epoch, older than any grace period
    let stale = format!("{task_id}\u{1f}0\u{1f}0");
    harness.dispatching.insert(key.clone(), stale.clone());

    let output = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new("warn"))
        .with_writer(CaptureWriter(Arc::clone(&output)))
        .with_ansi(false)
        .finish();
    let log_guard = subscriber::set_default(subscriber);
    harness.dispatch().await;
    drop(log_guard);
    let logs = String::from_utf8_lossy(&output.lock().unwrap()).to_string();
    assert!(
        logs.contains("stale dispatch claim"),
        "missing warn in {logs}"
    );

    let task = harness.wait_for_prep_timeout(id, &task_id).await;
    assert_eq!(task.attempts, 0);
    assert_ne!(
        harness
            .dispatching
            .get(&key)
            .map(|value| value.clone())
            .as_deref(),
        Some(stale.as_str())
    );
    assert!(!cooldown::is_agent_in_cooldown("claude"));
    assert!(!cooldown::is_model_in_cooldown("claude", "sonnet"));
}

#[tokio::test]
async fn a_young_claim_is_not_taken_as_stale() {
    cooldown::reset_global_state().await;
    let harness = DispatchHarness::new().await;
    let (id, task_id) = harness.internal_routed("Young claim").await;
    let key = format!("owner/repo/{task_id}");
    let claim = DispatchGuard::claim_for(&task_id);
    harness.dispatching.insert(key.clone(), claim.clone());

    harness.dispatch().await;

    assert_eq!(
        harness
            .dispatching
            .get(&key)
            .map(|value| value.clone())
            .as_deref(),
        Some(claim.as_str()),
        "a claim the dispatch loop may still hold must stay"
    );
    assert_eq!(
        harness.store.get(id).await.unwrap().status,
        DbStatus::Routed
    );
}

#[tokio::test]
async fn after_recovery_ends_the_run_the_next_dispatch_claims_the_task() {
    cooldown::reset_global_state().await;
    let mut harness = DispatchHarness::new().await;
    harness.hold_preparation(Duration::from_millis(200), "guards");
    let (id, task_id) = harness.internal_routed("Recovered").await;
    let key = format!("owner/repo/{task_id}");
    let claim = DispatchGuard::claim_for(&task_id);
    harness.dispatching.insert(key.clone(), claim.clone());

    // What recovery does when it resets the task
    DispatchGuard::end_task_run(&harness.dispatching, "owner/repo", &task_id);
    harness.dispatch().await;

    let task = harness.wait_for_prep_timeout(id, &task_id).await;
    assert_eq!(task.attempts, 0);
}
