use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use super::*;
use crate::store::cluster::version::Version;
use crate::store::cluster::{
    Node, NodeConfig, NodeId, settled_leader, start_node_on, start_single,
};
use tokio::net::TcpListener;

/// Records every call that reaches GitHub
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<String>>,
    /// The issue's comments from any author
    comments: Mutex<Vec<Mention>>,
    /// The PR head GitHub has, a merge for another sha is refused
    head: String,
}

impl Recorder {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn push(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait]
impl TaskReader for Recorder {
    async fn get_task(&self, id: &ExternalId) -> anyhow::Result<ExternalTask> {
        anyhow::bail!("no task {}", id.0)
    }

    async fn list_by_status(&self, _status: Status) -> anyhow::Result<Vec<ExternalTask>> {
        Ok(vec![])
    }
}

#[async_trait]
impl TaskWriter for Recorder {
    async fn create_task(
        &self,
        title: &str,
        _b: &str,
        _l: &[String],
    ) -> anyhow::Result<ExternalId> {
        self.push(format!("create {title}"));
        Ok(ExternalId("9".into()))
    }

    async fn update_status(&self, id: &ExternalId, status: Status) -> anyhow::Result<()> {
        self.push(format!("status {} {}", id.0, status.as_str()));
        Ok(())
    }

    async fn set_labels(&self, id: &ExternalId, labels: &[String]) -> anyhow::Result<()> {
        self.push(format!("labels {} {}", id.0, labels.join(",")));
        Ok(())
    }

    async fn remove_label(&self, id: &ExternalId, label: &str) -> anyhow::Result<()> {
        self.push(format!("unlabel {} {label}", id.0));
        Ok(())
    }

    async fn get_sub_issues(&self, _id: &ExternalId) -> anyhow::Result<Vec<ExternalId>> {
        Ok(vec![])
    }
}

#[async_trait]
impl Conversation for Recorder {
    async fn post_comment(&self, id: &ExternalId, body: &str) -> anyhow::Result<()> {
        self.push(format!("comment {} {body}", id.0));
        Ok(())
    }

    async fn list_issue_comments(&self, _id: &ExternalId) -> anyhow::Result<Vec<Mention>> {
        Ok(self.comments.lock().unwrap().clone())
    }
}

#[async_trait]
impl MergeState for Recorder {}

#[async_trait]
impl Tracker for Recorder {
    fn name(&self) -> &'static str {
        "recorder"
    }

    async fn health_check(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Fake(Arc<Recorder>);

#[async_trait]
impl Targets for Fake {
    fn backend(&self, _repo: &str) -> anyhow::Result<Arc<dyn ExternalBackend>> {
        Ok(Arc::clone(&self.0) as Arc<dyn ExternalBackend>)
    }

    async fn merge(
        &self,
        _repo: &str,
        pr: u64,
        _delete_branch: bool,
        head_sha: &str,
    ) -> anyhow::Result<()> {
        self.0.push(format!("merge {pr} {head_sha}"));
        anyhow::ensure!(
            head_sha == self.0.head,
            "GitHub PR merge failed (409 Conflict): Head branch was modified"
        );
        Ok(())
    }

    async fn comment_bodies(&self, _repo: &str, _issue: u64) -> anyhow::Result<Vec<String>> {
        let comments = self.0.comments.lock().unwrap();
        Ok(comments.iter().map(|c| c.body.clone()).collect())
    }
}

fn status(issue: &str, status: Status) -> Entry {
    Entry {
        repo: "o/r".into(),
        op: Op::Status {
            issue: issue.into(),
            status,
        },
    }
}

async fn put(store: &TaskStore, key: &str, entry: &Entry) {
    store
        .kv_set(key, &serde_json::to_string(entry).unwrap())
        .await
        .unwrap();
}

async fn pending(store: &TaskStore) -> Vec<String> {
    store
        .kv_list_prefix(PREFIX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect()
}

async fn single(dir: &Path) -> (TaskStore, Node) {
    let store = TaskStore::open_single(&dir.join("orch.db")).await.unwrap();
    let node = start_single(&store, &dir.join("raft.db")).await.unwrap();
    (store, node)
}

struct Member {
    store: TaskStore,
    node: Node,
}

async fn three_voters(dirs: &[tempfile::TempDir]) -> BTreeMap<NodeId, Member> {
    let mut addrs = BTreeMap::new();
    let mut listeners = BTreeMap::new();
    for id in 1..=3 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.insert(id, listener.local_addr().unwrap().to_string());
        listeners.insert(id, listener);
    }

    let mut members = BTreeMap::new();
    for (i, dir) in (1..=3).zip(dirs) {
        let store = TaskStore::open_single(&dir.path().join("orch.db"))
            .await
            .unwrap();
        let cfg = NodeConfig {
            name: format!("node{i}"),
            id: i,
            addr: addrs[&i].clone(),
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
            listeners.remove(&i).unwrap(),
        )
        .await
        .unwrap();
        members.insert(i, Member { store, node });
    }
    members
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

#[tokio::test]
async fn without_a_cluster_the_backend_gets_the_same_calls() {
    let store = TaskStore::open_memory().await.unwrap();
    let recorder = Arc::new(Recorder::default());
    let backend = wrap(
        Arc::clone(&recorder) as Arc<dyn ExternalBackend>,
        &store,
        "o/r",
    );
    backend
        .update_status(&ExternalId("7".into()), Status::Done)
        .await
        .unwrap();
    backend
        .post_comment(&ExternalId("7".into()), "hello")
        .await
        .unwrap();
    backend
        .remove_label(&ExternalId("7".into()), "x")
        .await
        .unwrap();
    assert_eq!(
        recorder.calls(),
        ["status 7 done", "comment 7 hello", "unlabel 7 x"]
    );
    assert!(pending(&store).await.is_empty());
}

#[tokio::test]
async fn a_leader_sends_the_write_once_and_removes_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let (store, node) = single(dir.path()).await;
    let recorder = Arc::new(Recorder::default());
    let backend = wrap(
        Arc::clone(&recorder) as Arc<dyn ExternalBackend>,
        &store,
        "o/r",
    );
    backend
        .update_status(&ExternalId("7".into()), Status::Done)
        .await
        .unwrap();
    backend
        .post_comment(&ExternalId("7".into()), "hello")
        .await
        .unwrap();
    let calls = recorder.calls();
    assert_eq!(calls[0], "status 7 done");
    assert!(calls[1].starts_with("comment 7 hello\n\n<!-- orch-outbox:"));
    assert!(!security::has_leaks(&calls[1]));
    assert!(pending(&store).await.is_empty());
    assert_eq!(retry_pending(&store, &Fake(recorder)).await.unwrap(), 0);
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_lost_the_majority_writes_nothing() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut members = three_voters(&dirs).await;
    let leader = leader_of(&members).await;
    let others: Vec<NodeId> = members
        .keys()
        .filter(|id| **id != leader)
        .copied()
        .collect();
    for id in others {
        members.remove(&id).unwrap().node.stop().await;
    }

    let m = members.remove(&leader).unwrap();
    let recorder = Arc::new(Recorder::default());
    let backend = wrap(
        Arc::clone(&recorder) as Arc<dyn ExternalBackend>,
        &m.store,
        "o/r",
    );
    let err = backend
        .update_status(&ExternalId("7".into()), Status::Done)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<Fenced>().is_some(), "{err:#}");
    assert!(
        backend
            .create_task("t", "b", &[])
            .await
            .unwrap_err()
            .downcast_ref::<Fenced>()
            .is_some()
    );
    assert!(recorder.calls().is_empty());
    m.node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follower_that_cannot_record_the_row_reports_it_fenced() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut members = three_voters(&dirs).await;
    let leader = leader_of(&members).await;
    let follower = *members.keys().find(|id| **id != leader).unwrap();
    let others: Vec<NodeId> = members
        .keys()
        .filter(|id| **id != follower)
        .copied()
        .collect();
    for id in others {
        members.remove(&id).unwrap().node.stop().await;
    }

    let m = members.remove(&follower).unwrap();
    let recorder = Arc::new(Recorder::default());
    let backend = wrap(
        Arc::clone(&recorder) as Arc<dyn ExternalBackend>,
        &m.store,
        "o/r",
    );
    let err = backend
        .update_status(&ExternalId("7".into()), Status::Done)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<Fenced>().is_some(), "{err:#}");
    assert!(recorder.calls().is_empty());
    m.node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_row_survives_a_leader_change_and_runs_once() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut members = three_voters(&dirs).await;
    let first = leader_of(&members).await;
    // The leader recorded the write and stopped before it sent it
    let key = new_key();
    put(&members[&first].store, &key, &status("7", Status::Done)).await;
    for m in members.values() {
        for _ in 0..200 {
            if m.store.kv_get(&key).await.unwrap().is_some() {
                break;
            }

            time::sleep(Duration::from_millis(25)).await;
        }
    }

    members.remove(&first).unwrap().node.stop().await;
    let second = leader_of(&members).await;
    assert_ne!(first, second);
    let recorder = Arc::new(Recorder::default());
    let targets = Fake(Arc::clone(&recorder));
    let store = &members[&second].store;
    assert_eq!(retry_pending(store, &targets).await.unwrap(), 1);
    assert_eq!(retry_pending(store, &targets).await.unwrap(), 0);
    assert_eq!(recorder.calls(), ["status 7 done"]);
    assert!(pending(store).await.is_empty());
    // A follower never sends
    for m in members.values() {
        assert_eq!(retry_pending(&m.store, &targets).await.unwrap(), 0);
    }

    for (_, m) in members {
        m.node.stop().await;
    }
}

#[tokio::test]
async fn a_comment_posted_before_the_crash_is_not_posted_again() {
    let dir = tempfile::tempdir().unwrap();
    let (store, node) = single(dir.path()).await;
    let posted = new_key();
    let posted_marker = marker(&posted);
    let lost = new_key();
    let lost_marker = marker(&lost);
    let comment = |marker: &str| Entry {
        repo: "o/r".into(),
        op: Op::Comment {
            issue: "7".into(),
            body: format!("done\n\n{marker}"),
            marker: marker.to_string(),
        },
    };
    put(&store, &posted, &comment(&posted_marker)).await;
    put(&store, &lost, &comment(&lost_marker)).await;
    let recorder = Arc::new(Recorder::default());
    recorder.comments.lock().unwrap().push(Mention {
        id: "1".into(),
        body: format!("done\n\n{posted_marker}"),
        author: "bot".into(),
        created_at: String::new(),
        issue_url: None,
    });
    let targets = Fake(Arc::clone(&recorder));
    assert_eq!(retry_pending(&store, &targets).await.unwrap(), 2);
    assert_eq!(
        recorder.calls(),
        [format!("comment 7 done\n\n{lost_marker}")]
    );
    assert!(pending(&store).await.is_empty());
    node.stop().await;
}

#[tokio::test]
async fn a_merge_with_a_stale_head_is_refused_and_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (store, node) = single(dir.path()).await;
    let stale = "a".repeat(40);
    let entry = Entry {
        repo: "o/r".into(),
        op: Op::Merge {
            pr: 5,
            head_sha: stale.clone(),
            delete_branch: true,
        },
    };
    put(&store, &new_key(), &entry).await;
    let recorder = Arc::new(Recorder {
        head: "b".repeat(40),
        ..Recorder::default()
    });
    let targets = Fake(Arc::clone(&recorder));
    assert_eq!(retry_pending(&store, &targets).await.unwrap(), 0);
    assert_eq!(retry_pending(&store, &targets).await.unwrap(), 0);
    assert_eq!(recorder.calls(), [format!("merge 5 {stale}")]);
    assert!(pending(&store).await.is_empty());
    node.stop().await;
}

#[tokio::test]
async fn a_later_status_replaces_an_earlier_pending_one() {
    let dir = tempfile::tempdir().unwrap();
    let (store, node) = single(dir.path()).await;
    put(&store, &new_key(), &status("7", Status::InProgress)).await;
    put(&store, &new_key(), &status("8", Status::Blocked)).await;
    put(&store, &new_key(), &status("7", Status::Done)).await;
    let recorder = Arc::new(Recorder::default());
    assert_eq!(
        retry_pending(&store, &Fake(Arc::clone(&recorder)))
            .await
            .unwrap(),
        2
    );
    assert_eq!(recorder.calls(), ["status 8 blocked", "status 7 done"]);
    assert!(pending(&store).await.is_empty());
    node.stop().await;
}

#[tokio::test]
async fn a_sent_status_drops_an_older_pending_one() {
    let dir = tempfile::tempdir().unwrap();
    let (store, node) = single(dir.path()).await;
    put(&store, &new_key(), &status("7", Status::InProgress)).await;
    put(&store, &new_key(), &status("8", Status::Blocked)).await;
    let recorder = Arc::new(Recorder::default());
    let backend = wrap(
        Arc::clone(&recorder) as Arc<dyn ExternalBackend>,
        &store,
        "o/r",
    );
    backend
        .update_status(&ExternalId("7".into()), Status::Done)
        .await
        .unwrap();
    assert_eq!(pending(&store).await.len(), 1);
    recorder.calls.lock().unwrap().clear();
    assert_eq!(
        retry_pending(&store, &Fake(Arc::clone(&recorder)))
            .await
            .unwrap(),
        1
    );
    assert_eq!(recorder.calls(), ["status 8 blocked"]);
    node.stop().await;
}
