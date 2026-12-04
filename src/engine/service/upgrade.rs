//! `cluster.auto_upgrade`: a node that does not lead upgrades itself to the leader's orch version
//! and restarts, one node at a time. The operator upgrades the leader by hand

mod notice;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::iter;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::task;
use tokio::time;

use crate::cli::service as cli_service;
use crate::store::cluster;
use crate::store::cluster::version::{Version, Versions, WaitReport};
use crate::store::cluster::{Member, Node, NodeId};
use crate::sys::tmux::TmuxManager;
pub(crate) use notice::notify;

/// How often a node looks at the versions of its peers
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(60);
const FIRST_RETRY: Duration = Duration::from_secs(5 * 60);
const MAX_RETRY: Duration = Duration::from_secs(2 * 60 * 60);
/// A download and install of a release
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The crate name orch publishes on crates.io
const CRATE: &str = "orch-cli";
/// The file in each release that lists the SHA-256 of every binary
const CHECKSUMS: &str = "checksums.txt";
const CHECKSUMS_TIMEOUT: Duration = Duration::from_secs(60);
/// The file has one short line for each binary
const CHECKSUMS_MAX_BYTES: usize = 64 * 1024;
/// The release binary for this machine, as the release workflow names it
const ASSET: Option<&str> = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("orch-x86_64-unknown-linux-gnu")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("orch-arm64")
} else {
    None
};

/// How orch was installed, read from the path of the running binary
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Install {
    /// Homebrew installs only its latest release, which can be newer than the leader's
    Brew,
    /// The bin directory orch runs from, and `cargo-binstall` when one was found
    Cargo {
        dir: PathBuf,
        binstall: Option<PathBuf>,
    },
    Other(PathBuf),
}

/// The service manager does not pass the shell's `PATH`, so every tool is found by full path
pub(crate) fn detect(exe: &Path, cargo_home: Option<&Path>, home: Option<&Path>) -> Install {
    let real = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let text = real.to_string_lossy();
    if text.contains("/Cellar/orch/") {
        return Install::Brew;
    }

    let Some(dir) = real.parent() else {
        return Install::Other(real);
    };
    let cargo_bins: Vec<PathBuf> = cargo_home
        .map(|c| c.join("bin"))
        .into_iter()
        .chain(home.map(|h| h.join(".cargo/bin")))
        .collect();
    if !cargo_bins.iter().any(|b| b == dir) && !dir.ends_with(".cargo/bin") {
        return Install::Other(real);
    }

    let binstall = iter::once(dir.to_path_buf())
        .chain(cargo_bins)
        .map(|d| d.join("cargo-binstall"))
        .find(|p| p.is_file());
    Install::Cargo {
        dir: dir.to_path_buf(),
        binstall,
    }
}

impl Install {
    /// Why orch never upgrades this install itself, or None when it can install an exact version
    pub(crate) fn manual(&self) -> Option<String> {
        self.manual_for(ASSET)
    }

    /// `asset` is the release binary for this machine, None when the releases have none
    pub(crate) fn manual_for(&self, asset: Option<&str>) -> Option<String> {
        match self {
            Self::Cargo {
                binstall: Some(_), ..
            } => asset
                .is_none()
                .then(|| "The releases have no binary for this machine".into()),
            Self::Brew => Some("It was installed with Homebrew".into()),
            Self::Cargo { binstall: None, .. } => {
                Some("It has no cargo-binstall next to orch or in the cargo bin directory".into())
            }
            Self::Other(_) => Some("It was not installed with cargo".into()),
        }
    }
}

/// `cargo binstall` of exactly `target` into `dir`, a staging directory, so the running binary
/// stays until the new one is checked. The version is printed from three numbers and passed as
/// one argument, never through a shell
pub(crate) fn binstall_args(dir: &Path, target: Version) -> Vec<OsString> {
    vec![
        "binstall".into(),
        "--no-confirm".into(),
        // Only the release binary has a checksum, so a third-party build is never downloaded
        "--disable-strategies".into(),
        "quick-install,compile".into(),
        "--install-path".into(),
        dir.into(),
        format!("{CRATE}@{target}").into(),
    ]
}

/// Where a release keeps its checksums
pub(crate) fn checksums_url(target: Version) -> String {
    format!(
        "{}/releases/download/v{target}/{CHECKSUMS}",
        env!("CARGO_PKG_REPOSITORY")
    )
}

/// The SHA-256 a release lists for `asset`. A line is the hash and a path that ends in the name
pub(crate) fn listed_hash<'a>(checksums: &'a str, asset: &str) -> Option<&'a str> {
    checksums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let path = parts.next()?.trim_start_matches('*');
        let is_asset = Path::new(path).file_name().is_some_and(|n| n == asset);
        (is_asset && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then_some(hash)
    })
}

pub(crate) fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Move the staged binary over the running one only when the release lists its hash. Nothing
/// runs the staged binary before this, so a wrong download is never executed
pub(crate) fn install_checked(
    staged: &Path,
    dest: &Path,
    checksums: &str,
    asset: &str,
) -> Result<(), UpgradeError> {
    let Some(want) = listed_hash(checksums, asset) else {
        return Err(UpgradeError::Failed(format!(
            "the release lists no checksum for {asset}"
        )));
    };
    let got = sha256_file(staged)
        .map_err(|e| UpgradeError::Failed(format!("could not read the download: {e}")))?;
    if !got.eq_ignore_ascii_case(want) {
        return Err(UpgradeError::Failed(format!(
            "checksum mismatch for {asset}: the release lists {want}, the download is {got}"
        )));
    }

    fs::rename(staged, dest)
        .map_err(|e| UpgradeError::Failed(format!("could not replace {}: {e}", dest.display())))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpgradeError {
    /// Orch cannot upgrade this install, so the node stays in needs upgrade
    Unsupported(String),
    /// Tried and failed, so it retries later
    Failed(String),
}

/// What the upgrader does to the machine, behind a trait so no test runs `brew` or `cargo`
pub(crate) trait Host {
    /// Why this install never upgrades itself, from `Install::manual`
    fn manual(&self) -> Option<String>;
    /// Task and review sessions running on this machine
    async fn live_sessions(&self) -> usize;
    /// Install `target` or later, and return the version now installed
    async fn upgrade(&self, target: Version) -> Result<Version, UpgradeError>;
    /// Restart the service the way `orch service restart` does, so graceful shutdown runs
    async fn restart(&self) -> anyhow::Result<()>;
}

/// A peer as this node sees it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub id: NodeId,
    pub voter: bool,
    /// It answered `hello` and proved the secret
    pub reachable: bool,
    pub version: Option<Version>,
    /// It has the setting on and an install it can upgrade, so a higher node id waits for it
    pub auto_upgrade: bool,
}

/// What one check knows: this node, the node that leads, and its peers
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub id: NodeId,
    pub voter: bool,
    pub mine: Version,
    pub leader: Option<NodeId>,
    pub auto_upgrade: bool,
    pub peers: Vec<Peer>,
}

impl View {
    /// None on a single node, which has no peers to follow
    pub(crate) fn of(id: NodeId, versions: &Versions, members: &[Member]) -> Option<Self> {
        Some(Self {
            id,
            voter: members.iter().any(|m| m.me && m.voter),
            mine: versions.mine()?,
            leader: members.iter().find(|m| m.leader).map(|m| m.id),
            auto_upgrade: versions.auto_upgrade(),
            peers: members
                .iter()
                .filter(|m| !m.me)
                .map(|m| Peer {
                    id: m.id,
                    voter: m.voter,
                    reachable: m.answered.is_some(),
                    version: m.version,
                    auto_upgrade: m
                        .answered
                        .as_ref()
                        .is_some_and(|a| a.auto_upgrade && a.manual.is_none()),
                })
                .collect(),
        })
    }

    /// The version the leader runs, when it answered
    pub(crate) fn target(&self) -> Option<Version> {
        let leader = self.leader?;
        self.peers
            .iter()
            .find(|p| p.id == leader && p.reachable)
            .and_then(|p| p.version)
    }
}

/// Why a check did not upgrade
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wait {
    Off,
    /// The operator upgrades the leader by hand
    Leader,
    /// No leader is known, or it did not report its version
    NoLeader,
    Current,
    VoterUnreachable(NodeId),
    /// A lower node id that also upgrades itself goes first
    Behind(NodeId),
    Backoff,
    Sessions(usize),
    Unsupported,
}

impl Wait {
    /// What the node tells its peers. None for a node that is current, leads, has the setting
    /// off or cannot upgrade itself, since `orch nodes` and the leader's notice already say those.
    /// `behind` is the node's own evidence that a newer version exists. With no leader known the
    /// check stops before it compares versions, so a current node in an election reports nothing
    pub(crate) fn report(&self, behind: bool) -> Option<WaitReport> {
        let (kind, node, count) = match self {
            Self::Off | Self::Leader | Self::Current | Self::Unsupported => return None,
            Self::NoLeader if !behind => return None,
            Self::NoLeader => ("no_leader", None, None),
            Self::VoterUnreachable(id) => ("voter_unreachable", Some(*id), None),
            Self::Behind(id) => ("behind", Some(*id), None),
            Self::Backoff => ("backoff", None, None),
            Self::Sessions(n) => ("sessions", None, Some(*n as u64)),
        };
        Some(WaitReport {
            kind: kind.into(),
            node,
            count,
        })
    }
}

/// The version to upgrade to now, or why not
pub(crate) fn turn(v: &View) -> Result<Version, Wait> {
    if !v.auto_upgrade {
        return Err(Wait::Off);
    }

    if v.leader == Some(v.id) {
        return Err(Wait::Leader);
    }

    let Some(target) = v.target() else {
        return Err(Wait::NoLeader);
    };
    if target <= v.mine {
        return Err(Wait::Current);
    }

    if v.voter
        && let Some(p) = v.peers.iter().find(|p| p.voter && !p.reachable)
    {
        return Err(Wait::VoterUnreachable(p.id));
    }

    let first = v
        .peers
        .iter()
        .filter(|p| p.reachable && p.auto_upgrade && p.version.is_some_and(|x| x < target))
        .map(|p| p.id)
        .min();
    match first {
        Some(id) if id < v.id => Err(Wait::Behind(id)),
        _ => Ok(target),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    Waited(Wait),
    Failed,
    Restarted,
}

/// The retry delay and the one warning live in memory, so a restart starts them over
pub(crate) struct Upgrader<H> {
    host: H,
    failures: u32,
    retry_at: Option<Instant>,
    warned: bool,
}

impl<H: Host> Upgrader<H> {
    pub(crate) fn new(host: H) -> Self {
        Self {
            host,
            failures: 0,
            retry_at: None,
            warned: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn host(&self) -> &H {
        &self.host
    }

    pub(crate) async fn step(&mut self, view: &View, versions: &Versions, now: Instant) -> Step {
        let target = match turn(view) {
            Ok(t) => t,
            Err(w) => return Step::Waited(w),
        };
        if self.host.manual().is_some() {
            return Step::Waited(Wait::Unsupported);
        }

        if self.retry_at.is_some_and(|at| now < at) {
            return Step::Waited(Wait::Backoff);
        }

        let sessions = self.host.live_sessions().await;
        if sessions > 0 {
            return Step::Waited(Wait::Sessions(sessions));
        }

        // The wait is over, and an install can take minutes
        versions.set_upgrade_wait(None);
        tracing::info!(from = %view.mine, to = %target, "upgrading orch to the leader's version");
        let done = match self.host.upgrade(target).await {
            Ok(installed) if installed > view.mine => {
                self.host.restart().await.map_err(|e| e.to_string())
            }
            Ok(installed) => Err(format!(
                "the upgrade left orch {installed}, which is not newer than {}",
                view.mine
            )),
            Err(UpgradeError::Unsupported(why)) => {
                if !self.warned {
                    tracing::warn!(target_version = %target, "cannot upgrade orch: {why}");
                    self.warned = true;
                }
                versions.set_upgrade_error(Some(why));
                return Step::Waited(Wait::Unsupported);
            }
            Err(UpgradeError::Failed(e)) => Err(e),
        };
        match done {
            Ok(()) => {
                versions.set_upgrade_error(None);
                Step::Restarted
            }
            Err(e) => {
                self.failures += 1;
                let delay = retry_delay(self.failures);
                self.retry_at = Some(now + delay);
                tracing::warn!(target_version = %target, retry_in = ?delay, err = %e, "orch upgrade failed");
                versions.set_upgrade_error(Some(e));
                Step::Failed
            }
        }
    }
}

fn retry_delay(failures: u32) -> Duration {
    let doubled = FIRST_RETRY.saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)));
    doubled.min(MAX_RETRY)
}

/// True when a log entry asked for a newer version or a peer runs one
pub(crate) fn knows_newer(versions: &Versions, mine: Version) -> bool {
    versions.needs_upgrade().is_some() || versions.highest_peer().is_some_and(|h| h > mine)
}

/// Check the peers every minute and upgrade when it is this node's turn
pub(crate) async fn run(node: Node) {
    let exe = env::current_exe().unwrap_or_default();
    let install = detect(
        &exe,
        env::var_os("CARGO_HOME").map(PathBuf::from).as_deref(),
        env::var_os("HOME").map(PathBuf::from).as_deref(),
    );
    tracing::info!(?install, "cluster.auto_upgrade is on");
    if let Some(why) = install.manual() {
        tracing::warn!(
            reason = %why,
            "cluster.auto_upgrade is on, but orch cannot install an exact version here, upgrade this machine by hand"
        );
        node.versions().set_manual(Some(why));
    }
    let mut upgrader = Upgrader::new(SystemHost { install });
    let mut ticker = time::interval(CHECK_EVERY);
    loop {
        ticker.tick().await;
        let members = cluster::describe(&node).await;
        let Some(view) = View::of(node.id(), node.versions(), &members) else {
            return;
        };
        let wait = match upgrader.step(&view, node.versions(), Instant::now()).await {
            Step::Restarted => return,
            Step::Waited(why) => why.report(knows_newer(node.versions(), view.mine)),
            Step::Failed => None,
        };
        // Once per reason, since the same wait repeats every check
        if node.versions().set_upgrade_wait(wait.clone())
            && let Some(wait) = wait
        {
            tracing::info!(
                kind = %wait.kind,
                node = wait.node,
                count = wait.count,
                "auto upgrade waits"
            );
        }
    }
}

struct SystemHost {
    install: Install,
}

/// The directory a release is downloaded into, removed when the upgrade ends either way
pub(crate) struct Staging(pub(crate) PathBuf);

impl Staging {
    /// One fixed name, so a directory left by a killed upgrade is replaced and never piles up
    pub(crate) fn create(dir: &Path) -> io::Result<Self> {
        let path = dir.join(".orch-upgrade");
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Best effort, the next upgrade replaces what is left
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl SystemHost {
    async fn run(program: &Path, args: &[OsString]) -> Result<(), UpgradeError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let out = time::timeout(UPGRADE_TIMEOUT, cmd.output())
            .await
            .map_err(|_| UpgradeError::Failed(format!("{} timed out", program.display())))?
            .map_err(|e| UpgradeError::Failed(format!("{}: {e}", program.display())))?;
        if out.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&out.stderr);
        let last = stderr.lines().rev().find(|l| !l.trim().is_empty());
        let last: String = last.unwrap_or_default().trim().chars().take(200).collect();
        Err(UpgradeError::Failed(format!(
            "{} exited with {}: {last}",
            program.display(),
            out.status
        )))
    }

    async fn checksums(target: Version) -> Result<String, UpgradeError> {
        let url = checksums_url(target);
        let failed = |e: reqwest::Error| {
            UpgradeError::Failed(format!("could not read the release checksums: {e}"))
        };
        let too_large = || {
            UpgradeError::Failed(
                "the release checksums are too large to be the checksum file".into(),
            )
        };
        let mut resp = reqwest::Client::new()
            .get(&url)
            .timeout(CHECKSUMS_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(failed)?;
        if resp
            .content_length()
            .is_some_and(|n| n > CHECKSUMS_MAX_BYTES as u64)
        {
            return Err(too_large());
        }

        // Read in parts and stop at the cap, since a server need not send a length
        let mut body = Vec::new();
        while let Some(part) = resp.chunk().await.map_err(failed)? {
            body.extend_from_slice(&part);
            if body.len() > CHECKSUMS_MAX_BYTES {
                return Err(too_large());
            }
        }

        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Download into a directory next to the binary, check it, then move it into place. The
    /// staging directory is on the same filesystem, so the move replaces the binary in one step
    async fn install(dir: &Path, binstall: &Path, target: Version) -> Result<(), UpgradeError> {
        let Some(asset) = ASSET else {
            return Err(UpgradeError::Unsupported(
                "The releases have no binary for this machine".into(),
            ));
        };
        // Before the download, so a release without checksums fails in seconds
        let checksums = Self::checksums(target).await?;
        let staging = Staging::create(dir)
            .map_err(|e| UpgradeError::Failed(format!("no staging directory: {e}")))?;
        Self::run(binstall, &binstall_args(&staging.0, target)).await?;

        let staged = staging.0.join("orch");
        let dest = dir.join("orch");
        task::spawn_blocking(move || install_checked(&staged, &dest, &checksums, asset))
            .await
            .map_err(|e| UpgradeError::Failed(format!("the checksum check stopped: {e}")))?
    }

    async fn installed(orch: &Path) -> Result<Version, UpgradeError> {
        let out = Command::new(orch)
            .arg("--version")
            .output()
            .await
            .map_err(|e| UpgradeError::Failed(format!("{}: {e}", orch.display())))?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.split_whitespace()
            .last()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| UpgradeError::Failed(format!("{} printed no version", orch.display())))
    }
}

impl Host for SystemHost {
    fn manual(&self) -> Option<String> {
        self.install.manual()
    }

    async fn live_sessions(&self) -> usize {
        // An error means tmux could not start, so no session can be live
        TmuxManager::new()
            .list_sessions()
            .await
            .map_or(0, |s| s.len())
    }

    async fn upgrade(&self, target: Version) -> Result<Version, UpgradeError> {
        match &self.install {
            Install::Cargo {
                dir,
                binstall: Some(binstall),
            } => {
                Self::install(dir, binstall, target).await?;
                Self::installed(&dir.join("orch")).await
            }
            other => Err(UpgradeError::Unsupported(
                other.manual().unwrap_or_default(),
            )),
        }
    }

    async fn restart(&self) -> anyhow::Result<()> {
        let (program, args) = cli_service::restart_command();
        // Its own process group, so stopping the service does not stop the restart
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
