//! Raft RPCs and forwarded writes between nodes, JSON over HTTP like `../agents-coordination`.
//! Every request carries the cluster secret, so reaching the port is not enough to join

use std::error;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hmac::Hmac;
use hmac::Mac;
use openraft::BasicNode;
use openraft::error::ClientWriteError;
use openraft::error::{InstallSnapshotError, RPCError, RaftError, RemoteError, Unreachable};
use openraft::network::{Backoff, RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use reqwest::header::HeaderValue;
use serde::Serialize;
use serde::de::DeserializeOwned;
use subtle::ConstantTimeEq;

use super::health::{Failure, Health, Waits};
use super::version::{Version, Versions, WaitReport};
use super::{NodeId, Raft, Reply, Request, TypeConfig};

pub(crate) const SECRET_HEADER: &str = "x-orch-cluster-secret";
const NONCE_HEADER: &str = "x-orch-nonce";
const PROOF_HEADER: &str = "x-orch-proof";
/// The sender's orch version on every Raft RPC, so each node learns what its peers run
const VERSION_HEADER: &str = "x-orch-version";

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
});

#[derive(Clone)]
struct App {
    raft: Raft,
    secret: Arc<str>,
    me: Arc<Hello>,
    /// The address peers dial, bound into every proof so a proof relayed through another host fails
    addr: Arc<str>,
    versions: Arc<Versions>,
}

/// What a node says about itself to a peer that found it on the tailnet
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Hello {
    pub name: String,
    pub id: NodeId,
    pub witness: bool,
    #[serde(default)]
    pub leader: Option<NodeId>,
    #[serde(default)]
    pub term: u64,
    /// HMAC of the prober's nonce and this name, so the prober knows the peer holds the secret
    #[serde(default)]
    pub proof: String,
    /// None from a node older than version reports
    #[serde(default)]
    pub version: Option<Version>,
    /// The version the node needs before it applies again
    #[serde(default)]
    pub needs_upgrade: Option<Version>,
    /// The node upgrades itself, so a lower node waits its turn behind it
    #[serde(default)]
    pub auto_upgrade: bool,
    /// Why the node's last upgrade failed
    #[serde(default)]
    pub upgrade_error: Option<String>,
    /// Why the node is behind the leader and has not upgraded yet
    #[serde(default)]
    pub upgrade_wait: Option<WaitReport>,
    /// The node is set up to lead and acts as a witness, since it has no GitHub auth token
    #[serde(default)]
    pub no_github_login: bool,
    /// Why the node never upgrades itself although `cluster.auto_upgrade` is on
    #[serde(default)]
    pub manual: Option<String>,
}

/// HMAC-SHA256 under the cluster secret, in hex. Proves the secret without sending it
fn mac(secret: &str, parts: &[&str]) -> String {
    let mut m =
        Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    for part in parts {
        m.update(part.as_bytes());
        m.update(b"\0");
    }

    let bytes = m.finalize().into_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// A node asking the leader to add it as a learner
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Join {
    pub id: NodeId,
    pub addr: String,
}

/// The request carries the cluster secret
pub(crate) fn secret_ok(secret: &str, headers: &HeaderMap) -> bool {
    let given = headers
        .get(SECRET_HEADER)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    given.ct_eq(secret.as_bytes()).into()
}

fn authorized(app: &App, headers: &HeaderMap) -> bool {
    let ok = secret_ok(&app.secret, headers);
    if ok
        && let Some(v) = headers
            .get(VERSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
    {
        app.versions.saw_peer(v);
    }

    ok
}

pub(crate) fn router(
    raft: Raft,
    secret: Arc<str>,
    me: Hello,
    addr: String,
    versions: Arc<Versions>,
) -> Router {
    Router::new()
        .route("/raft/append", post(append))
        .route("/raft/snapshot", post(snapshot))
        .route("/raft/vote", post(vote))
        .route("/cluster/write", post(write))
        .route("/cluster/hello", get(hello))
        .route("/cluster/join", post(join))
        .with_state(App {
            raft,
            secret,
            me: Arc::new(me),
            addr: Arc::from(addr),
            versions,
        })
}

/// Answers only a prober that proves the secret, and proves it back, so neither side sends it
async fn hello(State(a): State<App>, headers: HeaderMap) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let nonce = header(NONCE_HEADER);
    let expected = mac(&a.secret, &["probe", &nonce, &a.addr]);
    let proven: bool = header(PROOF_HEADER)
        .as_bytes()
        .ct_eq(expected.as_bytes())
        .into();
    if nonce.len() < 16 || !proven {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let m = a.raft.metrics().borrow().clone();
    Json(Hello {
        leader: m.current_leader,
        term: m.current_term,
        proof: mac(&a.secret, &["hello", &nonce, &a.me.name, &a.addr]),
        needs_upgrade: a.versions.needs_upgrade(),
        upgrade_error: a.versions.upgrade_error(),
        upgrade_wait: a.versions.upgrade_wait(),
        witness: a.versions.reports_witness(a.me.witness),
        no_github_login: a.versions.no_github_login(),
        manual: a.versions.manual(),
        ..(*a.me).clone()
    })
    .into_response()
}

/// Adds the caller as a learner on the leader, or sends it on to the leader
async fn join(State(a): State<App>, headers: HeaderMap, Json(req): Json<Join>) -> Response {
    if !authorized(&a, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let node = BasicNode::new(&req.addr);
    match a.raft.add_learner(req.id, node, false).await {
        Ok(_) => StatusCode::OK.into_response(),
        Err(RaftError::APIError(ClientWriteError::ForwardToLeader(f))) => match f.leader_node {
            Some(leader) => match send_join(&leader.addr, &a.secret, &req).await {
                Ok(()) => StatusCode::OK.into_response(),
                Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
            },
            None => (StatusCode::SERVICE_UNAVAILABLE, "no leader yet").into_response(),
        },
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    }
}

pub async fn send_join(addr: &str, secret: &str, req: &Join) -> anyhow::Result<()> {
    let res = CLIENT
        .post(format!("http://{addr}/cluster/join"))
        .header(SECRET_HEADER, secret)
        .json(req)
        .send()
        .await?;
    anyhow::ensure!(
        res.status().is_success(),
        "join refused by {addr} ({}): {}",
        res.status(),
        res.text().await?
    );
    Ok(())
}

/// Ask a host found on the tailnet who it is. The secret never leaves this node. Both proofs cover
/// the address dialed, and the answer must carry the name Tailscale gives that address, so a host
/// that relays a real member's answer is rejected
pub async fn probe(addr: &str, secret: &str, expect_name: Option<&str>) -> Option<Hello> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let res = CLIENT
        .get(format!("http://{addr}/cluster/hello"))
        .header(NONCE_HEADER, &nonce)
        .header(PROOF_HEADER, mac(secret, &["probe", &nonce, addr]))
        .timeout(Duration::from_secs(1))
        .send()
        .await
        .ok()?;
    let hello: Hello = res.error_for_status().ok()?.json().await.ok()?;
    if expect_name.is_some_and(|name| name != hello.name) {
        return None;
    }

    let expected = mac(secret, &["hello", &nonce, &hello.name, addr]);
    let proven: bool = hello.proof.as_bytes().ct_eq(expected.as_bytes()).into();
    proven.then_some(hello)
}

async fn append(
    State(a): State<App>,
    headers: HeaderMap,
    Json(req): Json<AppendEntriesRequest<TypeConfig>>,
) -> Response {
    if !authorized(&a, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    Json(a.raft.append_entries(req).await).into_response()
}

async fn snapshot(
    State(a): State<App>,
    headers: HeaderMap,
    Json(req): Json<InstallSnapshotRequest<TypeConfig>>,
) -> Response {
    if !authorized(&a, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    Json(a.raft.install_snapshot(req).await).into_response()
}

async fn vote(
    State(a): State<App>,
    headers: HeaderMap,
    Json(req): Json<VoteRequest<NodeId>>,
) -> Response {
    if !authorized(&a, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    Json(a.raft.vote(req).await).into_response()
}

/// A write a follower forwarded. It is proposed here and never forwarded again, so writes cannot loop
async fn write(State(a): State<App>, headers: HeaderMap, Json(req): Json<Request>) -> Response {
    if !authorized(&a, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    if let Err(e) = req.cmd.check_replicable() {
        return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
    }

    if let Some(v) = req.version {
        a.versions.saw_peer(v);
        // It could not apply the entry, so it stops here and lets a node that can lead
        if a.versions.mine().is_some_and(|mine| v > mine) {
            a.versions.hold(v);
        }
    }

    // A node that stopped applying steps aside, so the sender waits for the next leader
    if let Some(needed) = a.versions.needs_upgrade() {
        return (
            StatusCode::MISDIRECTED_REQUEST,
            format!("this node needs orch {needed} and steps aside as leader"),
        )
            .into_response();
    }

    match a.raft.client_write(req).await {
        Ok(r) => Json(r.data).into_response(),
        // Refused before anything was proposed, so the sender may safely try another node
        Err(e @ RaftError::APIError(ClientWriteError::ForwardToLeader(_))) => {
            (StatusCode::MISDIRECTED_REQUEST, e.to_string()).into_response()
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    }
}

/// Why a forwarded write failed. Only `NotApplied` is safe to send again
#[derive(Debug)]
pub(crate) enum ForwardError {
    /// The connection was refused, or the node said it is not the leader
    NotApplied(String),
    /// It may or may not have been applied, so it must not be sent again
    Unknown(anyhow::Error),
}

pub(crate) async fn forward(
    addr: &str,
    secret: &str,
    req: &Request,
) -> Result<Reply, ForwardError> {
    let res = CLIENT
        .post(format!("http://{addr}/cluster/write"))
        .header(SECRET_HEADER, secret)
        .json(req)
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() {
                ForwardError::NotApplied(e.to_string())
            } else {
                ForwardError::Unknown(e.into())
            }
        })?;
    let status = res.status();
    if status == StatusCode::MISDIRECTED_REQUEST {
        let body = res.text().await.unwrap_or_default();
        return Err(ForwardError::NotApplied(format!(
            "{addr} is not the leader: {body}"
        )));
    }

    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        return Err(ForwardError::Unknown(anyhow::anyhow!(
            "leader at {addr} refused the write ({status}): {body}"
        )));
    }

    res.json()
        .await
        .map_err(|e| ForwardError::Unknown(e.into()))
}

pub(crate) struct HttpNetwork {
    pub secret: Arc<str>,
    pub version: Version,
    pub health: Arc<Health>,
    pub waits: Waits,
}

impl RaftNetworkFactory<TypeConfig> for HttpNetwork {
    type Network = Peer;

    async fn new_client(&mut self, target: NodeId, node: &BasicNode) -> Peer {
        Peer {
            target,
            addr: node.addr.clone(),
            secret: Arc::clone(&self.secret),
            version: self.version.to_string(),
            health: Arc::clone(&self.health),
            waits: self.waits,
            last: None,
        }
    }
}

pub(crate) struct Peer {
    target: NodeId,
    addr: String,
    secret: Arc<str>,
    version: String,
    health: Arc<Health>,
    waits: Waits,
    /// Why the last RPC failed, which sets the first wait of the backoff openraft asks for next
    last: Option<Failure>,
}

/// The coarse reason a request to a peer failed
fn failure_of(e: &reqwest::Error) -> Failure {
    if let Some(status) = e.status() {
        Failure::Rejects {
            status: status.as_u16(),
        }
    } else if e.is_timeout() {
        Failure::Timeout
    } else if e.is_connect() {
        Failure::Refused
    } else {
        Failure::Unreadable
    }
}

impl Peer {
    /**
     * Every failure on the way is `Unreachable`, the one error openraft backs off on, so a peer that
     * rejects or does not answer is not sent the same entries again at once. The request stops at
     * the soft TTL, before openraft's own timeout turns it into an error it retries at once
     **/
    async fn send<Req, Resp, E>(
        &mut self,
        path: &str,
        req: Req,
        option: &RPCOption,
        replicates: bool,
    ) -> Result<Resp, RPCError<NodeId, BasicNode, RaftError<NodeId, E>>>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
        E: error::Error + DeserializeOwned,
    {
        let res = self.call(path, req, option).await;
        let failure = res.as_ref().err().map(failure_of);
        if replicates {
            self.health.record(self.target, failure.clone());
        }

        let body = match res {
            Ok(body) => body,
            Err(e) => {
                self.last = failure;
                return Err(RPCError::Unreachable(Unreachable::new(&e)));
            }
        };
        self.last = None;
        body.map_err(|e| RPCError::RemoteError(RemoteError::new(self.target, e)))
    }

    async fn call<Req, Resp, E>(
        &self,
        path: &str,
        req: Req,
        option: &RPCOption,
    ) -> Result<Result<Resp, RaftError<NodeId, E>>, reqwest::Error>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
        E: error::Error + DeserializeOwned,
    {
        CLIENT
            .post(format!("http://{}/raft/{path}", self.addr))
            .header(SECRET_HEADER, &*self.secret)
            .header(VERSION_HEADER, &self.version)
            .timeout(option.soft_ttl())
            .json(&req)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
}

impl RaftNetwork<TypeConfig> for Peer {
    async fn append_entries(
        &mut self,
        req: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<NodeId>, RPCError<NodeId, BasicNode, RaftError<NodeId>>> {
        self.send("append", req, &option, true).await
    }

    async fn install_snapshot(
        &mut self,
        req: InstallSnapshotRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<NodeId>,
        RPCError<NodeId, BasicNode, RaftError<NodeId, InstallSnapshotError>>,
    > {
        self.send("snapshot", req, &option, true).await
    }

    /// A vote says nothing about whether the peer takes entries, so it leaves the health alone
    async fn vote(
        &mut self,
        req: VoteRequest<NodeId>,
        option: RPCOption,
    ) -> Result<VoteResponse<NodeId>, RPCError<NodeId, BasicNode, RaftError<NodeId>>> {
        self.send("vote", req, &option, false).await
    }

    fn backoff(&self) -> Backoff {
        Backoff::new(self.waits.after(self.last.as_ref()))
    }
}
