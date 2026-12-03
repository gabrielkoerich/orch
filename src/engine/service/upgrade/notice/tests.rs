use std::sync::Mutex;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Receiver;

use super::*;
use crate::channels::IncomingMessage;
use crate::store::cluster::Answered;

const OLD: Version = Version(0, 119, 0);
const NEW: Version = Version(0, 120, 1);

/// Keeps the bodies it was asked to send, and sends nothing
#[derive(Default)]
struct Fake {
    sent: Mutex<Vec<String>>,
}

#[async_trait]
impl Channel for Fake {
    fn name(&self) -> &'static str {
        "telegram"
    }

    async fn start(&self) -> anyhow::Result<Receiver<IncomingMessage>> {
        Ok(mpsc::channel(1).1)
    }

    async fn send(&self, msg: &OutgoingMessage) -> anyhow::Result<()> {
        self.sent.lock().unwrap().push(msg.body.clone());
        Ok(())
    }

    async fn health_check(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stop(&self) {}
}

impl Fake {
    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }
}

fn member(id: NodeId, version: Version, needs: Option<Version>, answered: Answered) -> Member {
    Member {
        id,
        addr: format!("100.64.0.{id}:7420"),
        voter: true,
        leader: false,
        me: false,
        version: Some(version),
        needs_upgrade: needs,
        answered: Some(answered),
        problem: None,
        behind: None,
    }
}

fn leader() -> Member {
    Member {
        leader: true,
        me: true,
        ..member(1, NEW, None, Answered::default())
    }
}

fn brew(name: &str) -> Answered {
    Answered {
        auto_upgrade: true,
        name: name.into(),
        manual: Some("It was installed with Homebrew".into()),
        ..Answered::default()
    }
}

fn auto(name: &str) -> Answered {
    Answered {
        auto_upgrade: true,
        name: name.into(),
        ..Answered::default()
    }
}

#[test]
fn the_message_names_the_machine_both_versions_and_the_reason() {
    let members = [leader(), member(2, OLD, Some(NEW), brew("node-b"))];
    let w = waiting(&members);
    assert_eq!(w.len(), 1);
    assert_eq!(
        w[0].message(),
        "node-b runs 0.119.0 and needs 0.120.1. It was installed with Homebrew, so upgrade it by hand"
    );

    let off = member(
        3,
        OLD,
        Some(NEW),
        Answered {
            name: "node-c".into(),
            ..Answered::default()
        },
    );
    assert_eq!(
        waiting(&[off])[0].message(),
        "node-c runs 0.119.0 and needs 0.120.1. cluster.auto_upgrade is off on it, so upgrade it by hand"
    );
}

#[tokio::test]
async fn the_leader_sends_one_message_per_machine_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("orch.db");
    let fake = Fake::default();
    let channels: [&dyn Channel; 1] = [&fake];
    let members = vec![leader(), member(2, OLD, Some(NEW), brew("node-b"))];

    let store = TaskStore::open(&db).await.unwrap();
    assert_eq!(send(&store, &channels, &members).await, 1);
    assert_eq!(send(&store, &channels, &members).await, 0);
    drop(store);

    // What was sent is in the KV store, so a restart sends nothing
    let store = TaskStore::open(&db).await.unwrap();
    assert_eq!(send(&store, &channels, &members).await, 0);
    assert_eq!(fake.sent().len(), 1);

    let higher = Version(0, 121, 0);
    let members = vec![leader(), member(2, OLD, Some(higher), brew("node-b"))];
    assert_eq!(send(&store, &channels, &members).await, 1);
    assert_eq!(send(&store, &channels, &members).await, 0);
    let sent = fake.sent();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("needs 0.121.0"), "{}", sent[1]);
}

#[tokio::test]
async fn no_message_for_a_machine_that_upgrades_itself_or_is_current() {
    let store = TaskStore::open_memory().await.unwrap();
    let fake = Fake::default();
    let channels: [&dyn Channel; 1] = [&fake];
    let members = vec![
        leader(),
        member(2, OLD, Some(NEW), auto("node-b")),
        member(3, NEW, None, brew("node-c")),
    ];
    assert_eq!(send(&store, &channels, &members).await, 0);
    assert!(fake.sent().is_empty());
}

#[tokio::test]
async fn nothing_is_sent_or_kept_without_a_channel() {
    let store = TaskStore::open_memory().await.unwrap();
    let members = vec![leader(), member(2, OLD, Some(NEW), brew("node-b"))];
    assert_eq!(send(&store, &[], &members).await, 0);

    let fake = Fake::default();
    let channels: [&dyn Channel; 1] = [&fake];
    assert_eq!(send(&store, &channels, &members).await, 1);
}
