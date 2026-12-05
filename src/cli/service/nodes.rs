use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::iter;

use chrono::{DateTime, Utc};

use crate::cli;
use crate::store::cluster;
use crate::store::cluster::health::Failure;
use crate::store::cluster::registry::{self, Entry};
use crate::store::cluster::version::WaitReport;
use crate::store::cluster::{NodeId, discovery, local};
use crate::store::{Task, TaskStatus};

/// A voter that is set up to lead and has no token votes and never leads
const NO_GITHUB_LOGIN: &str = "witness: no GitHub auth token";

/// The cluster's members as this machine's service sees them
pub async fn run() -> anyhow::Result<()> {
    if !cluster::enabled() {
        println!("orch runs on this machine only: the config has no cluster section");
        return Ok(());
    }

    let Some(endpoint) = local::daemon_endpoint().await else {
        anyhow::bail!("the orch service is not running");
    };
    let members = local::fetch_nodes(&endpoint).await?;
    let leader = leader_state(&members);
    let tailnet = discovery::status().await.ok();
    let name_of = |addr: &str| {
        let ip = addr.split(':').next().unwrap_or_default();
        tailnet
            .as_ref()
            .and_then(|t| {
                iter::once(&t.me)
                    .chain(&t.peers)
                    .find(|h| h.ip == ip)
                    .map(|h| (h.name.clone(), h.online))
            })
            .unwrap_or_else(|| (ip.to_string(), true))
    };
    println!(
        "{:<20} {:<22} {:<8} {:<10} STATE",
        "NODE", "ADDRESS", "ROLE", "VERSION"
    );
    let names: HashMap<NodeId, String> =
        members.iter().map(|m| (m.id, name_of(&m.addr).0)).collect();
    let me_id = members.iter().find(|m| m.me).map(|m| m.id);
    for m in members {
        let (name, online) = name_of(&m.addr);
        let role = if m.voter { "voter" } else { "learner" };
        let version = m.version.map_or_else(|| "-".to_string(), |v| v.to_string());
        let mut state = Vec::new();
        let needs = m.needs_upgrade.map(|v| format!("needs upgrade to {v}"));
        if let Some(needs) = &needs {
            state.push(needs.as_str());
        }
        if m.leader {
            state.push(if m.me { leader.as_str() } else { "leader" });
        }
        if m.me {
            state.push("this machine");
        }
        if !online {
            state.push("offline");
        }
        if m.answered.as_ref().is_some_and(|a| a.no_github_login) {
            state.push(NO_GITHUB_LOGIN);
        }
        let waits = m
            .answered
            .as_ref()
            .and_then(|a| a.upgrade_wait.as_ref())
            .map(|w| waits_text(w, &names));
        if let Some(waits) = &waits {
            state.push(waits.as_str());
        }
        let failed = m
            .answered
            .and_then(|a| a.upgrade_error)
            .map(|e| format!("upgrade failed: {e}"));
        if let Some(failed) = &failed {
            state.push(failed.as_str());
        }
        let problem = m.problem.as_ref().map(problem_text);
        if let Some(problem) = &problem {
            state.push(problem.as_str());
        }
        let behind = m.behind.and_then(behind_text);
        if let Some(behind) = &behind {
            state.push(behind.as_str());
        }
        println!(
            "{name:<20} {:<22} {role:<8} {version:<10} {}",
            m.addr,
            state.join(", ")
        );
    }

    let store = cli::init_store().await?;
    let entries = registry::read(&store).await?;
    let mut running = store
        .list_all_by_status_global(TaskStatus::InProgress)
        .await?;
    running.extend(
        store
            .list_all_by_status_global(TaskStatus::InReview)
            .await?,
    );
    let me = me_id.and_then(|id| {
        entries
            .iter()
            .find(|e| discovery::node_id(&e.node) == id)
            .map(|e| e.node.as_str())
    });
    print!("\n{}", hosting(&entries, &running, me, Utc::now()));
    Ok(())
}

/// `leader`, or `leader, no majority (1 of 3 voters answer)` when too few voters take its entries
fn leader_state(members: &[cluster::Member]) -> String {
    match cluster::quorum_of(members) {
        Some(q) if !q.holds() => format!(
            "leader, no majority ({} of {} voters answer)",
            q.ready, q.voters
        ),
        _ => "leader".to_string(),
    }
}

/// Why a machine that is behind the leader has not upgraded, with the other machine by name
fn waits_text(wait: &WaitReport, names: &HashMap<NodeId, String>) -> String {
    let node = wait.node.map_or_else(
        || "a machine".to_string(),
        |id| {
            names
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("node {id}"))
        },
    );
    let why = match wait.kind.as_str() {
        "no_leader" => "it knows no leader".into(),
        "voter_unreachable" => format!("{node} does not answer it"),
        "behind" => format!("{node} upgrades first"),
        "backoff" => "it retries after a failed upgrade".into(),
        "sessions" => match wait.count {
            Some(1) => "1 session runs on it".into(),
            Some(n) => format!("{n} sessions run on it"),
            None => "sessions run on it".into(),
        },
        // A reason from a newer orch than this one
        other => other.replace('_', " "),
    };
    format!("waits: {why}")
}

/// None for a peer that has every entry, so a healthy cluster prints nothing more
fn behind_text(entries: u64) -> Option<String> {
    match entries {
        0 => None,
        1 => Some("1 entry behind".into()),
        n => Some(format!("{n} entries behind")),
    }
}

/// Why a peer does not take the leader's entries, in the words `orch nodes` uses
fn problem_text(failure: &Failure) -> String {
    match failure {
        Failure::Rejects { status } => format!("rejects entries ({status})"),
        other => format!("unreachable, {other}"),
    }
}

/// One line for `orch service status` when this machine leads a cluster without a majority
pub async fn print_majority() {
    if !cluster::enabled() {
        return;
    }

    let Some(endpoint) = local::daemon_endpoint().await else {
        return;
    };
    let Ok(members) = local::fetch_nodes(&endpoint).await else {
        return;
    };
    if let Some(q) = cluster::quorum_of(&members) {
        let state = leader_state(&members);
        println!("cluster: this machine is the {state}, {q}");
    }
}

/**
 * What each node hosts and runs, from the registry. A project only one node hosts has no failover,
 * so it is marked with `*`. A running task shows as `repo#id status`
 **/
fn hosting(entries: &[Entry], running: &[Task], me: Option<&str>, now: DateTime<Utc>) -> String {
    let hosts = registry::hosts_by_project(entries);
    let mut by_node: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for task in running {
        if let Some(node) = task.owner_node.as_deref() {
            let id = task
                .external_id
                .clone()
                .unwrap_or_else(|| format!("internal:{}", task.id));
            by_node.entry(node).or_default().insert(format!(
                "{}#{id} {}",
                task.repo,
                task.status.as_str()
            ));
        }
    }

    let mut out = format!("{:<20} {:<8} {:<8} PROJECTS\n", "NODE", "STATE", "RUNNING");
    for e in entries {
        let state = if e.witness {
            "witness"
        } else if e.reachable(me.unwrap_or(""), now) {
            "online"
        } else {
            "offline"
        };
        let tasks = by_node.get(e.node.as_str());
        let slots = tasks.map_or(0, BTreeSet::len);
        let projects: Vec<String> = e
            .projects
            .iter()
            .map(|p| {
                let only = hosts.get(p).is_some_and(|h| h.len() == 1);
                if only { format!("{p}*") } else { p.clone() }
            })
            .collect();
        let _ = writeln!(
            out,
            "{:<20} {state:<8} {slots:<8} {}",
            e.node,
            projects.join(", ")
        );
        for task in tasks.into_iter().flatten() {
            let _ = writeln!(out, "  {task}");
        }
    }

    if hosts.values().any(|h| h.len() == 1) {
        out.push_str("* hosted on one node only, no failover\n");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TaskStore;

    fn entry(node: &str, projects: &[&str], seen: DateTime<Utc>) -> Entry {
        Entry {
            node: node.into(),
            projects: projects.iter().map(ToString::to_string).collect(),
            agents: vec!["claude".into()],
            max_parallel: 2,
            version: None,
            witness: false,
            seen: seen.to_rfc3339(),
        }
    }

    fn member(id: u64, leader: bool, me: bool, problem: Option<Failure>) -> cluster::Member {
        cluster::Member {
            id,
            addr: format!("10.0.0.{id}:7400"),
            voter: true,
            leader,
            me,
            version: None,
            needs_upgrade: None,
            answered: None,
            problem,
            behind: None,
        }
    }

    #[test]
    fn a_leader_without_a_majority_says_so_and_names_each_reason() {
        let members = [
            member(1, true, true, None),
            member(2, false, false, Some(Failure::Timeout)),
            member(3, false, false, Some(Failure::Rejects { status: 422 })),
        ];
        assert_eq!(
            leader_state(&members),
            "leader, no majority (1 of 3 voters answer)"
        );
        assert_eq!(
            problem_text(&Failure::Rejects { status: 422 }),
            "rejects entries (422)"
        );
        assert_eq!(
            problem_text(&Failure::Timeout),
            "unreachable, does not answer"
        );

        let held = [
            member(1, true, true, None),
            member(2, false, false, None),
            member(3, false, false, Some(Failure::Timeout)),
        ];
        assert_eq!(leader_state(&held), "leader", "the majority holds");
    }

    #[tokio::test]
    async fn marks_projects_one_node_hosts_and_lists_running_tasks() {
        let now = Utc::now();
        let entries = [
            entry("a", &["o/shared", "o/only-a"], now),
            entry("b", &["o/shared"], now - chrono::Duration::minutes(10)),
        ];
        let store = TaskStore::open_memory().await.unwrap();
        let id = store
            .create_internal("o/shared", "t", "", "manual", "", None)
            .await
            .unwrap();
        store
            .update_status_and_fields(
                id,
                TaskStatus::InProgress,
                &[("owner_node", serde_json::json!("a"))],
            )
            .await
            .unwrap();
        let task = store.get(id).await.unwrap();

        let out = hosting(&entries, &[task], None, now);
        assert!(out.contains("o/shared, o/only-a*"), "{out}");
        assert!(
            out.contains(&format!("  o/shared#internal:{id} in_progress")),
            "{out}"
        );
        assert!(out.contains("online   1 "), "{out}");
        assert!(out.contains("offline  0 "), "{out}");
        assert!(out.contains("* hosted on one node only"), "{out}");

        let stale = [entry("a", &["o/r"], now - chrono::Duration::minutes(10))];
        let as_self = hosting(&stale, &[], Some("a"), now);
        assert!(as_self.contains("online"), "{as_self}");
        let as_peer = hosting(&stale, &[], None, now);
        assert!(as_peer.contains("offline"), "{as_peer}");
    }

    #[test]
    fn a_peer_in_sync_prints_nothing_and_a_late_one_its_count() {
        assert_eq!(behind_text(0), None);
        assert_eq!(behind_text(1).as_deref(), Some("1 entry behind"));
        assert_eq!(behind_text(240).as_deref(), Some("240 entries behind"));
    }

    #[test]
    fn a_waiting_machine_names_its_reason_and_the_other_machine() {
        let names: HashMap<NodeId, String> = [(7, "node-c".to_string())].into();
        let wait = |kind: &str, node, count| WaitReport {
            kind: kind.into(),
            node,
            count,
        };

        assert_eq!(
            waits_text(&wait("voter_unreachable", Some(7), None), &names),
            "waits: node-c does not answer it"
        );
        assert_eq!(
            waits_text(&wait("behind", Some(7), None), &names),
            "waits: node-c upgrades first"
        );
        assert_eq!(
            waits_text(&wait("sessions", None, Some(1)), &names),
            "waits: 1 session runs on it"
        );
        assert_eq!(
            waits_text(&wait("sessions", None, Some(3)), &names),
            "waits: 3 sessions run on it"
        );
        assert_eq!(
            waits_text(&wait("no_leader", None, None), &names),
            "waits: it knows no leader"
        );
        // A node this machine does not list, and a reason from a newer orch
        assert_eq!(
            waits_text(&wait("voter_unreachable", Some(9), None), &names),
            "waits: node 9 does not answer it"
        );
        assert_eq!(
            waits_text(&wait("disk_full", None, None), &names),
            "waits: disk full"
        );
    }
}
