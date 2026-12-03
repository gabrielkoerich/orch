//! The leader tells the operator on the channels about a machine that waits for a manual upgrade,
//! once per machine and version

use crate::channels::{Channel, ChannelRegistry, OutgoingMessage};
use crate::store::TaskStore;
use crate::store::cluster;
use crate::store::cluster::version::Version;
use crate::store::cluster::{Member, NodeId};

/// The channels the other service notifications go to
const CHANNELS: [&str; 3] = ["telegram", "discord", "slack"];

/// A machine in needs upgrade that will not upgrade itself
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub id: NodeId,
    pub name: String,
    pub runs: Option<Version>,
    pub needs: Version,
    pub why: String,
}

impl Waiting {
    pub(crate) fn message(&self) -> String {
        let runs = self
            .runs
            .map(|v| format!(" runs {v} and"))
            .unwrap_or_default();
        format!(
            "{}{runs} needs {}. {}, so upgrade it by hand",
            self.name, self.needs, self.why
        )
    }

    fn key(&self) -> String {
        format!("cluster:upgrade_notice:{}", self.id)
    }
}

/// The members in needs upgrade that wait for the operator. The leader is never one of them
pub(crate) fn waiting(members: &[Member]) -> Vec<Waiting> {
    members
        .iter()
        .filter(|m| !m.leader)
        .filter_map(|m| {
            let needs = m.needs_upgrade?;
            let a = m.answered.as_ref()?;
            let why = if a.auto_upgrade {
                a.manual.clone()?
            } else {
                "cluster.auto_upgrade is off on it".to_string()
            };
            let name = if a.name.is_empty() {
                m.addr.clone()
            } else {
                a.name.clone()
            };
            Some(Waiting {
                id: m.id,
                name,
                runs: m.version,
                needs,
                why,
            })
        })
        .collect()
}

/// Send one message per machine and version. The sent version is kept in the KV store, so a
/// restart or a new leader does not send it again. Returns the number of messages sent
pub(crate) async fn send(
    store: &TaskStore,
    channels: &[&dyn Channel],
    members: &[Member],
) -> usize {
    let channels: Vec<&dyn Channel> = channels
        .iter()
        .copied()
        .filter(|c| CHANNELS.contains(&c.name()))
        .collect();
    if channels.is_empty() {
        return 0;
    }

    let mut sent = 0;
    for w in waiting(members) {
        let key = w.key();
        let last: Option<Version> = store
            .kv_get(&key)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok());
        if last.is_some_and(|l| l >= w.needs) {
            continue;
        }

        let msg = OutgoingMessage {
            thread_id: "cluster_upgrade".to_string(),
            body: w.message(),
            reply_to: None,
            metadata: serde_json::Value::Null,
            topic_id: None,
        };
        let mut delivered = false;
        for c in &channels {
            match c.send(&msg).await {
                Ok(()) => delivered = true,
                Err(e) => tracing::warn!(
                    channel = c.name(),
                    ?e,
                    "failed to send the manual upgrade notice"
                ),
            }
        }
        // Nothing reached the operator, so the next check tries again
        if !delivered {
            continue;
        }

        sent += 1;
        if let Err(e) = store.kv_set(&key, &w.needs.to_string()).await {
            tracing::warn!(key, ?e, "failed to record the manual upgrade notice");
        }
    }
    sent
}

/// On the leader, ask the members for their versions and tell the operator about each one that
/// waits for a manual upgrade
pub(crate) async fn notify(store: &TaskStore, channels: &ChannelRegistry) {
    let Some(node) = store.node() else {
        return;
    };
    if !node.is_leader() {
        return;
    }

    let channels: Vec<&dyn Channel> = channels.iter().collect();
    if channels.is_empty() {
        return;
    }

    let members = cluster::describe(node).await;
    send(store, &channels, &members).await;
}

#[cfg(test)]
mod tests;
