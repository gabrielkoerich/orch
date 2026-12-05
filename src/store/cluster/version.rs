//! The orch version of each node. Nodes apply the same commands to their own schema, so an older
//! node must not apply what a newer one wrote

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use tokio::sync::watch;

/// Major, minor and patch. A pre-release or build suffix is dropped, so `1.2.3-rc1` is `1.2.3`
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// The version this binary was built as
    pub fn current() -> Self {
        env!("CARGO_PKG_VERSION").parse().unwrap_or(Self(0, 0, 0))
    }
}

impl Display for Version {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl FromStr for Version {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let core = s
            .trim()
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or_default();
        let mut parts = core.split('.').map(str::parse::<u64>);
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(Ok(a)), Some(Ok(b)), Some(Ok(c)), None) => Ok(Self(a, b, c)),
            _ => Err(format!("not a version: {s:?}")),
        }
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(de::Error::custom)
    }
}

/// True when a node on `mine` may apply what `stamp` wrote. No stamp is older than any version
pub fn may_apply(mine: Version, stamp: Option<Version>) -> bool {
    stamp.is_none_or(|v| v <= mine)
}

/// The node's role comes from its config alone
const LOGIN_NOT_NEEDED: u8 = 0;
const LOGIN_MISSING: u8 = 1;
const LOGIN_FOUND: u8 = 2;

/// Why a node that is behind the leader does not upgrade yet, as it travels in `hello`. Plain
/// fields, so an older node reads a kind it does not know and still parses the answer
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitReport {
    pub kind: String,
    /// The node the wait is about, for a voter that does not answer or one that goes first
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/**
 * What one node knows about versions: its own, the newer version an entry or snapshot asked for
 * once the node stopped applying, and the highest version a peer that proved the secret reported.
 * `mine` is None on a single node, which checks nothing
 **/
#[derive(Debug)]
pub struct Versions {
    mine: Option<Version>,
    needs: watch::Sender<Option<Version>>,
    highest_peer: Mutex<Option<Version>>,
    auto_upgrade: bool,
    upgrade_error: Mutex<Option<String>>,
    manual: Mutex<Option<String>>,
    upgrade_wait: Mutex<Option<WaitReport>>,
    login: AtomicU8,
}

impl Versions {
    pub fn new(mine: Option<Version>) -> Self {
        Self {
            mine,
            needs: watch::Sender::new(None),
            highest_peer: Mutex::new(None),
            auto_upgrade: false,
            upgrade_error: Mutex::new(None),
            manual: Mutex::new(None),
            upgrade_wait: Mutex::new(None),
            login: AtomicU8::new(LOGIN_NOT_NEEDED),
        }
    }

    /// `cluster.auto_upgrade`: a node that does not lead upgrades itself to the leader's version
    #[must_use]
    pub fn with_auto_upgrade(mut self, on: bool) -> Self {
        self.auto_upgrade = on;
        self
    }

    pub fn auto_upgrade(&self) -> bool {
        self.auto_upgrade
    }

    /// Why the last upgrade failed, or None
    pub fn upgrade_error(&self) -> Option<String> {
        self.upgrade_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_upgrade_error(&self, err: Option<String>) {
        *self
            .upgrade_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = err;
    }

    /// Why this install never upgrades itself although `cluster.auto_upgrade` is on, or None
    pub fn manual(&self) -> Option<String> {
        self.manual
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_manual(&self, why: Option<String>) {
        *self.manual.lock().unwrap_or_else(PoisonError::into_inner) = why;
    }

    /// Why this node is behind the leader and has not upgraded yet, or None
    pub fn upgrade_wait(&self) -> Option<WaitReport> {
        self.upgrade_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns true when the kind or the node changed, so the caller logs a reason once. A
    /// session count that moves up and down is the same reason
    pub fn set_upgrade_wait(&self, wait: Option<WaitReport>) -> bool {
        let mut held = self
            .upgrade_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let reason = |w: &Option<WaitReport>| w.as_ref().map(|w| (w.kind.clone(), w.node));
        let changed = reason(&held) != reason(&wait);
        *held = wait;
        changed
    }

    /// A voter that is set up to lead and found no GitHub auth token acts as a witness
    pub fn hold_for_login(&self) {
        self.login.store(LOGIN_MISSING, Ordering::Relaxed);
    }

    /// The token was found later, so the node may lead from now on
    pub fn login_found(&self) {
        self.login.store(LOGIN_FOUND, Ordering::Relaxed);
    }

    /// True while the node acts as a witness only because it has no GitHub auth token
    pub fn no_github_login(&self) -> bool {
        self.login.load(Ordering::Relaxed) == LOGIN_MISSING
    }

    /// Whether the node tells its peers it is a witness. `configured` is what it started as
    pub fn reports_witness(&self, configured: bool) -> bool {
        match self.login.load(Ordering::Relaxed) {
            LOGIN_MISSING => true,
            LOGIN_FOUND => false,
            _ => configured,
        }
    }

    pub fn mine(&self) -> Option<Version> {
        self.mine
    }

    /// The version this node must run before it applies again, or None while it applies
    pub fn needs_upgrade(&self) -> Option<Version> {
        *self.needs.borrow()
    }

    pub(crate) fn hold(&self, needed: Version) {
        self.needs.send_if_modified(|cur| {
            let next = cur.map_or(needed, |c| c.max(needed));
            let changed = *cur != Some(next);
            *cur = Some(next);
            changed
        });
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<Version>> {
        self.needs.subscribe()
    }

    /// Record a version a peer reported after it proved the secret
    pub fn saw_peer(&self, v: Version) {
        let mut highest = self
            .highest_peer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if highest.is_none_or(|h| v > h) {
            *highest = Some(v);
        }
    }

    /// The highest version any peer that proved the secret reported
    pub fn highest_peer(&self) -> Option<Version> {
        *self
            .highest_peer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
