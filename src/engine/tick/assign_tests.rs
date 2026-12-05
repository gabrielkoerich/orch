//! Assignment across in-process cluster nodes. No agent binary runs: every task here is either
//! assigned to another node, left waiting, or rejected before a run starts

use super::assign::{self, Placement, WAITING_PREFIX};
use super::tests::MockBackend;
use super::worker::{self, Worker};
use super::*;
use crate::channels::transport::Transport;
use crate::engine::router::{Router, RouterConfig};
use crate::engine::runner::TaskRunner;
use crate::engine::service::registry as node_registry;
use crate::engine::service::shutdown;
use crate::store::cluster::lease::{self, Lease};
use crate::store::cluster::registry::{self, Entry};
use crate::store::cluster::version::Version;
use crate::store::cluster::{Node, NodeConfig, NodeId, start_node_on};
use crate::store::{Command, Reply, StoreRoute};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{Notify, RwLock};
use tokio::time;

pub(super) struct Member {
    pub(super) store: Arc<TaskStore>,
    pub(super) node: Node,
}

/// Three voters `node1`..`node3`, and the id of the one that leads
pub(super) async fn three_nodes(dirs: &[tempfile::TempDir]) -> (BTreeMap<NodeId, Member>, NodeId) {
    let mut addrs = BTreeMap::new();
    let mut listeners = BTreeMap::new();
    for id in 1..=3 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.insert(id, listener.local_addr().unwrap().to_string());
        listeners.insert(id, listener);
    }

    let mut members = BTreeMap::new();
    for (id, dir) in (1..=3).zip(dirs) {
        let store = TaskStore::open_single(&dir.path().join("orch.db"))
            .await
            .unwrap();
        let cfg = NodeConfig {
            name: format!("node{id}"),
            id,
            addr: addrs[&id].clone(),
            secret: "s3cret".into(),
            voters: addrs.clone(),
            elect: true,
            version: Version::current(),
            auto_upgrade: false,
        };
        let node = start_node_on(
            &store,
            &dir.path().join("raft.db"),
            cfg,
            listeners.remove(&id).unwrap(),
        )
        .await
        .unwrap();
        members.insert(
            id,
            Member {
                store: Arc::new(store),
                node,
            },
        );
    }

    for _ in 0..200 {
        if let Some((id, _)) = members.iter().find(|(_, m)| m.node.is_leader()) {
            let id = *id;
            return (members, id);
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    panic!("no leader elected");
}

pub(super) async fn stop(members: BTreeMap<NodeId, Member>) {
    for m in members.into_values() {
        m.node.stop().await;
    }
}

pub(super) fn other(leader: NodeId) -> NodeId {
    if leader == 1 { 2 } else { 1 }
}

pub(super) fn name(id: NodeId) -> String {
    format!("node{id}")
}

pub(super) async fn register(
    store: &TaskStore,
    node: &str,
    projects: &[&str],
    agents: &[&str],
    max: usize,
) {
    register_entry(
        store,
        Entry {
            node: node.into(),
            projects: projects.iter().map(ToString::to_string).collect(),
            agents: agents.iter().map(ToString::to_string).collect(),
            max_parallel: max,
            version: None,
            witness: false,
            seen: chrono::Utc::now().to_rfc3339(),
        },
    )
    .await;
}

pub(super) async fn register_entry(store: &TaskStore, entry: Entry) {
    registry::write(store, &entry).await.unwrap();
}

pub(super) async fn routed(store: &TaskStore, repo: &str, ext_id: &str, agent: &str) -> i64 {
    let id = store
        .upsert_external(&UpsertExternal {
            repo,
            ext_id,
            title: "Routed task",
            body: "",
            author: "user",
            url: "",
            labels: &[],
            origin: "github",
        })
        .await
        .unwrap();
    store
        .store_route(&StoreRoute {
            id,
            agent,
            model: Some("m"),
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

/// Run the leader's dispatch for `repo`, and return its dispatch keys still held afterwards
pub(super) async fn dispatch(store: &Arc<TaskStore>, repo: &str) -> usize {
    let backend: Arc<dyn ExternalBackend> = Arc::new(MockBackend::new());
    let task_manager = Arc::new(TaskManager::with_store(
        Arc::clone(&backend),
        Arc::clone(store),
        repo.to_string(),
    ));
    let (weight_tx, _weight_rx) = mpsc::channel(16);
    let dispatching: Arc<DashMap<String, String>> = Arc::new(DashMap::new());
    tick_dispatch_tasks(
        &backend,
        &Arc::new(TmuxManager::new()),
        repo,
        &Arc::new(TaskRunner::new(repo.to_string())),
        &Arc::new(CaptureService::new(Arc::new(Transport::new()))),
        &Arc::new(Semaphore::new(4)),
        &task_manager,
        &weight_tx,
        DispatchMode {
            is_degraded: false,
            healthy_agents: 1,
            threshold: 1,
        },
        &dispatching,
        store,
        &HashMap::new(),
    )
    .await
    .unwrap();
    dispatching.len()
}

/// Wait until `store` holds the task with `owner_node` set as expected
pub(super) async fn wait_for_owner(store: &TaskStore, id: i64, owner: Option<&str>) -> Task {
    for _ in 0..200 {
        if let Ok(t) = store.get(id).await
            && t.owner_node.as_deref() == owner
        {
            return t;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    panic!("task {id} never got owner {owner:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_for_a_repo_only_b_hosts_goes_to_b() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    register(&a.store, &name(leader), &["o/a"], &["claude"], 4).await;
    register(&a.store, &name(b_id), &["o/a", "o/b"], &["claude"], 4).await;
    let id = routed(&a.store, "o/b", "1", "claude").await;

    assert_eq!(
        dispatch(&a.store, "o/b").await,
        0,
        "the leader starts nothing"
    );
    let task = a.store.get(id).await.unwrap();
    assert_eq!(task.status, TaskStatus::InProgress);
    assert_eq!(task.owner_node.as_deref(), Some(name(b_id).as_str()));
    assert_eq!(task.owner_term, Some(i64::try_from(a.node.term()).unwrap()));
    assert!(
        a.store.runs_elsewhere(&task),
        "the leader's recovery leaves it alone"
    );

    let on_b = wait_for_owner(&members[&b_id].store, id, Some(&name(b_id))).await;
    assert!(!members[&b_id].store.runs_elsewhere(&on_b), "b runs it");
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_whose_agent_only_one_node_has_goes_to_that_node() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    register(&a.store, &name(leader), &["o/r"], &["claude"], 4).await;
    register(&a.store, &name(b_id), &["o/r"], &["claude", "codex"], 4).await;
    let id = routed(&a.store, "o/r", "1", "codex").await;

    assert_eq!(dispatch(&a.store, "o/r").await, 0);
    let task = a.store.get(id).await.unwrap();
    assert_eq!(task.owner_node.as_deref(), Some(name(b_id).as_str()));
    // The router offers only agents an online host has
    assert_eq!(
        assign::host_agents(&a.store, "o/r").await,
        Some(["claude".to_string(), "codex".to_string()].into())
    );
    assert_eq!(assign::host_agents(&a.store, "o/none").await, None);
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_at_max_parallel_receives_no_new_task() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    let c_id = (1..=3).find(|i| *i != leader && *i != b_id).unwrap();
    // b is full with one run, c has a free slot
    register(&a.store, &name(b_id), &["o/r"], &["claude"], 1).await;
    register(&a.store, &name(c_id), &["o/r"], &["claude"], 1).await;
    let busy = routed(&a.store, "o/r", "1", "claude").await;
    a.store
        .update_status_and_fields(
            busy,
            TaskStatus::InProgress,
            &[
                ("owner_node", serde_json::json!(name(b_id))),
                ("owner_term", serde_json::json!(a.node.term())),
            ],
        )
        .await
        .unwrap();
    let id = routed(&a.store, "o/r", "2", "claude").await;

    dispatch(&a.store, "o/r").await;
    let task = a.store.get(id).await.unwrap();
    assert_eq!(task.owner_node.as_deref(), Some(name(c_id).as_str()));

    // Now both are full, so the next one waits
    let third = routed(&a.store, "o/r", "3", "claude").await;
    dispatch(&a.store, "o/r").await;
    let task = a.store.get(third).await.unwrap();
    assert_eq!(task.status, TaskStatus::Routed);
    assert_eq!(task.owner_node, None);
    let slot = [name(b_id), name(c_id)].into_iter().min().unwrap();
    assert_eq!(
        task.last_error,
        format!("{}{slot}", assign::WAITING_SLOT_PREFIX)
    );
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_with_a_stale_own_entry_still_assigns_to_itself() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    register_entry(
        &a.store,
        Entry {
            node: name(leader),
            projects: vec!["o/r".into()],
            agents: vec!["claude".into()],
            max_parallel: 4,
            version: None,
            witness: false,
            seen: (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339(),
        },
    )
    .await;
    let id = routed(&a.store, "o/r", "1", "claude").await;

    dispatch(&a.store, "o/r").await;
    let task = a.store.get(id).await.unwrap();
    assert_eq!(task.status, TaskStatus::InProgress);
    assert_eq!(task.owner_node.as_deref(), Some(name(leader).as_str()));
    assert_eq!(
        assign::host_agents(&a.store, "o/r").await,
        Some(["claude".to_string()].into())
    );
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_tick_does_not_age_the_entry_past_the_limit() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let me = name(leader);
    register_entry(
        &a.store,
        Entry {
            node: me.clone(),
            projects: vec!["o/r".into()],
            agents: vec!["claude".into()],
            max_parallel: 4,
            version: None,
            witness: false,
            seen: (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339(),
        },
    )
    .await;
    let before = registry::read(&a.store)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.node == me)
        .unwrap();
    assert!(
        !before.online_at(chrono::Utc::now()),
        "the planted entry is older than OFFLINE_AFTER"
    );

    let heartbeat = node_registry::spawn(
        Arc::clone(&a.store),
        Arc::new(RwLock::new(HashSet::from(["o/r".to_string()]))),
        Arc::new(RwLock::new(Router::new_for_test(
            RouterConfig::default(),
            vec!["claude".into()],
        ))),
        Arc::new(AtomicUsize::new(4)),
        Arc::new(Notify::new()),
        Duration::from_millis(20),
    );

    let start = Instant::now();
    loop {
        let fresh = registry::read(&a.store)
            .await
            .unwrap()
            .into_iter()
            .find(|e| e.node == me)
            .is_some_and(|e| e.online_at(chrono::Utc::now()));
        if fresh {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the heartbeat never refreshed the entry"
        );
        time::sleep(Duration::from_millis(20)).await;
    }
    heartbeat.abort();
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_eligible_node_online_the_task_waits_and_burns_no_attempt() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    register_entry(
        &a.store,
        Entry {
            node: name(b_id),
            projects: vec!["o/r".into()],
            agents: vec!["claude".into()],
            max_parallel: 4,
            version: None,
            witness: false,
            seen: (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339(),
        },
    )
    .await;
    let id = routed(&a.store, "o/r", "1", "claude").await;
    let before = a.store.get(id).await.unwrap();

    for _ in 0..2 {
        assert_eq!(dispatch(&a.store, "o/r").await, 0);
    }
    let task = a.store.get(id).await.unwrap();
    assert_eq!(task.status, TaskStatus::Routed);
    assert_eq!(task.last_error, format!("{WAITING_PREFIX}o/r"));
    assert_eq!(task.attempts, before.attempts);
    assert_eq!(task.owner_node, None);
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_witness_receives_nothing() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    register_entry(
        &a.store,
        Entry {
            node: name(other(leader)),
            projects: vec!["o/r".into()],
            agents: vec!["claude".into()],
            max_parallel: 4,
            version: None,
            witness: true,
            seen: chrono::Utc::now().to_rfc3339(),
        },
    )
    .await;
    let id = routed(&a.store, "o/r", "1", "claude").await;

    dispatch(&a.store, "o/r").await;
    let task = a.store.get(id).await.unwrap();
    assert_eq!(task.status, TaskStatus::Routed);
    assert_eq!(task.owner_node, None);
    assert_eq!(
        assign::place(&a.store, "o/r", None, TaskStatus::InReview, None).await,
        Placement::Waiting(format!("{WAITING_PREFIX}o/r"))
    );
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_rejects_an_assignment_from_an_older_term() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    let b = &members[&b_id];
    let id = routed(&a.store, "o/r", "1", "claude").await;

    // b already started a run from a newer term than this assignment
    let term = a.node.term();
    assert!(b.node.accept_assignment(term + 1));
    a.store
        .update_status_and_fields(
            id,
            TaskStatus::InProgress,
            &[
                ("owner_node", serde_json::json!(name(b_id))),
                ("owner_term", serde_json::json!(term)),
            ],
        )
        .await
        .unwrap();
    wait_for_owner(&b.store, id, Some(&name(b_id))).await;

    let backend: Arc<dyn ExternalBackend> = Arc::new(MockBackend::new());
    let engine = ProjectEngine {
        repo: "o/r".into(),
        project_dir: PathBuf::from("/nonexistent"),
        hosted: true,
        backend: Arc::clone(&backend),
        task_manager: Arc::new(TaskManager::with_store(
            backend,
            Arc::clone(&b.store),
            "o/r".into(),
        )),
        runner: Arc::new(TaskRunner::new("o/r".into())),
        store: Arc::clone(&b.store),
    };
    let (weight_tx, _weight_rx) = mpsc::channel(16);
    let dispatching: Arc<DashMap<String, String>> = Arc::new(DashMap::new());
    worker::run_assigned(
        slice::from_ref(&engine),
        Worker {
            tmux: &Arc::new(TmuxManager::new()),
            capture: &Arc::new(CaptureService::new(Arc::new(Transport::new()))),
            semaphore: &Arc::new(Semaphore::new(4)),
            review_semaphore: &Arc::new(Semaphore::new(4)),
            router: &Arc::new(RwLock::new(Router::new(RouterConfig::default()))),
            weight_tx: &weight_tx,
            dispatching: &dispatching,
        },
    )
    .await;

    assert!(dispatching.is_empty(), "no run started");
    let task = wait_for_owner(&a.store, id, None).await;
    assert_eq!(task.status, TaskStatus::Routed);
    assert_eq!(task.owner_term, None);
    stop(members).await;
}

#[tokio::test]
async fn one_machine_assigns_nothing() {
    let store = Arc::new(TaskStore::open_memory().await.unwrap());
    assert_eq!(
        assign::place(&store, "o/r", Some("claude"), TaskStatus::InProgress, None).await,
        Placement::Single
    );
    assert_eq!(assign::host_agents(&store, "o/r").await, None);
    let id = routed(&store, "o/r", "1", "claude").await;
    store
        .update_status(id, TaskStatus::InProgress)
        .await
        .unwrap();
    let task = store.get(id).await.unwrap();
    assert_eq!(task.owner_node, None);
    assert!(!store.runs_elsewhere(&task));
}

#[tokio::test]
async fn a_status_change_ends_the_assignment() {
    let store = TaskStore::open_memory().await.unwrap();
    let id = routed(&store, "o/r", "1", "claude").await;
    store
        .update_status_and_fields(
            id,
            TaskStatus::InProgress,
            &[
                ("owner_node", serde_json::json!("b")),
                ("owner_term", serde_json::json!(3)),
            ],
        )
        .await
        .unwrap();
    assert!(
        !store
            .release_assignment(id, "b", 2, TaskStatus::Routed)
            .await
            .unwrap()
    );
    store
        .update_status(id, TaskStatus::NeedsReview)
        .await
        .unwrap();
    let task = store.get(id).await.unwrap();
    assert_eq!((task.owner_node, task.owner_term), (None, None));
}

/// Move a routed task to `status` on `owner` with `lease_until`, as the leader's assignment does
async fn held(
    store: &TaskStore,
    id: i64,
    owner: &str,
    status: TaskStatus,
    lease_until: &str,
) -> Task {
    store
        .update_status_and_fields(
            id,
            status,
            &[
                ("owner_node", serde_json::json!(owner)),
                ("owner_term", serde_json::json!(1)),
                ("lease_until", serde_json::json!(lease_until)),
            ],
        )
        .await
        .unwrap();
    store.get(id).await.unwrap()
}

/// Age a task past every stuck limit on this node only: its status entry and `updated_at`
async fn age(store: &TaskStore, id: i64) {
    sqlx::query("UPDATE tasks SET updated_at = '2020-01-01T00:00:00Z' WHERE id = ?")
        .bind(id)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE task_activity SET timestamp = '2020-01-01T00:00:00Z' WHERE task_id = ?")
        .bind(id)
        .execute(store.pool())
        .await
        .unwrap();
}

async fn recover(store: &Arc<TaskStore>, repo: &str) {
    let backend: Arc<dyn ExternalBackend> = Arc::new(MockBackend::new());
    let task_manager = Arc::new(TaskManager::with_store(
        Arc::clone(&backend),
        Arc::clone(store),
        repo.to_string(),
    ));
    tick_recover_stuck_tasks(
        &backend,
        &Arc::new(TmuxManager::new()),
        repo,
        &task_manager,
        &EngineConfig::default(),
        store,
        &HashMap::new(),
        &Arc::new(DashMap::new()),
    )
    .await
    .unwrap();
}

fn engine_on(store: &Arc<TaskStore>, backend: Arc<dyn ExternalBackend>) -> ProjectEngine {
    ProjectEngine {
        repo: "o/r".into(),
        project_dir: PathBuf::from("/nonexistent"),
        hosted: true,
        backend: Arc::clone(&backend),
        task_manager: Arc::new(TaskManager::with_store(
            backend,
            Arc::clone(store),
            "o/r".into(),
        )),
        runner: Arc::new(TaskRunner::new("o/r".into())),
        store: Arc::clone(store),
    }
}

fn lease_from(now: chrono::DateTime<chrono::Utc>) -> String {
    Lease::default().until(now)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_lease_keeps_the_leader_from_resetting_a_run_on_another_node() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b = name(other(leader));
    let lease = lease_from(chrono::Utc::now());
    let task = routed(&a.store, "o/r", "1", "claude").await;
    let review = routed(&a.store, "o/r", "2", "claude").await;
    held(&a.store, task, &b, TaskStatus::InProgress, &lease).await;
    held(&a.store, review, &b, TaskStatus::InReview, &lease).await;
    age(&a.store, task).await;
    age(&a.store, review).await;

    recover(&a.store, "o/r").await;

    for (id, status) in [
        (task, TaskStatus::InProgress),
        (review, TaskStatus::InReview),
    ] {
        let t = a.store.get(id).await.unwrap();
        assert_eq!(t.status, status, "a run with a valid lease is alive");
        assert_eq!(t.owner_node.as_deref(), Some(b.as_str()));
        assert_eq!(t.last_error, "");
    }
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_lease_shows_the_task_waiting_for_its_node() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b = name(other(leader));
    let expired = lease_from(chrono::Utc::now() - chrono::Duration::hours(1));
    let id = routed(&a.store, "o/r", "1", "claude").await;
    a.store
        .set_fields(id, &[("attempts", serde_json::json!(2))])
        .await
        .unwrap();
    held(&a.store, id, &b, TaskStatus::InProgress, &expired).await;
    age(&a.store, id).await;

    recover(&a.store, "o/r").await;

    let t = a.store.get(id).await.unwrap();
    assert_eq!(
        t.status,
        TaskStatus::InProgress,
        "an expired lease never reassigns"
    );
    assert_eq!(t.owner_node.as_deref(), Some(b.as_str()));
    assert_eq!(t.attempts, 2, "waiting for a node burns no attempt");
    assert_eq!(t.last_error, assign::owner_waiting(&b));
    assert_eq!(
        t.updated_at, "2020-01-01T00:00:00Z",
        "the note does not make the task look fresh"
    );
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_stops_keeps_its_runs_and_resumes_them_when_it_is_back() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    let b = &members[&b_id];
    let lease = lease_from(chrono::Utc::now());
    let id = routed(&a.store, "o/r", "1", "claude").await;
    held(&a.store, id, &name(b_id), TaskStatus::InProgress, &lease).await;
    wait_for_owner(&b.store, id, Some(&name(b_id))).await;

    let resets =
        shutdown::reset_own_runs(&[engine_on(&b.store, Arc::new(MockBackend::new()))]).await;
    assert_eq!(resets.leases, 1);
    recover(&a.store, "o/r").await;
    let t = a.store.get(id).await.unwrap();
    assert_eq!(t.last_error, assign::owner_waiting(&name(b_id)));

    // Back from the restart, b renews its lease and finds the run it holds
    assert_eq!(
        b.store
            .renew_leases(Lease::default().ttl_secs())
            .await
            .unwrap(),
        1
    );
    recover(&a.store, "o/r").await;
    let t = a.store.get(id).await.unwrap();
    assert_eq!(t.status, TaskStatus::InProgress);
    assert_eq!(t.last_error, "", "a renewed lease clears the wait");
    let owned = b
        .store
        .list_owned(&name(b_id), TaskStatus::InProgress)
        .await
        .unwrap();
    assert_eq!(owned.iter().map(|t| t.id).collect::<Vec<_>>(), [id]);
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_shutdown_touches_only_its_own_runs_and_writes_nothing_to_github() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    let b = &members[&b_id];
    let lease = lease_from(chrono::Utc::now());
    let mine = routed(&a.store, "o/r", "1", "claude").await;
    let leaders = routed(&a.store, "o/r", "2", "claude").await;
    let leaders_review = routed(&a.store, "o/r", "3", "claude").await;
    held(&a.store, mine, &name(b_id), TaskStatus::InProgress, &lease).await;
    let before = held(
        &a.store,
        leaders,
        &name(leader),
        TaskStatus::InProgress,
        &lease,
    )
    .await;
    held(
        &a.store,
        leaders_review,
        &name(leader),
        TaskStatus::InReview,
        &lease,
    )
    .await;
    wait_for_owner(&b.store, leaders_review, Some(&name(leader))).await;

    let mock = MockBackend::new();
    let updates = Arc::clone(&mock.status_updates);
    let resets = shutdown::reset_own_runs(&[engine_on(&b.store, Arc::new(mock))]).await;

    assert_eq!(
        resets,
        shutdown::Resets {
            tasks: 0,
            reviews: 0,
            leases: 1
        }
    );
    assert!(
        updates.lock().unwrap().is_empty(),
        "a worker moves no label"
    );
    assert!(
        a.store.kv_list_prefix("outbox:").await.unwrap().is_empty(),
        "and leaves no label for the leader to send"
    );
    let t = a.store.get(mine).await.unwrap();
    assert_eq!(t.status, TaskStatus::InProgress);
    assert_eq!(t.owner_node.as_deref(), Some(name(b_id).as_str()));
    assert!(!lease::valid(t.lease_until.as_deref(), chrono::Utc::now()));
    let t = a.store.get(leaders).await.unwrap();
    assert_eq!(
        (t.status, t.owner_node, t.lease_until),
        (
            TaskStatus::InProgress,
            before.owner_node,
            before.lease_until
        )
    );
    assert_eq!(
        a.store.get(leaders_review).await.unwrap().status,
        TaskStatus::InReview
    );
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_shutdown_resets_only_the_runs_it_holds() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b = name(other(leader));
    let lease = lease_from(chrono::Utc::now());
    let theirs = routed(&a.store, "o/r", "1", "claude").await;
    let theirs_review = routed(&a.store, "o/r", "2", "claude").await;
    let mine = routed(&a.store, "o/r", "3", "claude").await;
    held(&a.store, theirs, &b, TaskStatus::InProgress, &lease).await;
    held(&a.store, theirs_review, &b, TaskStatus::InReview, &lease).await;
    held(
        &a.store,
        mine,
        &name(leader),
        TaskStatus::InProgress,
        &lease,
    )
    .await;

    let mock = MockBackend::new();
    let updates = Arc::clone(&mock.status_updates);
    let resets = shutdown::reset_own_runs(&[engine_on(&a.store, Arc::new(mock))]).await;

    assert_eq!((resets.tasks, resets.reviews), (1, 0));
    assert_eq!(a.store.get(mine).await.unwrap().status, TaskStatus::Routed);
    assert_eq!(
        a.store.get(theirs).await.unwrap().status,
        TaskStatus::InProgress
    );
    assert_eq!(
        a.store.get(theirs_review).await.unwrap().status,
        TaskStatus::InReview
    );
    let labels: Vec<String> = updates
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(labels, ["3"], "only the leader's own run moves its label");
    stop(members).await;
}

#[tokio::test]
async fn a_status_change_ends_the_lease() {
    let store = TaskStore::open_memory().await.unwrap();
    let id = routed(&store, "o/r", "1", "claude").await;
    held(
        &store,
        id,
        "b",
        TaskStatus::InProgress,
        &lease_from(chrono::Utc::now()),
    )
    .await;
    store.update_status(id, TaskStatus::Routed).await.unwrap();
    assert_eq!(store.get(id).await.unwrap().lease_until, None);
}

#[tokio::test]
async fn a_renewal_moves_only_the_lease_of_the_runs_the_node_holds() {
    let store = TaskStore::open_memory().await.unwrap();
    let id = routed(&store, "o/r", "1", "claude").await;
    let other = routed(&store, "o/r", "2", "claude").await;
    let expired = lease_from(chrono::Utc::now() - chrono::Duration::hours(1));
    held(&store, id, "b", TaskStatus::InProgress, &expired).await;
    held(&store, other, "c", TaskStatus::InProgress, &expired).await;
    age(&store, id).await;

    let reply = store
        .apply_direct(Command::TaskRenewLeases {
            node: "b".into(),
            secs: 90,
        })
        .await
        .unwrap();

    assert_eq!(reply, Reply::Count(1));
    let t = store.get(id).await.unwrap();
    assert!(lease::valid(t.lease_until.as_deref(), chrono::Utc::now()));
    assert_eq!(
        t.updated_at, "2020-01-01T00:00:00Z",
        "a renewal leaves updated_at alone"
    );
    let o = store.get(other).await.unwrap();
    assert!(!lease::valid(o.lease_until.as_deref(), chrono::Utc::now()));
}

#[tokio::test]
async fn one_machine_renews_no_lease() {
    let store = TaskStore::open_memory().await.unwrap();
    assert_eq!(store.renew_leases(90).await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_reconciliation_on_a_worker_covers_only_its_own_tasks() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b_id = other(leader);
    let b = &members[&b_id];
    let lease = lease_from(chrono::Utc::now());
    let mine = routed(&a.store, "o/r", "1", "claude").await;
    let leaders = routed(&a.store, "o/r", "2", "claude").await;
    let unowned = routed(&a.store, "o/r", "3", "claude").await;
    let done = routed(&a.store, "o/r", "4", "claude").await;
    held(&a.store, mine, &name(b_id), TaskStatus::InProgress, &lease).await;
    held(
        &a.store,
        leaders,
        &name(leader),
        TaskStatus::InProgress,
        &lease,
    )
    .await;
    a.store.update_status(done, TaskStatus::Done).await.unwrap();
    wait_for_owner(&b.store, leaders, Some(&name(leader))).await;
    for _ in 0..200 {
        if b.store.get(done).await.unwrap().status == TaskStatus::Done {
            break;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    let here = |id| {
        let store = Arc::clone(&b.store);
        async move { store.reconciles_here(&store.get(id).await.unwrap()) }
    };
    assert!(here(mine).await, "its own run");
    assert!(!here(leaders).await, "a run the leader holds");
    assert!(
        !here(unowned).await,
        "the leader decides a task with no owner"
    );
    assert!(here(done).await, "a done worktree only waits for removal");
    assert!(
        a.store
            .reconciles_here(&a.store.get(unowned).await.unwrap())
    );
    stop(members).await;
}

/**
 * Give `store` a task `ext_id` in repo `o/x` whose row fails to load, on this node only. An engine
 * for `o/x` whose task manager lists `o/r` then lists a healthy task and fails to look it up
 **/
async fn unreadable(store: &TaskStore, ext_id: &str) -> i64 {
    let id = routed(store, "o/x", ext_id, "claude").await;
    sqlx::query("UPDATE tasks SET status = 'bogus' WHERE id = ?")
        .bind(id)
        .execute(store.pool())
        .await
        .unwrap();
    id
}

fn split_engine(store: &Arc<TaskStore>, backend: Arc<dyn ExternalBackend>) -> ProjectEngine {
    ProjectEngine {
        repo: "o/x".into(),
        ..engine_on(store, backend)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_shutdown_leaves_a_run_it_cannot_look_up() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b = name(other(leader));
    let lease = lease_from(chrono::Utc::now());
    let task = routed(&a.store, "o/r", "1", "claude").await;
    let review = routed(&a.store, "o/r", "2", "claude").await;
    held(&a.store, task, &b, TaskStatus::InProgress, &lease).await;
    held(&a.store, review, &b, TaskStatus::InReview, &lease).await;
    unreadable(&a.store, "1").await;
    unreadable(&a.store, "2").await;
    assert!(a.store.runs_elsewhere_by_ref("o/x", "1").await.is_err());

    let mock = MockBackend::new();
    let updates = Arc::clone(&mock.status_updates);
    let resets = shutdown::reset_own_runs(&[split_engine(&a.store, Arc::new(mock))]).await;

    assert_eq!((resets.tasks, resets.reviews), (0, 0));
    assert_eq!(
        a.store.get(task).await.unwrap().status,
        TaskStatus::InProgress
    );
    assert_eq!(
        a.store.get(review).await.unwrap().status,
        TaskStatus::InReview
    );
    assert!(updates.lock().unwrap().is_empty());
    stop(members).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_skips_a_run_whose_holder_it_cannot_look_up() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (members, leader) = three_nodes(&dirs).await;
    let a = &members[&leader];
    let b = name(other(leader));
    let id = routed(&a.store, "o/r", "1", "claude").await;
    held(
        &a.store,
        id,
        &b,
        TaskStatus::InProgress,
        &lease_from(chrono::Utc::now()),
    )
    .await;
    age(&a.store, id).await;
    let broken = unreadable(&a.store, "1").await;
    assert!(
        assign::held_elsewhere_by_ref(&a.store, "o/x", "1")
            .await
            .is_err()
    );

    let backend: Arc<dyn ExternalBackend> = Arc::new(MockBackend::new());
    let engine = split_engine(&a.store, Arc::clone(&backend));
    tick_recover_stuck_tasks(
        &backend,
        &Arc::new(TmuxManager::new()),
        &engine.repo,
        &engine.task_manager,
        &EngineConfig::default(),
        &a.store,
        &HashMap::new(),
        &Arc::new(DashMap::new()),
    )
    .await
    .unwrap();

    let t = a.store.get(id).await.unwrap();
    assert_eq!(t.status, TaskStatus::InProgress);
    assert_eq!(t.owner_node.as_deref(), Some(b.as_str()));
    let (status,): (String,) = sqlx::query_as("SELECT status FROM tasks WHERE id = ?")
        .bind(broken)
        .fetch_one(a.store.pool())
        .await
        .unwrap();
    assert_eq!(status, "bogus");
    stop(members).await;
}
