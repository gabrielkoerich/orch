//! The cluster as this machine's service sees it: each node, its role and state, its projects and
//! the tasks it runs. Peers answer the service's probe, the page never reaches them

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{App, Card, authorized, cards, internal, unauthorized};
use crate::store::Task;
use crate::store::cluster::registry::{self, Entry};
use crate::store::cluster::{self, Member, discovery};

#[derive(Serialize)]
struct Cluster {
    /// False with no `cluster` section, when orch runs on this machine only
    enabled: bool,
    /// Set when this machine leads: how many voters take its entries
    majority: Option<Majority>,
    nodes: Vec<NodeView>,
}

#[derive(Serialize)]
struct Majority {
    ready: usize,
    voters: usize,
    needed: usize,
    holds: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum NodeState {
    Leader,
    Online,
    Offline,
    NeedsUpgrade,
}

#[derive(Serialize)]
struct NodeView {
    name: String,
    addr: Option<String>,
    /// voter, learner or witness, or none for a node the registry knows and the membership does not
    role: Option<&'static str>,
    state: NodeState,
    me: bool,
    version: Option<String>,
    needs_upgrade: Option<String>,
    upgrade_error: Option<String>,
    /// Why the peer does not take this leader's entries
    problem: Option<String>,
    projects: Vec<String>,
    running: Vec<Card>,
}

/// One node before its running tasks become cards
#[derive(Debug)]
struct Row {
    name: String,
    addr: Option<String>,
    role: Option<&'static str>,
    state: NodeState,
    me: bool,
    version: Option<String>,
    needs_upgrade: Option<String>,
    upgrade_error: Option<String>,
    problem: Option<String>,
    projects: Vec<String>,
    running: Vec<Task>,
}

/**
 * Join the Raft members with the registry by node id, which a node's name gives. A peer that did
 * not answer the probe is offline, and so is a registry node with no member and an old heartbeat
 **/
fn rows(members: &[Member], entries: &[Entry], running: &[Task], now: DateTime<Utc>) -> Vec<Row> {
    let entry_of = |id: u64| entries.iter().find(|e| discovery::node_id(&e.node) == id);
    let tasks_of = |name: &str| -> Vec<Task> {
        running
            .iter()
            .filter(|t| t.owner_node.as_deref() == Some(name))
            .cloned()
            .collect()
    };
    let mut out: Vec<Row> = members
        .iter()
        .map(|m| {
            let entry = entry_of(m.id);
            let name = entry.map_or_else(|| m.addr.clone(), |e| e.node.clone());
            let online = m.me || m.answered.is_some();
            let state = if !online {
                NodeState::Offline
            } else if m.needs_upgrade.is_some() {
                NodeState::NeedsUpgrade
            } else if m.leader {
                NodeState::Leader
            } else {
                NodeState::Online
            };
            let role = if entry.is_some_and(|e| e.witness) {
                "witness"
            } else if m.voter {
                "voter"
            } else {
                "learner"
            };
            Row {
                running: tasks_of(&name),
                name,
                addr: Some(m.addr.clone()),
                role: Some(role),
                state,
                me: m.me,
                version: m
                    .version
                    .or_else(|| entry.and_then(|e| e.version))
                    .map(|v| v.to_string()),
                needs_upgrade: m.needs_upgrade.map(|v| v.to_string()),
                upgrade_error: m.answered.as_ref().and_then(|a| a.upgrade_error.clone()),
                problem: m.problem.as_ref().map(ToString::to_string),
                projects: entry.map(|e| e.projects.clone()).unwrap_or_default(),
            }
        })
        .collect();
    for e in entries {
        if members.iter().any(|m| m.id == discovery::node_id(&e.node)) {
            continue;
        }

        out.push(Row {
            name: e.node.clone(),
            addr: None,
            role: e.witness.then_some("witness"),
            state: if e.online_at(now) {
                NodeState::Online
            } else {
                NodeState::Offline
            },
            me: false,
            version: e.version.map(|v| v.to_string()),
            needs_upgrade: None,
            upgrade_error: None,
            problem: None,
            projects: e.projects.clone(),
            running: tasks_of(&e.node),
        });
    }

    out.sort_by(|a, b| b.me.cmp(&a.me).then_with(|| a.name.cmp(&b.name)));
    out
}

pub(super) async fn nodes(State(app): State<App>, headers: HeaderMap) -> Response {
    if !authorized(&app, &headers) {
        return unauthorized();
    }

    let Some(node) = app.store.node().filter(|n| !n.name().is_empty()) else {
        return Json(Cluster {
            enabled: false,
            majority: None,
            nodes: Vec::new(),
        })
        .into_response();
    };
    let members = cluster::describe(node).await;
    let majority = cluster::quorum_of(&members).map(|q| Majority {
        ready: q.ready,
        voters: q.voters,
        needed: q.needed(),
        holds: q.holds(),
    });
    let entries = match registry::read(&app.store).await {
        Ok(e) => e,
        Err(e) => return internal(&e),
    };
    let running = match app.store.list_running().await {
        Ok(t) => t,
        Err(e) => return internal(&e),
    };

    let mut nodes = Vec::new();
    for row in rows(&members, &entries, &running, Utc::now()) {
        nodes.push(NodeView {
            name: row.name,
            addr: row.addr,
            role: row.role,
            state: row.state,
            me: row.me,
            version: row.version,
            needs_upgrade: row.needs_upgrade,
            upgrade_error: row.upgrade_error,
            problem: row.problem,
            projects: row.projects,
            running: cards(&app.store, row.running).await,
        });
    }

    Json(Cluster {
        enabled: true,
        majority,
        nodes,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::cluster::Answered;
    use crate::store::cluster::version::Version;
    use crate::store::{TaskStatus, TaskStore};

    fn member(name: &str, leader: bool, me: bool, answered: bool) -> Member {
        Member {
            id: discovery::node_id(name),
            addr: format!("{name}:7400"),
            voter: true,
            leader,
            me,
            version: Some(Version::current()),
            needs_upgrade: None,
            answered: answered.then(Answered::default),
            problem: None,
            behind: None,
        }
    }

    fn entry(name: &str, projects: &[&str], seen: DateTime<Utc>) -> Entry {
        Entry {
            node: name.into(),
            projects: projects.iter().map(ToString::to_string).collect(),
            agents: vec!["claude".into()],
            max_parallel: 2,
            version: None,
            witness: false,
            seen: seen.to_rfc3339(),
        }
    }

    #[tokio::test]
    async fn rows_join_members_and_registry_with_states_and_running_tasks() {
        let now = Utc::now();
        let store = TaskStore::open_memory().await.unwrap();
        let id = store
            .create_internal("o/r", "t", "", "manual", "", None)
            .await
            .unwrap();
        store
            .update_status_and_fields(
                id,
                TaskStatus::InProgress,
                &[("owner_node", serde_json::json!("b"))],
            )
            .await
            .unwrap();
        let task = store.get(id).await.unwrap();
        let mut upgrading = member("c", false, false, true);
        upgrading.needs_upgrade = Some(Version::current());
        let members = [
            member("b", true, false, true),
            member("a", false, true, false),
            upgrading,
            member("d", false, false, false),
        ];
        let entries = [
            entry("a", &["o/r"], now),
            entry("b", &["o/r", "o/s"], now),
            entry("e", &["o/t"], now - chrono::Duration::minutes(10)),
        ];

        let rows = rows(&members, &entries, &[task], now);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c:7400", "d:7400", "e"]);
        let states: Vec<NodeState> = rows.iter().map(|r| r.state).collect();
        assert_eq!(
            states,
            [
                NodeState::Online,
                NodeState::Leader,
                NodeState::NeedsUpgrade,
                NodeState::Offline,
                NodeState::Offline,
            ]
        );
        assert_eq!(rows[1].projects, ["o/r", "o/s"]);
        assert_eq!(rows[1].running.len(), 1);
        assert!(rows[0].running.is_empty());
        assert_eq!(rows[4].role, None);
        assert_eq!(rows[4].addr, None);
    }
}
