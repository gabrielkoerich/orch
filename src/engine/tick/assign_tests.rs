//! Assignment across in-process cluster nodes. No agent binary runs: every task here is either
//! assigned to another node, left waiting, or rejected before a run starts

use super::assign::{self, Placement, WAITING_PREFIX};
use super::tests::MockBackend;
use super::worker::{self, Worker};
use super::*;
use crate::channels::transport::Transport;
use crate::engine::router::{Router, RouterConfig};
use crate::engine::runner::TaskRunner;
use crate::store::StoreRoute;
use crate::store::cluster::registry::{self, Entry};
use crate::store::cluster::version::Version;
use crate::store::cluster::{Node, NodeConfig, NodeId, start_node_on};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::slice;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time;

struct Member {
    store: Arc<TaskStore>,
    node: Node,
}

/// Three voters `node1`..`node3`, and the id of the one that leads
async fn three_nodes(dirs: &[tempfile::TempDir]) -> (BTreeMap<NodeId, Member>, NodeId) {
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

async fn stop(members: BTreeMap<NodeId, Member>) {
    for m in members.into_values() {
        m.node.stop().await;
    }
}

fn other(leader: NodeId) -> NodeId {
    if leader == 1 { 2 } else { 1 }
}

fn name(id: NodeId) -> String {
    format!("node{id}")
}

async fn register(store: &TaskStore, node: &str, projects: &[&str], agents: &[&str], max: usize) {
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

async fn register_entry(store: &TaskStore, entry: Entry) {
    registry::write(store, &entry).await.unwrap();
}

async fn routed(store: &TaskStore, repo: &str, ext_id: &str, agent: &str) -> i64 {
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
async fn dispatch(store: &Arc<TaskStore>, repo: &str) -> usize {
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
async fn wait_for_owner(store: &TaskStore, id: i64, owner: Option<&str>) -> Task {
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
        assign::place(&a.store, "o/r", None, TaskStatus::InReview).await,
        Placement::Waiting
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
        assign::place(&store, "o/r", Some("claude"), TaskStatus::InProgress).await,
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
