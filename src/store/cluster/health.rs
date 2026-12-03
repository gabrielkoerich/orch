//! What the leader knows about each peer, how long it waits before the next try, the waiting message
//! it logs and the channel alert it sends. See "When the leader has no majority" in the cluster docs

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::iter;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::NodeId;

/// Why a peer did not take an RPC. The kinds stay coarse, so one peer's reason does not change from
/// one attempt to the next
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Failure {
    /// The request timed out
    Timeout,
    /// The connection failed
    Refused,
    /// The peer answered with an error status
    Rejects { status: u16 },
    /// The peer answered something orch could not read
    Unreadable,
}

impl Display for Failure {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("does not answer"),
            Self::Refused => f.write_str("refuses the connection"),
            Self::Rejects { status } => write!(f, "rejects entries ({status})"),
            Self::Unreadable => f.write_str("sends an answer orch cannot read"),
        }
    }
}

/// How many voters take entries, this node included
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quorum {
    pub ready: usize,
    pub voters: usize,
}

impl Quorum {
    pub fn needed(self) -> usize {
        self.voters / 2 + 1
    }

    pub fn holds(self) -> bool {
        self.ready >= self.needed()
    }
}

impl Display for Quorum {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} of {} voters ready, {} needed",
            self.ready,
            self.voters,
            self.needed()
        )
    }
}

/// The wait before the next RPC to a peer that failed, doubled after each failure up to `cap`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waits {
    /// After a timeout or a failed connection
    pub unreachable: Duration,
    /// After an error status, which does not change on a retry by itself
    pub rejected: Duration,
    pub cap: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            unreachable: Duration::from_secs(1),
            rejected: Duration::from_secs(5),
            cap: Duration::from_secs(30),
        }
    }
}

impl Waits {
    /// The waits after `failure`, one per retry. openraft drops them after a success
    pub fn after(
        self,
        failure: Option<&Failure>,
    ) -> impl Iterator<Item = Duration> + Send + 'static {
        let first = match failure {
            Some(Failure::Rejects { .. }) => self.rejected,
            _ => self.unreachable,
        }
        .min(self.cap);
        let cap = self.cap;
        iter::successors(Some(first), move |w| Some(w.saturating_mul(2).min(cap)))
    }
}

/// The timers of a cluster node. Tests shorten them
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub waits: Waits,
    /// A store write that has not committed by then fails, so the tick loop never hangs on one
    pub write_timeout: Duration,
    /// How often the node checks its peers for the log and the alert
    pub watch_every: Duration,
    /// How often the waiting message repeats while nothing changes
    pub reminder: Duration,
    /// How long the majority must be lost before the channels hear about it
    pub alert_grace: Duration,
    /// The shortest time between two channel messages about the same state
    pub alert_repeat: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            waits: Waits::default(),
            write_timeout: Duration::from_secs(10),
            watch_every: Duration::from_secs(1),
            reminder: Duration::from_secs(600),
            alert_grace: Duration::from_secs(60),
            alert_repeat: Duration::from_secs(1800),
        }
    }
}

/// The last result of the entries sent to each peer, and the quorum the leader last saw
#[derive(Debug, Default)]
pub struct Health {
    failures: Mutex<BTreeMap<NodeId, Failure>>,
    quorum: Mutex<Option<Quorum>>,
    /// When the leader last went from a majority to none
    lost_since: Mutex<Option<Instant>>,
}

impl Health {
    /// Record the result of an append or a snapshot sent to `peer`. None is a success
    pub fn record(&self, peer: NodeId, failure: Option<Failure>) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        match failure {
            Some(f) => failures.insert(peer, f),
            None => failures.remove(&peer),
        };
    }

    pub fn failures(&self) -> BTreeMap<NodeId, Failure> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The quorum while this node leads, None otherwise
    pub fn quorum(&self) -> Option<Quorum> {
        *self.quorum.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_quorum(&self, quorum: Option<Quorum>, now: Instant) {
        let mut since = self
            .lost_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match quorum {
            Some(q) if !q.holds() => {
                since.get_or_insert(now);
            }
            _ => *since = None,
        }
        *self.quorum.lock().unwrap_or_else(PoisonError::into_inner) = quorum;
    }

    /// Set while this node leads and has had no majority for `grace`, so a write fails at once.
    /// One failed heartbeat under load must not fail the writes that would still commit
    pub fn no_majority(&self, grace: Duration, now: Instant) -> Option<Quorum> {
        let since = (*self
            .lost_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner))?;
        if now.duration_since(since) < grace {
            return None;
        }

        self.quorum().filter(|q| !q.holds())
    }
}

/// Each peer that does not take entries, by the label the log uses, with its reason
pub type Waiting = Vec<(String, Failure)>;

/// What the node sees on one check
#[derive(Debug, Clone)]
pub struct View {
    pub leader: bool,
    pub me: NodeId,
    /// Every voter, this node included, with its label
    pub voters: Vec<(NodeId, String)>,
    pub failures: BTreeMap<NodeId, Failure>,
}

/// One log line. Each one is written once, never per attempt
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// WARN when the leader loses its majority, or the peers or their reasons change
    Waiting { quorum: Quorum, peers: Waiting },
    /// WARN at most every `Timing::reminder` while nothing changes
    StillWaiting {
        quorum: Quorum,
        peers: Waiting,
        waited: Duration,
    },
    /// INFO once the majority is back
    MajorityBack { quorum: Quorum },
    /// WARN when one peer fails while the majority holds
    PeerFails { peer: String, failure: Failure },
    /// INFO when that peer takes entries again
    PeerBack { peer: String },
}

fn list(peers: &Waiting) -> String {
    peers
        .iter()
        .map(|(p, f)| format!("{p} {f}"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Display for Line {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Waiting { quorum, peers } => {
                write!(
                    f,
                    "waiting for the other machines: {}. {quorum}",
                    list(peers)
                )
            }
            Self::StillWaiting {
                quorum,
                peers,
                waited,
            } => write!(
                f,
                "still waiting for the other machines after {}m: {}. {quorum}",
                waited.as_secs() / 60,
                list(peers)
            ),
            Self::MajorityBack { quorum } => write!(
                f,
                "the cluster has a majority again: {} of {} voters ready",
                quorum.ready, quorum.voters
            ),
            Self::PeerFails { peer, failure } => {
                write!(f, "{peer} {failure}, the majority holds")
            }
            Self::PeerBack { peer } => write!(f, "{peer} takes entries again"),
        }
    }
}

impl Line {
    pub fn warns(&self) -> bool {
        matches!(
            self,
            Self::Waiting { .. } | Self::StillWaiting { .. } | Self::PeerFails { .. }
        )
    }
}

#[derive(Debug, Clone)]
struct Wait {
    since: Instant,
    reminded: Instant,
    peers: Waiting,
}

/// Turns each check into the lines to log, so a peer that keeps failing logs once
#[derive(Debug)]
pub struct Watch {
    reminder: Duration,
    /// The failing peers the log last named
    failing: BTreeMap<NodeId, (String, Failure)>,
    waiting: Option<Wait>,
}

impl Watch {
    pub fn new(reminder: Duration) -> Self {
        Self {
            reminder,
            failing: BTreeMap::new(),
            waiting: None,
        }
    }

    /// The quorum while this node leads, and the lines this check logs
    pub fn step(&mut self, view: &View, now: Instant) -> (Option<Quorum>, Vec<Line>) {
        if !view.leader {
            self.failing.clear();
            self.waiting = None;
            return (None, Vec::new());
        }

        let failing: BTreeMap<NodeId, (String, Failure)> = view
            .voters
            .iter()
            .filter(|(id, _)| *id != view.me)
            .filter_map(|(id, label)| {
                view.failures
                    .get(id)
                    .map(|f| (*id, (label.clone(), f.clone())))
            })
            .collect();
        let quorum = Quorum {
            ready: view.voters.len() - failing.len(),
            voters: view.voters.len(),
        };
        let peers: Waiting = failing.values().cloned().collect();
        let mut lines = Vec::new();
        if quorum.holds() {
            if self.waiting.take().is_some() {
                lines.push(Line::MajorityBack { quorum });
            } else {
                for (id, (peer, failure)) in &failing {
                    if self.failing.get(id).is_none_or(|(_, f)| f != failure) {
                        lines.push(Line::PeerFails {
                            peer: peer.clone(),
                            failure: failure.clone(),
                        });
                    }
                }
                for (id, (peer, _)) in &self.failing {
                    if !failing.contains_key(id) {
                        lines.push(Line::PeerBack { peer: peer.clone() });
                    }
                }
            }
        } else {
            match &mut self.waiting {
                None => {
                    self.waiting = Some(Wait {
                        since: now,
                        reminded: now,
                        peers: peers.clone(),
                    });
                    lines.push(Line::Waiting { quorum, peers });
                }
                Some(w) if w.peers != peers => {
                    w.peers.clone_from(&peers);
                    w.reminded = now;
                    lines.push(Line::Waiting { quorum, peers });
                }
                Some(w) if now.duration_since(w.reminded) >= self.reminder => {
                    w.reminded = now;
                    lines.push(Line::StillWaiting {
                        quorum,
                        peers,
                        waited: now.duration_since(w.since),
                    });
                }
                Some(_) => {}
            }
        }

        self.failing = failing;
        (Some(quorum), lines)
    }
}

/// A message for the configured channels
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alert {
    Lost { quorum: Quorum, changes: u32 },
    Back { quorum: Quorum, changes: u32 },
}

impl Alert {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Lost { .. } => "orch cluster has no majority",
            Self::Back { .. } => "orch cluster has a majority again",
        }
    }

    pub fn body(&self) -> String {
        let (text, changes) = match self {
            Self::Lost { quorum, changes } => (
                format!(
                    "The leader cannot commit, so no task changes state: {quorum}. Run `orch nodes` to see which machines do not take entries."
                ),
                *changes,
            ),
            Self::Back { quorum, changes } => (
                format!("{} of {} voters take entries.", quorum.ready, quorum.voters),
                *changes,
            ),
        };
        if changes > 1 {
            format!(
                "{text} The majority was lost or regained {changes} times since the last message."
            )
        } else {
            text
        }
    }
}

/// Decides when the channels hear about the majority: once it is lost for `grace`, once it is
/// back, and at most once per state every `repeat`
#[derive(Debug)]
pub struct Alerts {
    grace: Duration,
    repeat: Duration,
    lost_since: Option<Instant>,
    /// The last message sent said the majority is lost
    announced_lost: bool,
    last_lost: Option<Instant>,
    last_back: Option<Instant>,
    /// Losses and recoveries since the last message
    changes: u32,
}

impl Alerts {
    pub fn new(grace: Duration, repeat: Duration) -> Self {
        Self {
            grace,
            repeat,
            lost_since: None,
            announced_lost: false,
            last_lost: None,
            last_back: None,
            changes: 0,
        }
    }

    /// `quorum` is None when this node does not lead, which changes nothing
    pub fn step(&mut self, quorum: Option<Quorum>, now: Instant) -> Option<Alert> {
        let quorum = quorum?;
        let lost = !quorum.holds();
        if lost != self.lost_since.is_some() {
            self.changes = self.changes.saturating_add(1);
            self.lost_since = lost.then_some(now);
        }

        let repeat = self.repeat;
        let free = |last: Option<Instant>| last.is_none_or(|t| now.duration_since(t) >= repeat);
        let changes = self.changes;
        if let Some(since) = self.lost_since {
            if !self.announced_lost
                && now.duration_since(since) >= self.grace
                && free(self.last_lost)
            {
                self.announced_lost = true;
                self.last_lost = Some(now);
                self.changes = 0;
                return Some(Alert::Lost { quorum, changes });
            }
        } else if self.announced_lost && free(self.last_back) {
            self.announced_lost = false;
            self.last_back = Some(now);
            self.changes = 0;
            return Some(Alert::Back { quorum, changes });
        }

        None
    }
}

#[cfg(test)]
mod tests;
