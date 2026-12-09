use super::apply;
use crate::engine::git::progress as engine_progress;
use crate::engine::service::upgrade;
use std::env;
use std::fs;
use std::net;
use std::os::unix::fs::PermissionsExt;
use std::process;
use std::slice;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use super::*;
use crate::backends::test_helpers::NoopBackend;
use crate::engine::tasks::dependencies::reconcile_dependencies;
use crate::store::BlockerSnapshot;
use crate::store::DepSource;
use crate::store::JobState;
use crate::store::NewDependency;
use crate::store::NewTask;
use crate::store::ObservedPullRequest;
use crate::store::Task;
use crate::store::TaskStatus;
use crate::store::kv;
use axum::Json;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing;
use health::Waits;
use openraft::{RaftSnapshotBuilder, RaftStorage};
use version::{Version, Versions};

async fn open(dir: &Path) -> TaskStore {
    TaskStore::open_single(&dir.join("orch.db")).await.unwrap()
}

async fn log_len(dir: &Path) -> i64 {
    let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", dir.join("raft.db").display()))
        .await
        .unwrap();
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM log")
        .fetch_one(&pool)
        .await
        .unwrap();
    n
}

#[tokio::test]
async fn single_node_applies_kv_writes_through_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();

    let before = log_len(dir.path()).await;
    store.kv_set("cooldown:claude", "123").await.unwrap();
    assert_eq!(
        store.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("123")
    );
    assert_eq!(store.kv_increment("failure_count:claude").await.unwrap(), 1);
    assert_eq!(store.kv_increment("failure_count:claude").await.unwrap(), 2);
    assert_eq!(
        store.kv_insert_if_absent("approved:1", "a").await.unwrap(),
        "a"
    );
    assert_eq!(
        store.kv_insert_if_absent("approved:1", "b").await.unwrap(),
        "a"
    );
    store.kv_delete("cooldown:claude").await.unwrap();
    assert_eq!(store.kv_get("cooldown:claude").await.unwrap(), None);
    assert_eq!(log_len(dir.path()).await, before + 6);

    raft.stop().await;
}

#[tokio::test]
async fn local_keys_skip_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();

    let before = log_len(dir.path()).await;
    store.kv_set("metrics:ticks", "1").await.unwrap();
    assert_eq!(store.kv_increment("metrics:ticks").await.unwrap(), 2);
    assert_eq!(log_len(dir.path()).await, before);

    raft.stop().await;
}

#[tokio::test]
async fn restart_does_not_apply_an_entry_twice() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = open(dir.path()).await;
        let raft = start_single(&store, &dir.path().join("raft.db"))
            .await
            .unwrap();
        store.kv_increment("failure_count:codex").await.unwrap();
        store.kv_increment("failure_count:codex").await.unwrap();
        raft.stop().await;
    }

    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    assert_eq!(store.kv_increment("failure_count:codex").await.unwrap(), 3);
    raft.stop().await;
}

#[tokio::test]
async fn snapshot_moves_replicated_rows_and_keeps_local_ones() {
    let a_dir = tempfile::tempdir().unwrap();
    let a = open(a_dir.path()).await;
    a.kv_set("cooldown:claude", "1").await.unwrap();
    a.kv_set("metrics:a", "only on a").await.unwrap();
    let mut a_raft = RaftStore::open(&a_dir.path().join("raft.db"), a.clone())
        .await
        .unwrap();
    let snap = a_raft.build_snapshot().await.unwrap();

    let b_dir = tempfile::tempdir().unwrap();
    let b = open(b_dir.path()).await;
    b.kv_set("cooldown:stale", "x").await.unwrap();
    b.kv_set("metrics:b", "only on b").await.unwrap();
    let mut b_raft = RaftStore::open(&b_dir.path().join("raft.db"), b.clone())
        .await
        .unwrap();
    b_raft
        .install_snapshot(&snap.meta, snap.snapshot)
        .await
        .unwrap();

    assert_eq!(
        b.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("1")
    );
    assert_eq!(b.kv_get("cooldown:stale").await.unwrap(), None);
    assert_eq!(
        b.kv_get("metrics:b").await.unwrap().as_deref(),
        Some("only on b")
    );
    assert_eq!(b.kv_get("metrics:a").await.unwrap(), None);
}

#[tokio::test]
async fn apply_stamps_the_proposer_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let mut conn = store.pool().acquire().await.unwrap();
    apply::run(
        Command::KvSet {
            key: "cooldown:claude".into(),
            value: "1".into(),
        },
        &mut conn,
        "2026-01-02T03:04:05Z",
        true,
    )
    .await
    .unwrap();
    let (at,): (String,) = sqlx::query_as("SELECT updated_at FROM kv WHERE key = ?")
        .bind("cooldown:claude")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(at, "2026-01-02T03:04:05Z");
}

#[tokio::test]
async fn store_without_raft_applies_directly() {
    let store = TaskStore::open_memory().await.unwrap();
    store.kv_set("cooldown:claude", "1").await.unwrap();
    assert_eq!(store.kv_increment("failure_count:claude").await.unwrap(), 1);
    assert_eq!(
        store.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("1")
    );
}

fn new_task(title: &str, body: &str) -> NewTask {
    NewTask {
        repo: "owner/repo".into(),
        origin: "internal".into(),
        title: title.into(),
        body: body.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn task_writes_go_through_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();

    let a = store.create(&new_task("a", "")).await.unwrap();
    let b = store
        .create_internal("owner/repo", "b", "", "manual", "", None)
        .await
        .unwrap();
    assert_eq!((a, b), (1, 2));
    assert_eq!(
        store.get(b).await.unwrap().external_id.as_deref(),
        Some("internal:2")
    );

    assert!(
        store
            .update_status_if(a, TaskStatus::Routed, TaskStatus::New)
            .await
            .unwrap()
    );
    assert!(
        !store
            .update_status_if(a, TaskStatus::InProgress, TaskStatus::New)
            .await
            .unwrap()
    );
    assert_eq!(store.get(a).await.unwrap().status, TaskStatus::Routed);
    assert_eq!(store.increment(a, "attempts").await.unwrap(), 1);

    let before = log_len(dir.path()).await;
    store
        .set_fields(a, &[("worktree", serde_json::json!("/here"))])
        .await
        .unwrap();
    assert_eq!(
        log_len(dir.path()).await,
        before,
        "a local column skips the log"
    );
    store
        .set_fields(a, &[("branch", serde_json::json!("gh-issue-1"))])
        .await
        .unwrap();
    assert_eq!(log_len(dir.path()).await, before + 1);
    let task = store.get(a).await.unwrap();
    assert_eq!(
        (task.worktree.as_str(), task.branch.as_str()),
        ("/here", "gh-issue-1")
    );

    raft.stop().await;
}

#[tokio::test]
async fn restart_does_not_increment_a_task_counter_twice() {
    let dir = tempfile::tempdir().unwrap();
    let id = {
        let store = open(dir.path()).await;
        let raft = start_single(&store, &dir.path().join("raft.db"))
            .await
            .unwrap();
        let id = store.create(&new_task("a", "")).await.unwrap();
        store.increment(id, "push_failures").await.unwrap();
        raft.stop().await;
        id
    };

    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    assert_eq!(store.increment(id, "push_failures").await.unwrap(), 2);
    raft.stop().await;
}

#[tokio::test]
async fn snapshot_replaces_tasks_and_keeps_local_columns() {
    let a_dir = tempfile::tempdir().unwrap();
    let a = open(a_dir.path()).await;
    let active = a.create(&new_task("active", "active body")).await.unwrap();
    let done = a.create(&new_task("done", "a body")).await.unwrap();
    a.update_status(done, TaskStatus::Done).await.unwrap();
    let mut a_raft = RaftStore::open(&a_dir.path().join("raft.db"), a.clone())
        .await
        .unwrap();
    let snap = a_raft.build_snapshot().await.unwrap();

    let b_dir = tempfile::tempdir().unwrap();
    let b = open(b_dir.path()).await;
    let b_active = b.create(&new_task("b title", "b body")).await.unwrap();
    b.set_fields(b_active, &[("worktree", serde_json::json!("/b/wt"))])
        .await
        .unwrap();
    let b_done = b.create(&new_task("done", "b copy")).await.unwrap();
    let stale = b.create(&new_task("stale", "")).await.unwrap();
    b.append_activity(stale, "note", None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!((b_active, b_done), (active, done));

    let mut b_raft = RaftStore::open(&b_dir.path().join("raft.db"), b.clone())
        .await
        .unwrap();
    b_raft
        .install_snapshot(&snap.meta, snap.snapshot)
        .await
        .unwrap();

    let t = b.get(active).await.unwrap();
    assert_eq!(
        (t.title.as_str(), t.body.as_str()),
        ("active", "active body")
    );
    assert_eq!(
        t.worktree, "/b/wt",
        "a local column keeps this node's value"
    );
    let t = b.get(done).await.unwrap();
    assert_eq!(t.status, TaskStatus::Done);
    assert_eq!(t.body, "b copy", "a tombstone keeps this node's body");
    assert!(
        b.get(stale).await.is_err(),
        "a task missing from the snapshot goes"
    );
    assert!(b.get_activity(stale, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn snapshot_inserts_a_done_task_as_a_tombstone() {
    let a_dir = tempfile::tempdir().unwrap();
    let a = open(a_dir.path()).await;
    let done = a.create(&new_task("done", "a body")).await.unwrap();
    a.update_status(done, TaskStatus::Done).await.unwrap();
    let mut a_raft = RaftStore::open(&a_dir.path().join("raft.db"), a.clone())
        .await
        .unwrap();
    let snap = a_raft.build_snapshot().await.unwrap();

    let b_dir = tempfile::tempdir().unwrap();
    let b = open(b_dir.path()).await;
    let mut b_raft = RaftStore::open(&b_dir.path().join("raft.db"), b.clone())
        .await
        .unwrap();
    b_raft
        .install_snapshot(&snap.meta, snap.snapshot)
        .await
        .unwrap();
    let t = b.get(done).await.unwrap();
    assert_eq!(
        (t.title.as_str(), t.body.as_str(), t.status),
        ("done", "", TaskStatus::Done)
    );
    assert_eq!(b.create(&new_task("next", "")).await.unwrap(), done + 1);
}

#[tokio::test]
async fn dependency_job_and_channel_writes_go_through_the_log_and_the_snapshot() {
    let a_dir = tempfile::tempdir().unwrap();
    let a = open(a_dir.path()).await;
    let raft = start_single(&a, &a_dir.path().join("raft.db"))
        .await
        .unwrap();
    let task = a.create(&new_task("a", "")).await.unwrap();
    let before = log_len(a_dir.path()).await;
    let dep = NewDependency {
        repo: "owner/repo".into(),
        number: 7,
        source: DepSource::Cli,
    };
    a.replace_dependencies(task, slice::from_ref(&dep))
        .await
        .unwrap();
    assert_eq!(
        a.block_claim_if_waiting(task).await.unwrap(),
        Some(vec!["#7".to_string()])
    );
    a.upsert_job_state(&JobState {
        repo: "owner/repo".into(),
        job_id: "nightly".into(),
        last_run: Some("2026-01-01T00:00:00Z".into()),
        last_task_status: None,
        active_task_id: None,
    })
    .await
    .unwrap();
    a.subscribe_channel("telegram", "1", "owner/repo", None)
        .await
        .unwrap();
    assert_eq!(log_len(a_dir.path()).await, before + 4);

    a.kv_set("cooldown:x", "1").await.unwrap();
    let snap = raft.raft.trigger().snapshot().await;
    assert!(snap.is_ok());
    raft.stop().await;
    let mut a_raft = RaftStore::open(&a_dir.path().join("raft.db"), a.clone())
        .await
        .unwrap();
    let snap = a_raft.build_snapshot().await.unwrap();

    let b_dir = tempfile::tempdir().unwrap();
    let b = open(b_dir.path()).await;
    b.subscribe_channel("discord", "9", "other/repo", None)
        .await
        .unwrap();
    let mut b_raft = RaftStore::open(&b_dir.path().join("raft.db"), b.clone())
        .await
        .unwrap();
    b_raft
        .install_snapshot(&snap.meta, snap.snapshot)
        .await
        .unwrap();
    assert_eq!(b.list_dependencies(task).await.unwrap().len(), 1);
    assert_eq!(b.list_job_states("owner/repo").await.unwrap().len(), 1);
    assert_eq!(
        b.list_subscribers_for_repo("owner/repo")
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        b.list_subscribers_for_repo("other/repo").await.unwrap(),
        [] as [(String, String, String); 0]
    );
}

#[tokio::test]
async fn cli_writes_go_through_the_daemon_log() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = open(dir.path()).await;
    let raft = start_single(&daemon, &dir.path().join("raft.db"))
        .await
        .unwrap();
    let endpoint = local::serve(daemon.clone(), engine_progress::handler())
        .await
        .unwrap();

    let cli = open(dir.path()).await;
    cli.attach_daemon(endpoint.clone());
    let before = log_len(dir.path()).await;
    cli.kv_set("cooldown:claude", "9").await.unwrap();
    let id = cli.create(&new_task("from cli", "")).await.unwrap();
    assert_eq!(log_len(dir.path()).await, before + 2);
    assert_eq!(
        daemon.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("9")
    );
    assert_eq!(daemon.get(id).await.unwrap().title, "from cli");

    let err = cli
        .set_fields(id, &[("no_such_column", serde_json::json!(1))])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("allowlist"), "{err:#}");
    raft.stop().await;
}

#[tokio::test]
async fn cli_writes_directly_when_no_daemon_listens() {
    let dir = tempfile::tempdir().unwrap();
    let cli = open(dir.path()).await;
    let port = net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    cli.attach_daemon(local::Endpoint {
        url: format!("http://127.0.0.1:{port}/write"),
        token: "t".into(),
    });
    cli.kv_set("cooldown:claude", "1").await.unwrap();
    assert_eq!(
        cli.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn daemon_endpoint_refuses_a_wrong_token_and_a_foreign_host() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = open(dir.path()).await;
    let endpoint = local::serve(daemon.clone(), engine_progress::handler())
        .await
        .unwrap();
    let cmd = Command::KvSet {
        key: "cooldown:claude".into(),
        value: "1".into(),
    };

    let cli = open(dir.path()).await;
    cli.attach_daemon(local::Endpoint {
        url: endpoint.url.clone(),
        token: "wrong".into(),
    });
    let err = cli.kv_set("cooldown:claude", "1").await.unwrap_err();
    assert!(err.to_string().contains("401"), "{err:#}");
    assert_eq!(daemon.kv_get("cooldown:claude").await.unwrap(), None);

    let port = endpoint
        .url
        .split(':')
        .nth(2)
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let res = reqwest::Client::new()
        .post(format!("http://localhost:{port}/write"))
        .bearer_auth(&endpoint.token)
        .json(&cmd)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401, "a Host other than 127.0.0.1 is refused");

    let body = fs::read_to_string(env::temp_dir().join("orch-test-state/cluster.port"))
        .unwrap_or_default();
    if body.contains(&endpoint.token) {
        let mode = fs::metadata(env::temp_dir().join("orch-test-state/cluster.port"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

async fn bound_listener() -> (String, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    (listener.local_addr().unwrap().to_string(), listener)
}

struct Member {
    store: TaskStore,
    node: Node,
}

async fn start_member(
    dir: &Path,
    id: NodeId,
    voters: &BTreeMap<NodeId, String>,
    secret: &str,
    elect: bool,
    listener: TcpListener,
) -> Member {
    start_member_on(dir, id, voters, secret, elect, listener, Version::current()).await
}

async fn start_member_on(
    dir: &Path,
    id: NodeId,
    voters: &BTreeMap<NodeId, String>,
    secret: &str,
    elect: bool,
    listener: TcpListener,
    version: Version,
) -> Member {
    let store = open(dir).await;
    let node = start_node_on(
        &store,
        &dir.join("raft.db"),
        NodeConfig {
            name: format!("node{id}"),
            id,
            addr: voters[&id].clone(),
            secret: secret.into(),
            voters: voters.clone(),
            elect,
            version,
            auto_upgrade: false,
        },
        listener,
    )
    .await
    .unwrap();
    Member { store, node }
}

/// Short timers, so a test sees backoff, the waiting state and a write timeout within seconds
fn quick() -> Timing {
    Timing {
        waits: Waits {
            unreachable: Duration::from_millis(200),
            rejected: Duration::from_millis(200),
            cap: Duration::from_secs(2),
        },
        write_timeout: Duration::from_secs(2),
        watch_every: Duration::from_millis(100),
        ..Timing::default()
    }
}

async fn start_quick(
    dir: &Path,
    id: NodeId,
    voters: &BTreeMap<NodeId, String>,
    listener: TcpListener,
) -> Member {
    let store = open(dir).await;
    let node = start_node_with(
        &store,
        &dir.join("raft.db"),
        NodeConfig {
            name: format!("node{id}"),
            id,
            addr: voters[&id].clone(),
            secret: "s3cret".into(),
            voters: voters.clone(),
            elect: true,
            version: Version::current(),
            auto_upgrade: false,
        },
        listener,
        quick(),
    )
    .await
    .unwrap();
    Member { store, node }
}

async fn leader_of(members: &BTreeMap<NodeId, Member>) -> NodeId {
    let nodes: Vec<&Node> = members.values().map(|m| &m.node).collect();
    for _ in 0..200 {
        if let Some(id) = settled_leader(&nodes).await {
            return id;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    panic!("no leader elected");
}

async fn wait_for_task(store: &TaskStore, id: i64) -> Task {
    for _ in 0..200 {
        if let Ok(t) = store.get(id).await {
            return t;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    panic!("task {id} never arrived");
}

async fn voters(n: u64) -> (BTreeMap<NodeId, String>, BTreeMap<NodeId, TcpListener>) {
    let mut addrs = BTreeMap::new();
    let mut listeners = BTreeMap::new();
    for id in 1..=n {
        let (addr, listener) = bound_listener().await;
        addrs.insert(id, addr);
        listeners.insert(id, listener);
    }
    (addrs, listeners)
}

/// Bind the port of a node that just stopped. Its server task can hold the socket for a moment
/// after `stop` returns, so a single bind fails with AddrInUse now and then
async fn rebind(addr: &str) -> TcpListener {
    for _ in 0..100 {
        match TcpListener::bind(addr).await {
            Ok(listener) => return listener,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("bind {addr}: {e}"),
        }
    }

    panic!("{addr} stayed in use after its node stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn three_voters_fail_over_and_catch_up() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            true,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }

    let first = leader_of(&members).await;
    let follower = *members.keys().find(|id| **id != first).unwrap();
    let a = members[&follower]
        .store
        .create(&new_task("a", "body a"))
        .await
        .unwrap();
    for m in members.values() {
        assert_eq!(wait_for_task(&m.store, a).await.title, "a");
    }

    members.remove(&first).unwrap().node.stop().await;
    let second = leader_of(&members).await;
    assert_ne!(first, second);
    let any = members.values().next().unwrap();
    let b = any.store.create(&new_task("b", "")).await.unwrap();
    assert_eq!(b, a + 1);

    let back = start_member(
        dirs[usize::try_from(first - 1).unwrap()].path(),
        first,
        &voters,
        "s3cret",
        true,
        // The stopped node released its port, so a restart binds it again
        rebind(&voters[&first]).await,
    )
    .await;
    assert_eq!(wait_for_task(&back.store, b).await.title, "b");
    back.node.stop().await;
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_witness_votes_but_never_leads() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let witness = id == 3;
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            !witness,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }

    let first = leader_of(&members).await;
    assert_ne!(first, 3);
    members.remove(&first).unwrap().node.stop().await;
    let second = leader_of(&members).await;
    assert_ne!(second, 3, "the witness took the lead");
    assert_ne!(second, first);
    let id = members[&3]
        .store
        .create(&new_task("via witness", ""))
        .await
        .unwrap();
    assert_eq!(
        wait_for_task(&members[&second].store, id).await.title,
        "via witness"
    );
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_the_wrong_secret_gets_nothing() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let secret = if id == 3 { "other" } else { "s3cret" };
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            secret,
            id != 3,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }

    // The outsider never learns the leader, so only the two others settle on one
    let outsider = members.remove(&3).unwrap();
    let leader = leader_of(&members).await;
    let id = members[&leader]
        .store
        .create(&new_task("a", ""))
        .await
        .unwrap();
    let other = if leader == 1 { 2 } else { 1 };
    wait_for_task(&members[&other].store, id).await;
    time::sleep(Duration::from_millis(500)).await;
    assert!(outsider.store.get(id).await.is_err());
    outsider.node.stop().await;
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_learner_joins_through_any_node_and_catches_up() {
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            true,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }

    let leader = leader_of(&members).await;
    let before = members[&leader]
        .store
        .create(&new_task("before", ""))
        .await
        .unwrap();

    let (addr, learner_listener) = bound_listener().await;
    let mut all = voters.clone();
    all.insert(4, addr.clone());
    let learner_store = open(dirs[3].path()).await;
    let learner = start_node_on(
        &learner_store,
        &dirs[3].path().join("raft.db"),
        NodeConfig {
            name: "m4".into(),
            id: 4,
            addr: addr.clone(),
            secret: "s3cret".into(),
            voters: BTreeMap::new(),
            elect: true,
            version: Version::current(),
            auto_upgrade: false,
        },
        learner_listener,
    )
    .await
    .unwrap();

    let follower = *members.keys().find(|id| **id != leader).unwrap();
    let hello = network::probe(
        &voters[&follower],
        "s3cret",
        Some(&format!("node{follower}")),
    )
    .await
    .unwrap();
    assert_eq!(
        (hello.name.as_str(), hello.leader),
        (format!("node{follower}").as_str(), Some(leader))
    );
    assert!(
        network::probe(&voters[&follower], "wrong", None)
            .await
            .is_none()
    );
    assert!(
        network::probe(&voters[&follower], "s3cret", Some("impostor"))
            .await
            .is_none()
    );

    // A loaded runner can trigger a re-election here, and the leader answers "no leader yet" until it ends
    let join = network::Join { id: 4, addr };
    let mut joined = Err(anyhow::anyhow!("join never sent"));
    for _ in 0..200 {
        joined = network::send_join(&voters[&follower], "s3cret", &join).await;
        if joined.is_ok() {
            break;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    joined.unwrap();
    assert_eq!(wait_for_task(&learner_store, before).await.title, "before");
    let after = learner_store
        .create(&new_task("from learner", ""))
        .await
        .unwrap();
    assert_eq!(
        wait_for_task(&members[&leader].store, after).await.title,
        "from learner"
    );

    learner.stop().await;
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test]
async fn probe_never_sends_the_secret_and_rejects_a_peer_without_proof() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = Arc::clone(&seen);
    let fake = axum::Router::new().route(
        "/cluster/hello",
        routing::get(move |headers: HeaderMap| {
            let record = Arc::clone(&record);
            async move {
                let names = headers.keys().map(ToString::to_string).collect::<Vec<_>>();
                let values = headers
                    .values()
                    .filter_map(|v| v.to_str().ok().map(str::to_string))
                    .collect::<Vec<_>>();
                record
                    .lock()
                    .unwrap()
                    .extend(names.into_iter().chain(values));
                axum::Json(network::Hello {
                    name: "impostor".into(),
                    id: 9,
                    witness: false,
                    leader: None,
                    term: 0,
                    proof: "00".into(),
                    version: None,
                    needs_upgrade: None,
                    auto_upgrade: false,
                    upgrade_error: None,
                    upgrade_wait: None,
                    no_github_login: false,
                    manual: None,
                })
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, fake).await.ok() });

    // The probe gives up after 1 s, which a loaded test run can exceed, so it tries a few times
    for _ in 0..5 {
        assert!(network::probe(&addr, "s3cret", None).await.is_none());
        if !seen.lock().unwrap().is_empty() {
            break;
        }
    }

    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty(), "the fake peer was probed");
    assert!(
        !seen.iter().any(|v| v.contains("s3cret")),
        "the secret reached the peer: {seen:?}"
    );
    assert!(!seen.iter().any(|v| v == "x-orch-cluster-secret"));
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = process::Command::new("git")
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_head(dir: &Path, rev: &str) -> String {
    let out = process::Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::test]
async fn progress_commits_what_is_left_pushes_and_keeps_the_last_five() {
    let root = tempfile::tempdir().unwrap();
    let bare = root.path().join("origin.git");
    let wt = root.path().join("wt");
    git_ok(
        root.path(),
        &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    git_ok(
        root.path(),
        &["clone", bare.to_str().unwrap(), wt.to_str().unwrap()],
    );
    git_ok(&wt, &["config", "user.name", "T"]);
    git_ok(&wt, &["config", "user.email", "t@t"]);
    git_ok(&wt, &["config", "commit.gpgsign", "false"]);
    fs::write(wt.join("a.txt"), "a").unwrap();
    git_ok(&wt, &["add", "a.txt"]);
    git_ok(&wt, &["commit", "-m", "base"]);
    git_ok(&wt, &["push", "origin", "main"]);
    git_ok(&wt, &["checkout", "-b", "gh-issue-1"]);

    let store = TaskStore::open_memory().await.unwrap();
    let id = store.create(&new_task("t", "")).await.unwrap();
    let path = wt.display().to_string();
    store
        .set_fields(id, &[("worktree", serde_json::json!(path))])
        .await
        .unwrap();

    fs::write(wt.join("b.txt"), "left by the agent").unwrap();
    let report = progress::Report {
        worktree: path.clone(),
        done: "step one".into(),
        left: "step two".into(),
        state: "green".into(),
        cli_committed: false,
        cli_error: None,
    };
    let record = engine_progress::handle(&store, "m4", report.clone())
        .await
        .unwrap();
    assert_eq!(record.committed_by, "orch");
    assert_eq!(record.pushed_by, "orch");
    assert_eq!(record.branch, "gh-issue-1");
    assert_eq!(git_head(&bare, "refs/heads/gh-issue-1"), record.commit);

    for n in 0..6 {
        engine_progress::handle(
            &store,
            "m4",
            progress::Report {
                done: format!("step {n}"),
                ..report.clone()
            },
        )
        .await
        .unwrap();
    }

    let records = progress::list(&store, id).await.unwrap();
    assert_eq!(records.len(), 5);
    assert_eq!(records.last().unwrap().done, "step 5");
    assert_eq!(records.last().unwrap().committed_by, "none");
    assert_eq!(records.last().unwrap().pushed_by, "agent");

    let elsewhere = progress::Report {
        worktree: root.path().display().to_string(),
        ..report
    };
    assert!(
        engine_progress::handle(&store, "m4", elsewhere)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_store_leads_alone_and_one_node_of_three_leads() {
    assert!(TaskStore::open_memory().await.unwrap().is_leader());

    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let node = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    assert!(store.is_leader());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn exactly_one_of_three_nodes_leads() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            true,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }

    let leader = leader_of(&members).await;
    for _ in 0..40 {
        let leading: Vec<NodeId> = members
            .iter()
            .filter(|(_, m)| m.store.is_leader())
            .map(|(id, _)| *id)
            .collect();
        if leading == [leader] {
            break;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    for (id, m) in &members {
        assert_eq!(m.store.is_leader(), *id == leader, "node {id}");
    }

    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_proof_is_rejected() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            true,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }

    leader_of(&members).await;
    let real = voters[&1].clone();
    // A host that forwards the probe to a real member and hands back its genuine answer
    let relay = axum::Router::new().route(
        "/cluster/hello",
        routing::get(move |headers: HeaderMap| {
            let real = real.clone();
            async move {
                let mut req = reqwest::Client::new().get(format!("http://{real}/cluster/hello"));
                for (k, v) in &headers {
                    if k.as_str().starts_with("x-orch") {
                        req = req.header(k.as_str(), v.as_bytes());
                    }
                }
                let body = req.send().await.unwrap().text().await.unwrap();
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, relay).await.ok() });

    assert!(
        network::probe(&voters[&1], "s3cret", Some("node1"))
            .await
            .is_some()
    );
    assert!(network::probe(&relay_addr, "s3cret", None).await.is_none());
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test]
async fn one_machine_keeps_autoincrement_ids_and_task_json() {
    let store = TaskStore::open_memory().await.unwrap();
    let labels: Vec<String> = vec![];
    let ext = crate::store::UpsertExternal {
        repo: "owner/repo",
        ext_id: "1",
        title: "t",
        body: "",
        author: "",
        url: "",
        labels: &labels,
        origin: "github",
    };
    let first = store.upsert_external(&ext).await.unwrap();
    // A conflicting upsert still moves AUTOINCREMENT's counter, as on main
    assert_eq!(store.upsert_external(&ext).await.unwrap(), first);
    let next = store.create(&new_task("next", "")).await.unwrap();
    assert_eq!(next, first + 2, "AUTOINCREMENT, not MAX(id)+1");

    let json = serde_json::to_value(store.get(next).await.unwrap()).unwrap();
    assert!(json.get("owner_node").is_none());
}

#[tokio::test]
async fn a_replicated_write_never_touches_local_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let mut conn = store.pool().acquire().await.unwrap();
    let raft_key = Command::KvSet {
        key: "raft:vote".into(),
        value: "forged".into(),
    };
    assert!(
        apply::run(raft_key.clone(), &mut conn, "2026-01-02T03:04:05Z", true)
            .await
            .is_err()
    );
    assert!(
        apply::run(raft_key, &mut conn, "2026-01-02T03:04:05Z", false)
            .await
            .is_ok()
    );

    let worktree = Command::TaskSetFields {
        id: 1,
        updates: vec![("worktree".into(), serde_json::json!("/"))],
        silent: false,
    };
    let err = apply::run(worktree, &mut conn, "2026-01-02T03:04:05Z", true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("worktree"), "{err}");
}

#[tokio::test]
async fn a_snapshot_never_brings_in_local_keys() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let mut conn = store.pool().acquire().await.unwrap();
    let rows = vec![
        (
            "raft:vote".to_string(),
            "forged".to_string(),
            "t".to_string(),
        ),
        (
            "cooldown:claude".to_string(),
            "1".to_string(),
            "t".to_string(),
        ),
    ];
    kv::replace_replicated(&mut conn, &rows).await.unwrap();
    drop(conn);
    assert_eq!(store.kv_get("raft:vote").await.unwrap(), None);
    assert_eq!(
        store.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("1")
    );
}

const OLD: Version = Version(1, 0, 0);
const NEW: Version = Version(1, 1, 0);

/// Node 1 leads, node 2 never elects, so the test knows which node proposes every entry
async fn leader_and_follower(
    dirs: &[tempfile::TempDir],
    leader: Version,
    follower: Version,
) -> (BTreeMap<NodeId, String>, Member, Member) {
    let (voters, mut listeners) = voters(2).await;
    let a = start_member_on(
        dirs[0].path(),
        1,
        &voters,
        "s3cret",
        true,
        listeners.remove(&1).unwrap(),
        leader,
    )
    .await;
    let b = start_member_on(
        dirs[1].path(),
        2,
        &voters,
        "s3cret",
        false,
        listeners.remove(&2).unwrap(),
        follower,
    )
    .await;
    for _ in 0..200 {
        if a.node.is_leader() {
            break;
        }

        time::sleep(Duration::from_millis(50)).await;
    }
    assert!(a.node.is_leader(), "node 1 never led");
    (voters, a, b)
}

async fn wait_for_kv(store: &TaskStore, key: &str) -> Option<String> {
    for _ in 0..200 {
        if let Some(v) = store.kv_get(key).await.unwrap() {
            return Some(v);
        }

        time::sleep(Duration::from_millis(50)).await;
    }
    None
}

#[test]
fn versions_compare_as_three_numbers() {
    assert_eq!("0.110.0".parse::<Version>().unwrap(), Version(0, 110, 0));
    assert!("0.110.0".parse::<Version>().unwrap() > "0.99.9".parse().unwrap());
    assert_eq!("1.2.3-rc1".parse::<Version>().unwrap(), Version(1, 2, 3));
    assert!("1.2".parse::<Version>().is_err());
    assert!(
        version::may_apply(OLD, None),
        "no stamp is older than any version"
    );
    assert!(version::may_apply(NEW, Some(OLD)));
    assert!(!version::may_apply(OLD, Some(NEW)));
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_of_the_same_version_replicate() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, a, b) = leader_and_follower(&dirs, NEW, NEW).await;
    a.store.kv_set("cooldown:claude", "1").await.unwrap();
    assert_eq!(
        wait_for_kv(&b.store, "cooldown:claude").await.as_deref(),
        Some("1")
    );
    assert_eq!(b.node.needs_upgrade(), None);
    assert_eq!(b.node.highest_peer_version(), Some(NEW));
    a.node.stop().await;
    b.node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_node_stops_at_a_newer_entry_and_catches_up_once_upgraded() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, a, b) = leader_and_follower(&dirs, NEW, OLD).await;
    a.store.kv_set("cooldown:claude", "1").await.unwrap();
    let id = a.store.create(&new_task("new", "")).await.unwrap();

    for _ in 0..200 {
        if b.node.needs_upgrade().is_some() {
            break;
        }

        time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(b.node.needs_upgrade(), Some(NEW));
    assert!(!b.node.is_leader());
    assert_eq!(b.node.highest_peer_version(), Some(NEW));
    time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.store.kv_get("cooldown:claude").await.unwrap(), None);
    assert!(b.store.get(id).await.is_err());
    let me = members(&b.node).into_iter().find(|m| m.me).unwrap();
    assert_eq!((me.version, me.needs_upgrade), (Some(OLD), Some(NEW)));

    b.node.stop().await;
    // A restart on the same version stays stopped
    let b = start_member_on(
        dirs[1].path(),
        2,
        &voters,
        "s3cret",
        false,
        rebind(&voters[&2]).await,
        OLD,
    )
    .await;
    assert_eq!(b.node.needs_upgrade(), Some(NEW));
    time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.store.kv_get("cooldown:claude").await.unwrap(), None);
    b.node.stop().await;

    let b = start_member_on(
        dirs[1].path(),
        2,
        &voters,
        "s3cret",
        false,
        rebind(&voters[&2]).await,
        NEW,
    )
    .await;
    assert_eq!(b.node.needs_upgrade(), None);
    assert_eq!(wait_for_task(&b.store, id).await.title, "new");
    assert_eq!(
        b.store.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("1")
    );
    a.node.stop().await;
    b.node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_node_applies_older_entries() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, a, b) = leader_and_follower(&dirs, OLD, NEW).await;
    a.store.kv_set("cooldown:claude", "1").await.unwrap();
    assert_eq!(
        wait_for_kv(&b.store, "cooldown:claude").await.as_deref(),
        Some("1")
    );
    assert_eq!(b.node.needs_upgrade(), None);
    a.node.stop().await;
    b.node.stop().await;
}

#[tokio::test]
async fn an_older_node_refuses_a_snapshot_from_a_newer_one() {
    let a_dir = tempfile::tempdir().unwrap();
    let a = open(a_dir.path()).await;
    a.kv_set("cooldown:claude", "1").await.unwrap();
    let mut a_raft = RaftStore::open_with(
        &a_dir.path().join("raft.db"),
        a.clone(),
        Arc::new(Versions::new(Some(NEW))),
    )
    .await
    .unwrap();
    let snap = a_raft.build_snapshot().await.unwrap();

    let b_dir = tempfile::tempdir().unwrap();
    let b = open(b_dir.path()).await;
    b.kv_set("cooldown:stale", "x").await.unwrap();
    let old = Arc::new(Versions::new(Some(OLD)));
    let mut b_raft =
        RaftStore::open_with(&b_dir.path().join("raft.db"), b.clone(), Arc::clone(&old))
            .await
            .unwrap();
    b_raft
        .install_snapshot(&snap.meta, snap.snapshot)
        .await
        .unwrap();
    assert_eq!(old.needs_upgrade(), Some(NEW));
    assert_eq!(b.kv_get("cooldown:claude").await.unwrap(), None);
    assert_eq!(
        b.kv_get("cooldown:stale").await.unwrap().as_deref(),
        Some("x")
    );

    // The stop outlives a restart on the old version and clears on the new one
    let again = Arc::new(Versions::new(Some(OLD)));
    RaftStore::open_with(&b_dir.path().join("raft.db"), b.clone(), Arc::clone(&again))
        .await
        .unwrap();
    assert_eq!(again.needs_upgrade(), Some(NEW));
    let upgraded = Arc::new(Versions::new(Some(NEW)));
    RaftStore::open_with(&b_dir.path().join("raft.db"), b, Arc::clone(&upgraded))
        .await
        .unwrap();
    assert_eq!(upgraded.needs_upgrade(), None);
}

#[test]
fn a_hello_or_request_from_an_older_peer_parses() {
    let hello: network::Hello =
        serde_json::from_str(r#"{"name":"m1","id":1,"witness":false,"proof":"ab"}"#).unwrap();
    assert_eq!((hello.version, hello.needs_upgrade), (None, None));

    let req: Request = serde_json::from_str(
        r#"{"now":"2026-01-02T03:04:05Z","cmd":{"op":"kv_delete","key":"cooldown:x"}}"#,
    )
    .unwrap();
    assert_eq!(req.version, None);
    let stamped = Request {
        version: Some(NEW),
        ..req
    };
    let json = serde_json::to_string(&stamped).unwrap();
    assert!(json.contains(r#""version":"1.1.0""#), "{json}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_leader_steps_aside_for_a_write_from_a_newer_node() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, a, b) = leader_and_follower(&dirs, OLD, NEW).await;
    b.node.raft.runtime_config().elect(true);

    b.store.kv_set("cooldown:claude", "1").await.unwrap();
    assert_eq!(a.node.needs_upgrade(), Some(NEW));
    assert!(b.node.is_leader(), "the newer node took the lead");
    assert_eq!(
        b.store.kv_get("cooldown:claude").await.unwrap().as_deref(),
        Some("1")
    );
    time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.store.kv_get("cooldown:claude").await.unwrap(), None);
    a.node.stop().await;
    b.node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn describe_reports_each_answering_node_and_its_last_upgrade_error() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (_, a, b) = leader_and_follower(&dirs, NEW, OLD).await;
    b.node
        .versions()
        .set_upgrade_error(Some("crates.io has no 0.111.0".into()));
    let waits = WaitReport {
        kind: "voter_unreachable".into(),
        node: Some(3),
        count: None,
    };
    b.node.versions().set_upgrade_wait(Some(waits.clone()));

    let seen = describe(&a.node).await;
    let peer = seen.iter().find(|m| m.id == 2).unwrap();
    assert_eq!(peer.version, Some(OLD));
    let answered = peer.answered.clone().unwrap();
    assert!(!answered.auto_upgrade);
    assert_eq!(
        answered.upgrade_error.as_deref(),
        Some("crates.io has no 0.111.0")
    );
    assert!(!answered.name.is_empty());
    assert_eq!(answered.manual, None);
    // The peer's own reason reaches the machine that asked
    assert_eq!(answered.upgrade_wait, Some(waits));
    assert!(seen.iter().find(|m| m.me).unwrap().answered.is_some());

    let view = upgrade::View::of(2, b.node.versions(), &describe(&b.node).await).unwrap();
    assert_eq!((view.mine, view.leader), (OLD, Some(1)));
    assert_eq!(view.target(), Some(NEW));
    assert!(view.peers.iter().all(|p| p.reachable));
    a.node.stop().await;
    b.node.stop().await;
}

#[test]
fn a_snapshot_chunk_gets_time_for_a_slow_link() {
    let c = config().unwrap();

    // The library default is 200 ms, which a node 170 ms away never meets
    assert!(c.install_snapshot_timeout() >= Duration::from_secs(30));
    assert!(c.install_snapshot_timeout() > Duration::from_millis(c.heartbeat_interval) * 10);
}

#[test]
fn a_snapshot_chunk_fits_a_default_request_body() {
    let c = config().unwrap();
    let chunk = usize::try_from(c.snapshot_max_chunk_size).unwrap();

    // The worst case, every byte takes three digits and a comma
    let body = serde_json::to_vec(&vec![255u8; chunk]).unwrap();

    // axum's default limit, which a peer on an older version still has
    assert!(body.len() < 2 * 1024 * 1024, "{} bytes", body.len());
}

/// A voter that refuses every vote and answers each append with 422, or with a success when told
#[derive(Clone, Default)]
struct Rejecting {
    accept: Arc<AtomicBool>,
    /// When each append came, and whether it was rejected
    appends: Arc<Mutex<Vec<(Instant, bool)>>>,
}

impl Rejecting {
    fn serve(&self, listener: TcpListener) {
        let me = self.clone();
        let append = move || {
            let me = me.clone();
            async move {
                let accept = me.accept.load(Ordering::SeqCst);
                me.appends.lock().unwrap().push((Instant::now(), !accept));
                if accept {
                    Json(Ok::<_, RaftError<NodeId>>(
                        AppendEntriesResponse::<NodeId>::Success,
                    ))
                    .into_response()
                } else {
                    StatusCode::UNPROCESSABLE_ENTITY.into_response()
                }
            }
        };
        let app = axum::Router::new()
            .route("/raft/append", routing::post(append))
            .route(
                "/raft/vote",
                routing::post(|| async { StatusCode::UNPROCESSABLE_ENTITY }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await });
    }

    fn rejected_since(&self, since: Instant) -> Vec<Instant> {
        self.appends
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, rejected)| *rejected && *at >= since)
            .map(|(at, _)| *at)
            .collect()
    }

    fn accepted(&self) -> usize {
        self.appends
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, r)| !r)
            .count()
    }
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }

        time::sleep(Duration::from_millis(50)).await;
    }

    panic!("{what} never happened");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_rejects_entries_gets_few_attempts_and_the_wait_resets_after_a_success() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let fake = Rejecting::default();
    fake.serve(listeners.remove(&3).unwrap());
    let mut members = BTreeMap::new();
    for id in 1..=2 {
        let dir = dirs[usize::try_from(id - 1).unwrap()].path();
        let m = start_quick(dir, id, &voters, listeners.remove(&id).unwrap()).await;
        members.insert(id, m);
    }

    let leader = leader_of(&members).await;
    let lead = &members[&leader];
    // The majority holds, so the cluster commits as before
    lead.store.kv_set("cooldown:claude", "1").await.unwrap();

    let start = Instant::now();
    wait_until("a rejected append", || {
        !fake.rejected_since(start).is_empty()
    })
    .await;
    let first = fake.rejected_since(start)[0];
    time::sleep_until(first + Duration::from_secs(3)).await;
    let window: Vec<Instant> = fake
        .rejected_since(first)
        .into_iter()
        .filter(|at| *at < first + Duration::from_secs(3))
        .collect();
    // Waits of 0.2, 0.4, 0.8 and 1.6 s, each plus up to one heartbeat. Without them it is hundreds
    assert!(
        window.len() <= 8,
        "{} attempts in 3 s: {window:?}",
        window.len()
    );
    let seen = super::members(&lead.node);
    let peer = seen.iter().find(|m| m.id == 3).unwrap();
    assert_eq!(peer.problem, Some(Failure::Rejects { status: 422 }));
    assert_eq!(
        quorum_of(&seen),
        Some(Quorum {
            ready: 2,
            voters: 3
        }),
        "the majority holds with one peer rejecting"
    );
    wait_until("the leader to see 2 of 3 voters", || {
        lead.node.health.quorum().is_some_and(Quorum::holds)
    })
    .await;
    assert!(lead.node.no_majority().is_none(), "the majority holds");

    fake.accept.store(true, Ordering::SeqCst);
    wait_until("an accepted append", || fake.accepted() > 0).await;
    let seen = super::members(&lead.node);
    assert_eq!(
        seen.iter().find(|m| m.id == 3).unwrap().problem,
        None,
        "a success clears the problem"
    );

    fake.accept.store(false, Ordering::SeqCst);
    let reset = Instant::now();
    wait_until("two rejected appends after the success", || {
        fake.rejected_since(reset).len() >= 2
    })
    .await;
    let again = fake.rejected_since(reset);
    // The wait starts over at 0.2 s instead of the 2 s cap the first streak reached
    assert!(
        again[1] - again[0] < Duration::from_secs(1),
        "the wait did not reset: {again:?}"
    );

    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_left_alone_fails_its_writes_inside_the_timeout_and_names_each_peer() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        let dir = dirs[usize::try_from(id - 1).unwrap()].path();
        let m = start_quick(dir, id, &voters, listeners.remove(&id).unwrap()).await;
        members.insert(id, m);
    }

    let leader = leader_of(&members).await;
    let others: Vec<NodeId> = members.keys().copied().filter(|id| *id != leader).collect();
    for id in &others {
        members.remove(id).unwrap().node.stop().await;
    }

    let lead = &members[&leader];
    let started = Instant::now();
    let err = lead.store.kv_set("cooldown:claude", "1").await.unwrap_err();
    assert!(
        started.elapsed() < quick().write_timeout + Duration::from_secs(1),
        "the write took {:?}: {err:#}",
        started.elapsed()
    );

    wait_until("the leader to see it has no majority", || {
        lead.node.no_majority().is_some()
    })
    .await;
    let seen = super::members(&lead.node);
    for id in &others {
        assert_eq!(
            seen.iter().find(|m| m.id == *id).unwrap().problem,
            Some(Failure::Refused),
            "node {id}"
        );
    }
    assert_eq!(
        quorum_of(&seen),
        Some(Quorum {
            ready: 1,
            voters: 3
        })
    );

    // Once the leader knows, a write fails at once instead of waiting for the timeout
    let started = Instant::now();
    let err = lead.store.kv_set("cooldown:codex", "1").await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert!(format!("{err:#}").contains("no majority"), "{err:#}");

    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test]
async fn a_single_node_has_no_quorum_to_report_and_writes_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    store.kv_set("cooldown:claude", "1").await.unwrap();
    assert_eq!(raft.no_majority(), None, "a single node always commits");
    assert!(
        members(&raft).iter().all(|m| m.problem.is_none()),
        "no peers"
    );
    raft.stop().await;
}

#[test]
fn a_send_of_entries_gets_a_second_and_elections_wait_longer() {
    let c = config_with(HEARTBEAT_MS).unwrap();

    // A node 170 ms away needs more than one round trip inside the limit
    assert!(c.heartbeat_interval >= 1000);
    assert!(c.election_timeout_min >= c.heartbeat_interval * 4);
    assert!(c.election_timeout_max > c.election_timeout_min);
}

#[test]
fn entries_behind_counts_from_the_last_confirmed_index() {
    assert_eq!(entries_behind(Some(100), Some(100)), Some(0));
    assert_eq!(entries_behind(Some(100), Some(88)), Some(12));
    // A peer that confirmed nothing lacks index 0 too
    assert_eq!(entries_behind(Some(100), None), Some(101));
    assert_eq!(entries_behind(None, None), None);
    // A stale metric must not underflow
    assert_eq!(entries_behind(Some(5), Some(9)), Some(0));
}

/// Longer than a follower waits to campaign once its leader is gone: the lease plus the longest
/// election timeout, which is 4 s with the test heartbeat. A voter that may lead does so within it
const WOULD_HAVE_LED: Duration = Duration::from_secs(6);

/// One node set up to lead and held for its missing token, as `boot` starts it, and two witnesses
async fn held_voter_and_witnesses(
    dirs: &[tempfile::TempDir],
    leader: Option<NodeId>,
) -> (BTreeMap<NodeId, String>, BTreeMap<NodeId, Member>) {
    let (voters, mut listeners) = voters(dirs.len() as u64).await;
    let mut members = BTreeMap::new();
    for id in 1..=dirs.len() as u64 {
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            Some(id) == leader,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }
    members[&2].node.versions().hold_for_login();
    (voters, members)
}

#[test]
fn a_voter_starts_held_only_when_the_config_lets_it_lead_and_it_has_no_token() {
    let voters = BTreeMap::from([(1, "a:1".to_string()), (2, "b:1".to_string())]);
    let plan = |elect: bool| config::Plan {
        name: "n".into(),
        id: 1,
        addr: "a:1".into(),
        voters: if elect {
            voters.clone()
        } else {
            BTreeMap::new()
        },
        elect,
        learner: false,
    };

    let with_token = boot(&plan(true), true);
    assert!(with_token.elect && !with_token.held);
    assert_eq!(with_token.voters, voters);

    // No election and no voters to initialize with, the way a witness starts
    let held = boot(&plan(true), false);
    assert!(!held.elect && held.held);
    assert!(held.voters.is_empty());

    // A configured witness or a learner is what its config says, with or without a token
    for login in [true, false] {
        let witness = boot(&plan(false), login);
        assert!(!witness.elect && !witness.held);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_voter_with_no_github_token_never_leads_until_it_has_one() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut members) = held_voter_and_witnesses(&dirs, Some(1)).await;
    assert_eq!(leader_of(&members).await, 1);

    // Its peers hear the reason, and that it is a witness for now
    let seen = describe(&members[&1].node).await;
    let held = seen.iter().find(|m| m.id == 2).unwrap().answered.clone();
    assert!(held.unwrap().no_github_login);
    let plain = seen.iter().find(|m| m.id == 3).unwrap().answered.clone();
    assert!(!plain.unwrap().no_github_login);
    assert!(members[&2].node.no_github_login());

    // With the only leader gone, the held node has a majority with the witness and still waits
    members.remove(&1).unwrap().node.stop().await;
    time::sleep(WOULD_HAVE_LED).await;
    assert!(
        !members[&2].node.is_leader(),
        "a node with no token took the lead"
    );
    assert!(!members[&3].node.is_leader());

    // The control: once released, the same node leads inside the same window
    release(&members[&2].node, voters).await;
    let led = time::timeout(WOULD_HAVE_LED, leader_of(&members)).await;
    assert_eq!(led.ok(), Some(2));
    assert!(!members[&2].node.no_github_login());
    let seen = describe(&members[&3].node).await;
    let freed = seen.iter().find(|m| m.id == 2).unwrap().answered.clone();
    assert!(!freed.unwrap().no_github_login);
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_released_voter_that_waits_for_an_upgrade_still_never_leads() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut members) = held_voter_and_witnesses(&dirs, Some(1)).await;
    assert_eq!(leader_of(&members).await, 1);

    // step_aside switches election off for a node that needs a newer version
    members[&2].node.versions().hold(Version(99, 0, 0));
    time::sleep(Duration::from_millis(200)).await;
    members.remove(&1).unwrap().node.stop().await;
    release(&members[&2].node, voters).await;

    time::sleep(WOULD_HAVE_LED).await;
    assert!(
        !members[&2].node.is_leader(),
        "a node that needs an upgrade took the lead"
    );
    // The hold for the token is over, so it reports the upgrade and no missing token
    assert!(!members[&2].node.no_github_login());
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_released_voter_starts_a_cluster_that_no_node_initialized() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    // No node may lead at the first start, so none initializes and there is no membership
    let (voters, members) = held_voter_and_witnesses(&dirs, None).await;
    time::sleep(Duration::from_secs(1)).await;
    assert!(members.values().all(|m| !m.node.is_leader()));

    release(&members[&2].node, voters).await;
    assert_eq!(leader_of(&members).await, 2);
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[test]
fn a_node_reports_itself_as_a_witness_while_it_is_held() {
    let v = Versions::new(Some(NEW));
    // Without a hold the config decides
    assert!(!v.reports_witness(false));
    assert!(v.reports_witness(true));
    assert!(!v.no_github_login());

    v.hold_for_login();
    assert!(v.reports_witness(false));
    assert!(v.no_github_login());

    // It started as a witness for the hold, and is none once the token is there
    v.login_found();
    assert!(!v.reports_witness(true));
    assert!(!v.no_github_login());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_restarts_as_a_witness_gives_up_the_lead() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        // Nodes 1 and 2 may lead, node 3 is a witness
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            id != 3,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }
    let first = leader_of(&members).await;
    assert_ne!(first, 3);
    let other = if first == 1 { 2 } else { 1 };

    // Back in less time than the others wait before an election, as a service restart is
    members.remove(&first).unwrap().node.stop().await;
    let again = start_member(
        dirs[usize::try_from(first - 1).unwrap()].path(),
        first,
        &voters,
        "s3cret",
        false,
        // The stopped node released its port, so a restart binds it again
        rebind(&voters[&first]).await,
    )
    .await;
    members.insert(first, again);

    // It stored a vote that made it leader, and must not take the lead back from it
    assert!(
        !members[&first].node.is_leader(),
        "a witness leads after its restart"
    );
    let mut led = None;
    for _ in 0..120 {
        if members[&other].node.is_leader() {
            led = Some(other);
            break;
        }

        time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        led,
        Some(other),
        "the voter that may lead did not take over"
    );
    assert!(!members[&first].node.is_leader());
    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_restarts_and_may_lead_keeps_the_lead() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (voters, mut listeners) = voters(3).await;
    let mut members = BTreeMap::new();
    for id in 1..=3 {
        // Only node 1 may lead, so nobody takes over while it is down
        let m = start_member(
            dirs[usize::try_from(id - 1).unwrap()].path(),
            id,
            &voters,
            "s3cret",
            id == 1,
            listeners.remove(&id).unwrap(),
        )
        .await;
        members.insert(id, m);
    }
    assert_eq!(leader_of(&members).await, 1);

    members.remove(&1).unwrap().node.stop().await;
    let again = start_member(
        dirs[0].path(),
        1,
        &voters,
        "s3cret",
        true,
        rebind(&voters[&1]).await,
    )
    .await;

    // The stored vote is untouched for a node that may lead, so it is leader again at once
    assert!(again.node.is_leader(), "a restarted leader lost the lead");
    members.insert(1, again);
    let id = members[&1]
        .store
        .create(&new_task("after", ""))
        .await
        .unwrap();
    assert_eq!(wait_for_task(&members[&2].store, id).await.title, "after");
    for (_, m) in members {
        m.node.stop().await;
    }
}

fn is_dep_write(cmd: &Command) -> bool {
    match cmd {
        Command::DepBlockClaim { .. }
        | Command::DepReplace { .. }
        | Command::DepLinkKnown { .. } => true,
        Command::KvSet { key, .. } => {
            key.starts_with("dep_synced_at:")
                || key.starts_with("dep_blocker:")
                || key.starts_with("dep_blocker_read_at:")
        }
        _ => false,
    }
}

fn dep_write_count(store: &TaskStore) -> usize {
    store
        .recorded_writes()
        .iter()
        .filter(|cmd| is_dep_write(cmd))
        .count()
}

#[tokio::test]
async fn a_task_with_an_open_dependency_stays_held_until_the_blocker_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    let waiter = store.create(&new_task("waiter", "")).await.unwrap();
    store
        .replace_dependencies(
            waiter,
            slice::from_ref(&NewDependency {
                repo: "owner/repo".into(),
                number: 1,
                source: DepSource::Github,
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        store.block_claim_if_waiting(waiter).await.unwrap(),
        Some(vec!["#1".to_string()])
    );
    assert_eq!(store.get(waiter).await.unwrap().status, TaskStatus::Waiting);

    store
        .save_blocker_snapshot(
            "owner/repo",
            1,
            &BlockerSnapshot::observe(
                "closed",
                Some("completed"),
                Some(&ObservedPullRequest {
                    merged: true,
                    base_is_default: true,
                    approved: true,
                    closed_unmerged: false,
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(store.block_claim_if_waiting(waiter).await.unwrap(), None);
    assert_eq!(store.get(waiter).await.unwrap().status, TaskStatus::New);
    raft.stop().await;
}

#[tokio::test]
async fn claim_check_on_a_task_with_no_dependency_proposes_no_write() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    let id = store.create(&new_task("ready", "")).await.unwrap();
    let before = log_len(dir.path()).await;
    store.clear_recorded_writes();
    assert_eq!(store.block_claim_if_waiting(id).await.unwrap(), None);
    assert_eq!(log_len(dir.path()).await, before);
    assert_eq!(dep_write_count(&store), 0);
    raft.stop().await;
}

#[tokio::test]
async fn unchanged_dependency_set_is_not_written_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    let id = store.create(&new_task("waiter", "")).await.unwrap();
    let rows = [NewDependency {
        repo: "owner/repo".into(),
        number: 7,
        source: DepSource::Cli,
    }];
    store.replace_dependencies(id, &rows).await.unwrap();
    let before = log_len(dir.path()).await;
    store.clear_recorded_writes();
    store.replace_dependencies(id, &rows).await.unwrap();
    assert_eq!(log_len(dir.path()).await, before);
    assert_eq!(dep_write_count(&store), 0);
    raft.stop().await;
}

#[tokio::test]
async fn a_changed_dependency_set_is_written_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    let id = store.create(&new_task("waiter", "")).await.unwrap();
    store
        .replace_dependencies(
            id,
            slice::from_ref(&NewDependency {
                repo: "owner/repo".into(),
                number: 1,
                source: DepSource::Cli,
            }),
        )
        .await
        .unwrap();
    let before = log_len(dir.path()).await;
    store.clear_recorded_writes();
    let changed = [NewDependency {
        repo: "owner/repo".into(),
        number: 2,
        source: DepSource::Cli,
    }];
    store.replace_dependencies(id, &changed).await.unwrap();
    assert_eq!(log_len(dir.path()).await, before + 1);
    assert_eq!(dep_write_count(&store), 1);
    store.clear_recorded_writes();
    store.replace_dependencies(id, &changed).await.unwrap();
    assert_eq!(log_len(dir.path()).await, before + 1);
    assert_eq!(dep_write_count(&store), 0);
    raft.stop().await;
}

#[tokio::test]
async fn two_idle_ticks_propose_no_dependency_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let raft = start_single(&store, &dir.path().join("raft.db"))
        .await
        .unwrap();
    let waiter = store.create(&new_task("waiter", "")).await.unwrap();
    let rows = [NewDependency {
        repo: "owner/repo".into(),
        number: 99,
        source: DepSource::Cli,
    }];
    store.replace_dependencies(waiter, &rows).await.unwrap();
    store
        .update_status(waiter, TaskStatus::Waiting)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp().to_string();
    store
        .kv_set(&format!("dep_synced_at:{waiter}"), &now)
        .await
        .unwrap();
    store
        .kv_set("dep_blocker_read_at:owner/repo#99", &now)
        .await
        .unwrap();
    store.remember_dep_sync(waiter, chrono::Utc::now().timestamp());

    let backend = NoopBackend;
    store.clear_recorded_writes();
    let before = log_len(dir.path()).await;
    reconcile_dependencies(&backend, &store, None)
        .await
        .unwrap();
    store.block_claim_if_waiting(waiter).await.unwrap();
    store.replace_dependencies(waiter, &rows).await.unwrap();
    let after_first = log_len(dir.path()).await;
    let first_deps = dep_write_count(&store);

    store.clear_recorded_writes();
    reconcile_dependencies(&backend, &store, None)
        .await
        .unwrap();
    store.block_claim_if_waiting(waiter).await.unwrap();
    store.replace_dependencies(waiter, &rows).await.unwrap();
    let after_second = log_len(dir.path()).await;
    assert_eq!(
        first_deps, 0,
        "an idle pass over unchanged dependencies proposes no dependency write"
    );
    assert_eq!(after_first, before);
    assert_eq!(dep_write_count(&store), 0);
    assert_eq!(after_second, after_first);
    raft.stop().await;
}
