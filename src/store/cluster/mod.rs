//! Raft between orch nodes. Only coordination state goes through the log, the design is in
//! `docs/specs/2026-10-26-multi-machine-cluster-design.md`.

pub(crate) mod apply;
pub mod config;
pub mod discovery;
pub mod health;
pub mod lease;
pub mod local;
pub mod network;
pub mod output;
pub mod progress;
pub mod registry;
mod storage;
pub mod version;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::error;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::io;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time as std_time;
use std::time::Duration;

use openraft::error::{ClientWriteError, InstallSnapshotError, RPCError, RaftError, Unreachable};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use openraft::storage::Adaptor;
use openraft::{BasicNode, SnapshotPolicy};

use crate::config as crate_config;
use crate::github::{app, token};
use crate::store::TaskStore;
use futures::future::join_all;

pub use crate::store::{Command, Reply, Request};
use health::{Alert, Alerts, Failure, Health, Quorum, Timing, View, Watch};
pub use storage::RaftStore;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tokio::task;
use tokio::time;
use tokio::time::Instant;
use version::{Version, Versions, WaitReport};

pub type NodeId = u64;

openraft::declare_raft_types!(
    pub TypeConfig:
        D = Request,
        R = Reply,
);

pub type Raft = openraft::Raft<TypeConfig>;

/// A `cluster:` section turns the cluster on. Without one, orch writes straight to SQLite as it always has
pub fn enabled() -> bool {
    crate_config::get("cluster.secret").is_ok_and(|s| !s.is_empty())
}

/// Start this machine's node from the `cluster:` section and the tailnet. A learner keeps asking
/// the cluster to add it until a member proves the secret and takes it
pub async fn start(store: &TaskStore, raft_db: &Path) -> anyhow::Result<Node> {
    let cfg = task::spawn_blocking(config::ClusterConfig::load)
        .await??
        .ok_or_else(|| anyhow::anyhow!("no cluster.secret in the config"))?;
    let tailnet = discovery::status().await?;
    let plan = config::plan(&cfg, &tailnet)?;
    // Only the leader calls GitHub, so a voter with no token must not become one
    let login = if plan.elect {
        github_login().await
    } else {
        Login::Found
    };
    let boot = boot(&plan, matches!(login, Login::Found));
    let elect = boot.elect;
    tracing::info!(
        name = %plan.name,
        addr = %plan.addr,
        elect,
        learner = plan.learner,
        "starting cluster node"
    );
    let node = start_node(
        store,
        raft_db,
        NodeConfig {
            name: plan.name.clone(),
            id: plan.id,
            addr: plan.addr.clone(),
            secret: cfg.secret.clone(),
            voters: boot.voters,
            elect,
            version: Version::current(),
            auto_upgrade: cfg.auto_upgrade,
        },
    )
    .await?;
    if boot.held {
        node.versions.hold_for_login();
        if let Login::Failed(err) = login {
            tracing::warn!(
                %err,
                "could not read this machine's GitHub auth token, so it acts as a witness and never leads. Fix the token and run `orch service restart`"
            );
        } else {
            tracing::warn!(
                "this machine has no GitHub auth token, so it acts as a witness and never leads. It may lead once `gh auth login`, GH_TOKEN or gh.auth.token gives it one"
            );
            tokio::spawn(wait_for_login(node.clone(), plan.voters.clone()));
        }
    }
    if plan.learner {
        tokio::spawn(join_loop(node.clone(), plan, cfg));
    }

    Ok(node)
}

/// What the token lookup found
enum Login {
    Found,
    Missing,
    /// A reference in the config could not be read, such as a denied passbox prompt
    Failed(String),
}

/// A GitHub auth token from the usual places, or the GitHub App. Makes no call to GitHub, so a
/// rejected token or an outage never turns a machine into a witness
async fn github_login() -> Login {
    if app::configured() {
        return Login::Found;
    }

    match token::shared().get_token().await {
        Ok(Some(_)) => Login::Found,
        Ok(None) => Login::Missing,
        Err(e) => Login::Failed(format!("{e:#}")),
    }
}

/// How a node starts, from the config's plan and whether the machine has a GitHub login
pub(crate) struct Boot {
    pub elect: bool,
    /// The voters to initialize with. Empty for a held node, which waits for a leader as a witness does
    pub voters: BTreeMap<NodeId, String>,
    /// The config lets the node lead and the missing login stops it
    pub held: bool,
}

pub(crate) fn boot(plan: &config::Plan, login: bool) -> Boot {
    let held = plan.elect && !login;
    Boot {
        elect: plan.elect && login,
        voters: if held {
            BTreeMap::new()
        } else {
            plan.voters.clone()
        },
        held,
    }
}

/**
 * End the hold: the node stops reporting itself as a witness and stands for election. A node that
 * waits for an upgrade must not lead, and `step_aside` can switch election off at any moment, so
 * the upgrade state is read again after the switch. On a cluster that no node initialized, a
 * node is in no membership and never campaigns, so it initializes with the voters from its plan
 **/
async fn release(node: &Node, voters: BTreeMap<NodeId, String>) {
    node.versions.login_found();
    if node.versions.needs_upgrade().is_some() {
        return;
    }

    node.raft.runtime_config().elect(true);
    if node.versions.needs_upgrade().is_some() {
        node.raft.runtime_config().elect(false);
        return;
    }

    // initialize starts an election whatever the switch says, so the upgrade state is read last
    if voters.is_empty() || node.versions.needs_upgrade().is_some() {
        return;
    }

    let members: BTreeMap<NodeId, BasicNode> = voters
        .into_iter()
        .map(|(id, addr)| (id, BasicNode::new(addr)))
        .collect();
    // A cluster that already has a membership refuses, which is the usual case
    if let Err(e) = node.raft.initialize(members).await {
        tracing::debug!(err = %e, "raft already initialized");
    }
}

/// Let a held node lead once a token is there, with no restart. One way only: a node that may
/// lead keeps that until it restarts, so a token lookup that fails once does not move the lead
async fn wait_for_login(node: Node, voters: BTreeMap<NodeId, String>) {
    let mut checks = 0u32;
    loop {
        // Often at first, for a keychain that is locked or a login that follows the start
        let wait = if checks < LOGIN_FAST_CHECKS {
            LOGIN_CHECK_FAST
        } else {
            LOGIN_CHECK_EVERY
        };
        time::sleep(wait).await;
        checks = checks.saturating_add(1);
        match github_login().await {
            Login::Found => {
                release(&node, voters).await;
                tracing::info!("found a GitHub auth token, this machine may lead now");
                return;
            }
            // Another try would ask again, for example with a passbox prompt
            Login::Failed(err) => {
                tracing::warn!(
                    %err,
                    "could not read this machine's GitHub auth token, it stays a witness. Fix the token and run `orch service restart`"
                );
                return;
            }
            Login::Missing => {}
        }
    }
}

async fn join_loop(node: Node, plan: config::Plan, cfg: config::ClusterConfig) {
    loop {
        let member = node
            .raft
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .nodes()
            .any(|(id, _)| *id == plan.id);
        if member {
            return;
        }

        if let Ok(tailnet) = discovery::status().await {
            for peer in tailnet.peers.iter().filter(|p| p.online) {
                let addr = format!("{}:{}", peer.ip, cfg.port);
                let Some(hello) = network::probe(&addr, &cfg.secret, Some(&peer.name)).await else {
                    continue;
                };
                if let Some(v) = hello.version {
                    node.versions.saw_peer(v);
                }

                let join = network::Join {
                    id: plan.id,
                    addr: plan.addr.clone(),
                };
                match network::send_join(&addr, &cfg.secret, &join).await {
                    Ok(()) => tracing::info!(via = %peer.name, "joined the cluster as a learner"),
                    Err(e) => tracing::warn!(via = %peer.name, err = %e, "join refused"),
                }

                break;
            }
        }

        time::sleep(Duration::from_secs(30)).await;
    }
}

/// One member as the leader sees it, for `orch nodes`
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Member {
    pub id: NodeId,
    pub addr: String,
    pub voter: bool,
    pub leader: bool,
    pub me: bool,
    /// None when the node did not answer, or runs an orch from before versions were reported
    #[serde(default)]
    pub version: Option<Version>,
    /// The version the node needs before it applies again
    #[serde(default)]
    pub needs_upgrade: Option<Version>,
    /// Set when the node answered `hello` and proved the secret, and always for this machine
    #[serde(default)]
    pub answered: Option<Answered>,
    /// Why the peer does not take this leader's entries. Only a leader knows
    #[serde(default)]
    pub problem: Option<Failure>,
    /// Log entries the leader has that the peer has not confirmed. Only a leader knows
    #[serde(default)]
    pub behind: Option<u64>,
}

/// The voters that take entries, when the machine that answered leads. None on a follower
pub fn quorum_of(members: &[Member]) -> Option<Quorum> {
    members.iter().find(|m| m.me && m.leader)?;
    let voters: Vec<&Member> = members.iter().filter(|m| m.voter).collect();
    Some(Quorum {
        ready: voters.iter().filter(|m| m.problem.is_none()).count(),
        voters: voters.len(),
    })
}

/// What a node that answered says about its upgrades
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Answered {
    pub auto_upgrade: bool,
    /// Why the node's last upgrade failed
    pub upgrade_error: Option<String>,
    /// The name the node reports in `hello`
    #[serde(default)]
    pub name: String,
    /// Why the node never upgrades itself although `cluster.auto_upgrade` is on
    #[serde(default)]
    pub manual: Option<String>,
    /// Why the node is behind the leader and has not upgraded yet
    #[serde(default)]
    pub upgrade_wait: Option<WaitReport>,
    /// The node is set up to lead and acts as a witness, since it has no GitHub auth token
    #[serde(default)]
    pub no_github_login: bool,
}

/// The members with the version each one reports. Peers are asked over `hello`, which proves the secret
pub async fn describe(node: &Node) -> Vec<Member> {
    let mut members = members(node);
    let Some(secret) = node.secret.clone() else {
        return members;
    };
    let asks = members.iter().filter(|m| !m.me).map(|m| {
        let secret = Arc::clone(&secret);
        let addr = m.addr.clone();
        async move { (addr.clone(), network::probe(&addr, &secret, None).await) }
    });
    let answers: BTreeMap<String, network::Hello> = join_all(asks)
        .await
        .into_iter()
        .filter_map(|(addr, hello)| hello.map(|h| (addr, h)))
        .collect();
    for m in members.iter_mut().filter(|m| !m.me) {
        if let Some(hello) = answers.get(&m.addr) {
            m.version = hello.version;
            m.needs_upgrade = hello.needs_upgrade;
            m.answered = Some(Answered {
                auto_upgrade: hello.auto_upgrade,
                upgrade_error: hello.upgrade_error.clone(),
                upgrade_wait: hello.upgrade_wait.clone(),
                no_github_login: hello.no_github_login,
                name: hello.name.clone(),
                manual: hello.manual.clone(),
            });
            if let Some(v) = hello.version {
                node.versions.saw_peer(v);
            }
        }
    }

    members
}

pub fn members(node: &Node) -> Vec<Member> {
    let m = node.raft.metrics().borrow().clone();
    let membership = m.membership_config.membership();
    let voters: BTreeSet<NodeId> = membership.voter_ids().collect();
    let leads = m.current_leader == Some(m.id);
    let failures = node.health.failures();
    let last = m.last_log_index;
    let matched = m.replication.clone().unwrap_or_default();
    membership
        .nodes()
        .map(|(id, n)| {
            let me = *id == m.id;
            Member {
                id: *id,
                addr: n.addr.clone(),
                voter: voters.contains(id),
                leader: m.current_leader == Some(*id),
                me,
                version: me.then(|| node.versions.mine()).flatten(),
                needs_upgrade: me.then(|| node.versions.needs_upgrade()).flatten(),
                answered: me.then(|| Answered {
                    auto_upgrade: node.versions.auto_upgrade(),
                    upgrade_error: node.versions.upgrade_error(),
                    upgrade_wait: node.versions.upgrade_wait(),
                    no_github_login: node.versions.no_github_login(),
                    name: node.name.to_string(),
                    manual: node.versions.manual(),
                }),
                problem: (leads && !me).then(|| failures.get(id).cloned()).flatten(),
                behind: (leads && !me)
                    .then(|| {
                        entries_behind(last, matched.get(id).copied().flatten().map(|l| l.index))
                    })
                    .flatten(),
            }
        })
        .collect()
}

/// How many entries a peer lacks, from the leader's last index and the last one the peer confirmed
fn entries_behind(last: Option<u64>, matched: Option<u64>) -> Option<u64> {
    let last = last?;
    Some(matched.map_or(last + 1, |m| last.saturating_sub(m)))
}

/// Id of the node when orch runs alone
pub const SINGLE_NODE_ID: NodeId = 1;

/// How long a leader waits for the majority before it gives up on a GitHub write
pub const MAJORITY_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a node held as a witness looks for a GitHub auth token
const LOGIN_CHECK_EVERY: Duration = Duration::from_secs(120);
/// The first checks come faster, for two minutes
const LOGIN_CHECK_FAST: Duration = Duration::from_secs(10);
const LOGIN_FAST_CHECKS: u32 = 12;

/// openraft has one number for the heartbeat and for the time a send of entries may take. At
/// 250 ms, half of the sends to a node 170 ms away timed out
const HEARTBEAT_MS: u64 = 1000;

/// The cluster tests run on one machine and wait for many elections, so they keep the short one
const TEST_HEARTBEAT_MS: u64 = 250;

/// One chunk is up to 3 MiB and goes as JSON, so a slow link needs far more than a heartbeat
const SNAPSHOT_CHUNK_TIMEOUT_MS: u64 = 60_000;

/// A chunk goes as a JSON array of numbers, up to four bytes for each byte, and a receiver reads
/// a body of at most 2 MiB before it checks the secret. 256 KiB stays under that
const SNAPSHOT_CHUNK_BYTES: u64 = 256 * 1024;

fn config() -> anyhow::Result<openraft::Config> {
    config_with(if cfg!(test) {
        TEST_HEARTBEAT_MS
    } else {
        HEARTBEAT_MS
    })
}

fn config_with(heartbeat_ms: u64) -> anyhow::Result<openraft::Config> {
    Ok(openraft::Config {
        cluster_name: "orch".into(),
        // Also the time one send of log entries may take, so it must cover a far node's round trip
        heartbeat_interval: heartbeat_ms,
        election_timeout_min: heartbeat_ms * 4,
        election_timeout_max: heartbeat_ms * 8,
        // openraft allows 200 ms per snapshot chunk, less than one round trip to a far node
        install_snapshot_timeout: SNAPSHOT_CHUNK_TIMEOUT_MS,
        snapshot_max_chunk_size: SNAPSHOT_CHUNK_BYTES,
        snapshot_policy: SnapshotPolicy::LogsSinceLast(1000),
        ..Default::default()
    }
    .validate()?)
}

/// A running node. The store holds one and sends every replicated write through it
#[derive(Clone)]
pub struct Node {
    pub raft: Raft,
    /// None on a single node, which has no peers to forward to
    secret: Option<Arc<str>>,
    server: Option<Arc<Notify>>,
    versions: Arc<Versions>,
    /// The node name the registry and `tasks.owner_node` use. Empty on a single node
    name: Arc<str>,
    /// The highest term of an assignment this node started, see `accept_assignment`
    fence: Arc<AtomicU64>,
    health: Arc<Health>,
    alerts: broadcast::Sender<Alert>,
    write_timeout: Duration,
}

impl Debug for Node {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("server", &self.server.is_some())
            .finish_non_exhaustive()
    }
}

impl Node {
    /// Propose on this node, or forward to the leader when this node follows. During an election
    /// the leader can be unknown or stale, so it waits and tries again, but only a write that was
    /// certainly not applied is sent again
    pub async fn write(&self, req: Request) -> anyhow::Result<Reply> {
        if let Some(q) = self.no_majority() {
            anyhow::bail!("no majority, the write was not proposed: {q}");
        }

        match time::timeout(self.write_timeout, self.write_once(req)).await {
            Ok(r) => r,
            Err(_) => anyhow::bail!(
                "the write did not commit within {}s, no majority answered. It may still apply",
                self.write_timeout.as_secs()
            ),
        }
    }

    async fn write_once(&self, req: Request) -> anyhow::Result<Reply> {
        let deadline = Instant::now() + Duration::from_secs(10);
        // A held node is stepping aside as leader, so the write waits for the next one
        while let Some(needed) = self.needs_upgrade()
            && self.raft_leader()
        {
            if Instant::now() >= deadline {
                anyhow::bail!("this node needs orch {needed} and no other node took the lead");
            }

            time::sleep(Duration::from_millis(200)).await;
        }

        loop {
            let err = match self.raft.client_write(req.clone()).await {
                Ok(r) => return Ok(r.data),
                Err(e) => e,
            };
            let RaftError::APIError(ClientWriteError::ForwardToLeader(f)) = &err else {
                return Err(err.into());
            };
            let Some(secret) = &self.secret else {
                return Err(err.into());
            };
            let reason = match &f.leader_node {
                Some(leader) => match network::forward(&leader.addr, secret, &req).await {
                    Ok(reply) => return Ok(reply),
                    Err(network::ForwardError::Unknown(e)) => return Err(e),
                    Err(network::ForwardError::NotApplied(why)) => why,
                },
                None => "no leader known".to_string(),
            };
            if Instant::now() >= deadline {
                anyhow::bail!("no leader took the write: {reason}");
            }

            time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// The node that runs the leader's phases. A node that stopped applying never does
    pub fn is_leader(&self) -> bool {
        self.raft_leader() && self.needs_upgrade().is_none()
    }

    /// Confirm with a heartbeat to the voters that this node still leads a majority. A leader cut
    /// off from the others gets an error here, so it sends nothing to GitHub
    pub async fn ensure_majority(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.is_leader(), "this node is not the leader");
        match time::timeout(MAJORITY_TIMEOUT, self.raft.ensure_linearizable()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(anyhow::anyhow!("no majority: {e}")),
            Err(_) => anyhow::bail!(
                "no majority answered within {}s",
                MAJORITY_TIMEOUT.as_secs()
            ),
        }
    }

    /// Set while this node leads and too few voters have taken its entries for a write timeout
    pub fn no_majority(&self) -> Option<Quorum> {
        self.health
            .no_majority(self.write_timeout, std_time::Instant::now())
            .filter(|_| self.raft_leader())
    }

    /// The channel alerts about the majority, sent by the leader
    pub fn subscribe_alerts(&self) -> broadcast::Receiver<Alert> {
        self.alerts.subscribe()
    }

    /// True while this node knows a leader, itself or another. A node cut off from the voters
    /// loses it once it starts an election
    pub fn has_leader(&self) -> bool {
        self.raft.metrics().borrow().current_leader.is_some()
    }

    fn raft_leader(&self) -> bool {
        let m = self.raft.metrics();
        let m = m.borrow();
        m.current_leader == Some(m.id)
    }

    /// True while this node acts as a witness only because it has no GitHub auth token
    pub fn no_github_login(&self) -> bool {
        self.versions.no_github_login()
    }

    /// The version this node stamps on its writes. None on a single node
    pub fn version(&self) -> Option<Version> {
        self.versions.mine()
    }

    /// The version this node needs before it applies again, or None while it applies
    pub fn needs_upgrade(&self) -> Option<Version> {
        self.versions.needs_upgrade()
    }

    /// The highest version a peer that proved the secret reported
    pub fn highest_peer_version(&self) -> Option<Version> {
        self.versions.highest_peer()
    }

    /// What this node knows about versions, shared with its listener
    pub fn versions(&self) -> &Arc<Versions> {
        &self.versions
    }

    /// This node's id in the Raft group
    pub fn id(&self) -> NodeId {
        self.raft.metrics().borrow().id
    }

    /// This node's name in the registry and in `tasks.owner_node`
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The Raft term this node is in. A leader stamps it on every assignment
    pub fn term(&self) -> u64 {
        self.raft.metrics().borrow().current_term
    }

    /// Fence a worker against an old leader: once this node started an assignment from one term,
    /// it starts none from an older term
    pub fn accept_assignment(&self, term: u64) -> bool {
        self.fence.fetch_max(term, Ordering::SeqCst) <= term
    }

    pub async fn stop(self) {
        if let Some(server) = self.server {
            server.notify_one();
        }

        let _ = self.raft.shutdown().await;
    }
}

/// How one node of a cluster starts: its id, the address it listens on, the shared secret, the
/// voters to initialize with, and whether it may lead (a witness may not)
pub struct NodeConfig {
    pub name: String,
    pub id: NodeId,
    pub addr: String,
    pub secret: String,
    pub voters: BTreeMap<NodeId, String>,
    pub elect: bool,
    /// `Version::current()` outside tests, which start nodes of different versions in one process
    pub version: Version,
    /// `cluster.auto_upgrade`
    pub auto_upgrade: bool,
}

impl Debug for NodeConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeConfig")
            .field("name", &self.name)
            .field("id", &self.id)
            .field("addr", &self.addr)
            .field("voters", &self.voters)
            .field("elect", &self.elect)
            .field("version", &self.version)
            .field("auto_upgrade", &self.auto_upgrade)
            .finish_non_exhaustive()
    }
}

/// Start a one-node cluster over `store`, with its log in `raft_db`, and route the store's
/// replicated writes through it
pub async fn start_single(store: &TaskStore, raft_db: &Path) -> anyhow::Result<Node> {
    let raft_store = RaftStore::open(raft_db, store.clone()).await?;
    let (log, sm) = Adaptor::new(raft_store);
    let raft = Raft::new(SINGLE_NODE_ID, Arc::new(config()?), NoNetwork, log, sm).await?;
    let members = BTreeMap::from([(SINGLE_NODE_ID, BasicNode::default())]);
    // A restart finds the membership in the log, and initialize refuses a second time
    if let Err(e) = raft.initialize(members).await {
        tracing::debug!(err = %e, "raft already initialized");
    }

    raft.wait(Some(Duration::from_secs(10)))
        .current_leader(SINGLE_NODE_ID, "single node leads")
        .await?;
    let node = Node {
        raft,
        secret: None,
        server: None,
        versions: Arc::new(Versions::new(None)),
        name: Arc::from(""),
        fence: Arc::default(),
        health: Arc::default(),
        alerts: broadcast::channel(4).0,
        write_timeout: Timing::default().write_timeout,
    };
    store.attach_node(node.clone());
    Ok(node)
}

/// Start one node of a cluster and serve its RPCs on `cfg.addr`. Every voter initializes with
/// the same membership, which openraft accepts, so no voter is special
pub async fn start_node(
    store: &TaskStore,
    raft_db: &Path,
    cfg: NodeConfig,
) -> anyhow::Result<Node> {
    let listener = TcpListener::bind(&cfg.addr).await?;
    start_node_on(store, raft_db, cfg, listener).await
}

/// Like `start_node`, with a listener the caller already bound. `cfg.addr` is the address peers use
pub async fn start_node_on(
    store: &TaskStore,
    raft_db: &Path,
    cfg: NodeConfig,
    listener: TcpListener,
) -> anyhow::Result<Node> {
    start_node_with(store, raft_db, cfg, listener, Timing::default()).await
}

/// Like `start_node_on`, with the timers tests shorten
pub async fn start_node_with(
    store: &TaskStore,
    raft_db: &Path,
    cfg: NodeConfig,
    listener: TcpListener,
    timing: Timing,
) -> anyhow::Result<Node> {
    let secret: Arc<str> = Arc::from(cfg.secret);
    let versions = Arc::new(Versions::new(Some(cfg.version)).with_auto_upgrade(cfg.auto_upgrade));
    let raft_store = RaftStore::open_with(raft_db, store.clone(), Arc::clone(&versions)).await?;
    if !cfg.elect && raft_store.forget_own_lead(cfg.id).await? {
        tracing::info!(
            "this node led before it stopped and may not lead now, it starts as a follower"
        );
    }
    let (log, sm) = Adaptor::new(raft_store);
    let config = openraft::Config {
        enable_elect: cfg.elect,
        ..config()?
    }
    .validate()?;
    let health = Arc::new(Health::default());
    let network = network::HttpNetwork {
        secret: Arc::clone(&secret),
        version: cfg.version,
        health: Arc::clone(&health),
        waits: timing.waits,
    };
    let raft = Raft::new(cfg.id, Arc::new(config), network, log, sm).await?;
    tokio::spawn(step_aside(raft.clone(), versions.subscribe()));
    let name: Arc<str> = Arc::from(cfg.name.as_str());
    let me = network::Hello {
        name: cfg.name,
        id: cfg.id,
        witness: !cfg.elect,
        leader: None,
        term: 0,
        proof: String::new(),
        version: Some(cfg.version),
        needs_upgrade: None,
        auto_upgrade: cfg.auto_upgrade,
        upgrade_error: None,
        upgrade_wait: None,
        no_github_login: false,
        manual: None,
    };
    let app = network::router(
        raft.clone(),
        Arc::clone(&secret),
        me,
        cfg.addr.clone(),
        Arc::clone(&versions),
    )
    .merge(output::router(store.clone(), Arc::clone(&secret)));
    let stop = Arc::new(Notify::new());
    let stopped = Arc::clone(&stop);
    tokio::spawn(async move {
        // Graceful shutdown also closes kept-alive connections, which would keep answering for a stopped node
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move { stopped.notified().await })
            .await;
        if let Err(e) = served {
            tracing::warn!(err = %e, "cluster listener stopped");
        }
    });
    // initialize starts an election whatever enable_elect says, so a witness waits for the leader
    if cfg.elect && versions.needs_upgrade().is_none() && !cfg.voters.is_empty() {
        let members: BTreeMap<NodeId, BasicNode> = cfg
            .voters
            .into_iter()
            .map(|(id, addr)| (id, BasicNode::new(addr)))
            .collect();
        if let Err(e) = raft.initialize(members).await {
            tracing::debug!(err = %e, "raft already initialized");
        }
    }

    let node = Node {
        raft,
        secret: Some(secret),
        server: Some(stop),
        versions,
        name,
        fence: Arc::default(),
        health,
        alerts: broadcast::channel(4).0,
        write_timeout: timing.write_timeout,
    };
    tokio::spawn(watch(node.clone(), timing));
    store.attach_node(node.clone());
    Ok(node)
}

/// What the node sees of its peers on one check. A peer's label is its address
fn view(node: &Node) -> View {
    let m = node.raft.metrics().borrow().clone();
    let membership = m.membership_config.membership();
    let voters: BTreeSet<NodeId> = membership.voter_ids().collect();
    View {
        leader: m.current_leader == Some(m.id),
        me: m.id,
        voters: membership
            .nodes()
            .filter(|(id, _)| voters.contains(id))
            .map(|(id, n)| (*id, n.addr.clone()))
            .collect(),
        failures: node.health.failures(),
    }
}

/// Logs the waiting message and sends the channel alerts, once per state and never per attempt
async fn watch(node: Node, timing: Timing) {
    let mut watch = Watch::new(timing.reminder);
    let mut alerts = Alerts::new(timing.alert_grace, timing.alert_repeat);
    let mut every = time::interval(timing.watch_every);
    loop {
        every.tick().await;
        if node.raft.metrics().borrow().running_state.is_err() {
            return;
        }

        let now = std_time::Instant::now();
        let (quorum, lines) = watch.step(&view(&node), now);
        node.health.set_quorum(quorum, now);
        for line in lines {
            if line.warns() {
                tracing::warn!("{line}");
            } else {
                tracing::info!("{line}");
            }
        }

        if let Some(alert) = alerts.step(quorum, now) {
            // Nobody listens on a node without channels, which is fine
            let _ = node.alerts.send(alert);
        }
    }
}

/**
 * A node that stopped applying must not lead. openraft 0.9 has no call to hand the lead over, so
 * the node stops electing and stops sending heartbeats, and the other voters elect a leader once
 * its lease runs out. It keeps voting and receiving the log
 **/
async fn step_aside(raft: Raft, mut needs: watch::Receiver<Option<Version>>) {
    loop {
        if needs.borrow_and_update().is_some() {
            raft.runtime_config().elect(false);
            raft.runtime_config().heartbeat(false);
            return;
        }

        if needs.changed().await.is_err() {
            return;
        }
    }
}

/// A single node never sends an RPC. The tailnet transport replaces this
struct NoNetwork;

impl RaftNetworkFactory<TypeConfig> for NoNetwork {
    type Network = NoNetwork;

    async fn new_client(&mut self, _target: NodeId, _node: &BasicNode) -> NoNetwork {
        NoNetwork
    }
}

fn unreachable<E: error::Error>() -> RPCError<NodeId, BasicNode, E> {
    RPCError::Unreachable(Unreachable::new(&io::Error::other(
        "no network on a single node",
    )))
}

impl RaftNetwork<TypeConfig> for NoNetwork {
    async fn append_entries(
        &mut self,
        _req: AppendEntriesRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<AppendEntriesResponse<NodeId>, RPCError<NodeId, BasicNode, RaftError<NodeId>>> {
        Err(unreachable())
    }

    async fn install_snapshot(
        &mut self,
        _req: InstallSnapshotRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<NodeId>,
        RPCError<NodeId, BasicNode, RaftError<NodeId, InstallSnapshotError>>,
    > {
        Err(unreachable())
    }

    async fn vote(
        &mut self,
        _req: VoteRequest<NodeId>,
        _option: RPCOption,
    ) -> Result<VoteResponse<NodeId>, RPCError<NodeId, BasicNode, RaftError<NodeId>>> {
        Err(unreachable())
    }
}

/// The leader every node in `nodes` follows, once it passed the majority check. A node that just
/// won can still lose to a voter that timed out before it heard the result and started a later
/// election, so a test that needs one stable leader waits for all of them to agree
#[cfg(test)]
pub(crate) async fn settled_leader(nodes: &[&Node]) -> Option<NodeId> {
    let seen: Vec<Option<NodeId>> = nodes
        .iter()
        .map(|n| n.raft.metrics().borrow().current_leader)
        .collect();
    let leader = (*seen.first()?)?;
    if seen.iter().any(|l| *l != Some(leader)) {
        return None;
    }

    let node = nodes.iter().find(|n| n.id() == leader)?;
    node.ensure_majority().await.ok()?;
    Some(leader)
}

#[cfg(test)]
mod tests;
