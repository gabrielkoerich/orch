use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::symlink;
use std::time::{Duration, Instant};

use super::*;
use crate::store::cluster::Answered;
use crate::store::cluster::network::Hello;

const OLD: Version = Version(0, 110, 0);
const NEW: Version = Version(0, 111, 0);

/// Records what the upgrader asked for, and runs nothing
#[derive(Default)]
struct Fake {
    install: Option<Install>,
    sessions: Cell<usize>,
    results: RefCell<VecDeque<Result<Version, UpgradeError>>>,
    calls: RefCell<Vec<String>>,
}

impl Host for Fake {
    fn manual(&self) -> Option<String> {
        // A fixed binary name, so the tests do not depend on the machine that runs them
        self.install
            .as_ref()
            .and_then(|i| i.manual_for(Some(ASSET_NAME)))
    }

    async fn live_sessions(&self) -> usize {
        self.sessions.get()
    }

    async fn upgrade(&self, target: Version) -> Result<Version, UpgradeError> {
        self.calls.borrow_mut().push(format!("upgrade {target}"));
        self.results.borrow_mut().pop_front().unwrap_or(Ok(target))
    }

    async fn restart(&self) -> anyhow::Result<()> {
        self.calls.borrow_mut().push("restart".into());
        Ok(())
    }
}

fn calls(u: &Upgrader<Fake>) -> Vec<String> {
    u.host().calls.borrow().clone()
}

fn versions(mine: Version, on: bool) -> Versions {
    Versions::new(Some(mine)).with_auto_upgrade(on)
}

fn peer(id: NodeId, version: Version) -> Peer {
    Peer {
        id,
        voter: true,
        reachable: true,
        version: Some(version),
        auto_upgrade: true,
    }
}

/// The node with id 1 leads, unless this node is 1
fn view(id: NodeId, v: &Versions, peers: Vec<Peer>) -> View {
    View {
        id,
        voter: true,
        mine: v.mine().unwrap(),
        leader: Some(1),
        auto_upgrade: v.auto_upgrade(),
        peers,
    }
}

fn led_by(leader: NodeId, w: View) -> View {
    View {
        leader: Some(leader),
        ..w
    }
}

#[tokio::test]
async fn with_the_setting_off_an_outdated_node_never_upgrades() {
    let v = versions(OLD, false);
    let mut u = Upgrader::new(Fake::default());
    let step = u
        .step(&view(2, &v, vec![peer(1, NEW)]), &v, Instant::now())
        .await;
    assert_eq!(step, Step::Waited(Wait::Off));
    assert!(calls(&u).is_empty());
}

#[tokio::test]
async fn with_no_sessions_it_upgrades_to_the_target_then_restarts() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    let step = u
        .step(&view(2, &v, vec![peer(1, NEW)]), &v, Instant::now())
        .await;
    assert_eq!(step, Step::Restarted);
    assert_eq!(calls(&u), ["upgrade 0.111.0", "restart"]);
    assert_eq!(v.upgrade_error(), None);
}

#[tokio::test]
async fn a_live_session_holds_the_upgrade_until_it_ends() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    u.host().sessions.set(1);
    let w = view(2, &v, vec![peer(1, NEW)]);
    assert_eq!(
        u.step(&w, &v, Instant::now()).await,
        Step::Waited(Wait::Sessions(1))
    );
    assert!(calls(&u).is_empty());

    u.host().sessions.set(0);
    assert_eq!(u.step(&w, &v, Instant::now()).await, Step::Restarted);
    assert_eq!(calls(&u), ["upgrade 0.111.0", "restart"]);
}

#[tokio::test]
async fn a_node_at_or_above_the_target_never_upgrades() {
    let mut u = Upgrader::new(Fake::default());
    for (mine, peer_version) in [(NEW, NEW), (NEW, OLD)] {
        let v = versions(mine, true);
        let step = u
            .step(
                &view(2, &v, vec![peer(1, peer_version)]),
                &v,
                Instant::now(),
            )
            .await;
        assert_eq!(step, Step::Waited(Wait::Current));
    }

    assert!(calls(&u).is_empty());
}

#[tokio::test]
async fn of_two_outdated_nodes_the_lower_id_goes_first() {
    let v = versions(OLD, true);
    let leader = peer(3, NEW);
    let mut low = Upgrader::new(Fake::default());
    let mut high = Upgrader::new(Fake::default());
    let now = Instant::now();

    let high_view = led_by(3, view(2, &v, vec![peer(1, OLD), leader.clone()]));
    assert_eq!(
        high.step(&high_view, &v, now).await,
        Step::Waited(Wait::Behind(1))
    );
    let low_view = led_by(3, view(1, &v, vec![peer(2, OLD), leader.clone()]));
    assert_eq!(low.step(&low_view, &v, now).await, Step::Restarted);
    assert!(calls(&high).is_empty());

    // Once the lower node runs the target it no longer counts
    let after = led_by(3, view(2, &v, vec![peer(1, NEW), leader]));
    assert_eq!(high.step(&after, &v, now).await, Step::Restarted);
}

#[tokio::test]
async fn a_lower_node_that_does_not_upgrade_itself_does_not_hold_the_others() {
    let v = versions(OLD, true);
    let manual = Peer {
        auto_upgrade: false,
        ..peer(1, OLD)
    };
    let mut u = Upgrader::new(Fake::default());
    let step = u
        .step(
            &led_by(3, view(2, &v, vec![manual, peer(3, NEW)])),
            &v,
            Instant::now(),
        )
        .await;
    assert_eq!(step, Step::Restarted);
}

#[tokio::test]
async fn a_voter_waits_while_another_voter_is_unreachable() {
    let v = versions(OLD, true);
    let down = Peer {
        reachable: false,
        version: None,
        ..peer(3, NEW)
    };
    let mut u = Upgrader::new(Fake::default());
    let step = u
        .step(
            &view(2, &v, vec![peer(1, NEW), down.clone()]),
            &v,
            Instant::now(),
        )
        .await;
    assert_eq!(step, Step::Waited(Wait::VoterUnreachable(3)));
    assert!(calls(&u).is_empty());

    // A learner does not hold the vote, so it goes on
    let learner = View {
        voter: false,
        ..view(2, &v, vec![peer(1, NEW), down])
    };
    assert_eq!(u.step(&learner, &v, Instant::now()).await, Step::Restarted);
}

#[test]
fn a_malformed_version_from_a_peer_is_rejected() {
    for bad in [
        "1.2",
        "1.2.3.4",
        "a.b.c",
        "1.2.3;touch x",
        "1.2.3 && rm -r ~",
        "",
    ] {
        assert!(bad.parse::<Version>().is_err(), "{bad:?} parsed");
    }

    let hello = serde_json::json!({
        "name": "peer",
        "id": 7,
        "witness": false,
        "version": "1.2.3;touch x",
    });
    assert!(serde_json::from_value::<Hello>(hello).is_err());

    let v = Versions::new(Some(OLD));
    if let Ok(parsed) = "9.9.9$(id)".parse::<Version>() {
        v.saw_peer(parsed);
    }
    assert_eq!(v.highest_peer(), None);

    // A suffix is dropped and the argument is rebuilt from the three numbers
    let target: Version = "v0.111.0-rc1".parse().unwrap();
    let args = binstall_args(Path::new("/bin"), target);
    assert_eq!(args.last().unwrap(), "orch-cli@0.111.0");
}

#[tokio::test]
async fn a_failed_upgrade_shows_its_error_and_retries_later() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    u.host()
        .results
        .borrow_mut()
        .push_back(Err(UpgradeError::Failed("crates.io has no 0.111.0".into())));
    let w = view(2, &v, vec![peer(1, NEW)]);
    let now = Instant::now();

    assert_eq!(u.step(&w, &v, now).await, Step::Failed);
    assert_eq!(
        v.upgrade_error().as_deref(),
        Some("crates.io has no 0.111.0")
    );

    let soon = now + Duration::from_secs(60);
    assert_eq!(u.step(&w, &v, soon).await, Step::Waited(Wait::Backoff));
    assert_eq!(calls(&u), ["upgrade 0.111.0"]);

    let later = now + FIRST_RETRY;
    assert_eq!(u.step(&w, &v, later).await, Step::Restarted);
    assert_eq!(calls(&u), ["upgrade 0.111.0", "upgrade 0.111.0", "restart"]);
    assert_eq!(v.upgrade_error(), None);
}

#[tokio::test]
async fn an_upgrade_that_installs_nothing_newer_counts_as_failed() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    u.host().results.borrow_mut().push_back(Ok(OLD));
    let step = u
        .step(&view(2, &v, vec![peer(1, NEW)]), &v, Instant::now())
        .await;
    assert_eq!(step, Step::Failed);
    assert_eq!(calls(&u), ["upgrade 0.111.0"]);
    assert!(v.upgrade_error().unwrap().contains("not newer"));
}

#[tokio::test]
async fn an_install_orch_cannot_upgrade_stays_in_needs_upgrade() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    let unsupported = UpgradeError::Unsupported("no cargo-binstall".into());
    u.host()
        .results
        .borrow_mut()
        .extend([Err(unsupported.clone()), Err(unsupported)]);
    let w = view(2, &v, vec![peer(1, NEW)]);
    for _ in 0..2 {
        assert_eq!(
            u.step(&w, &v, Instant::now()).await,
            Step::Waited(Wait::Unsupported)
        );
    }

    assert!(!calls(&u).contains(&"restart".to_string()));
    assert_eq!(v.upgrade_error().as_deref(), Some("no cargo-binstall"));
}

#[test]
fn retry_delay_grows_and_stops_at_the_cap() {
    assert_eq!(retry_delay(1), FIRST_RETRY);
    assert_eq!(retry_delay(2), FIRST_RETRY * 2);
    assert_eq!(retry_delay(40), MAX_RETRY);
}

#[test]
fn detect_reads_the_install_from_the_binary_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();

    let keg = root.join("brew/Cellar/orch/0.110.0/bin");
    fs::create_dir_all(&keg).unwrap();
    fs::write(keg.join("orch"), "").unwrap();
    assert_eq!(detect(&keg.join("orch"), None, None), Install::Brew);

    let home = root.join("home");
    let bin = home.join(".cargo/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("orch"), "").unwrap();
    assert_eq!(
        detect(&bin.join("orch"), None, Some(&home)),
        Install::Cargo {
            dir: bin.clone(),
            binstall: None,
        }
    );
    fs::write(bin.join("cargo-binstall"), "").unwrap();
    assert_eq!(
        detect(&bin.join("orch"), None, Some(&home)),
        Install::Cargo {
            dir: bin.clone(),
            binstall: Some(bin.join("cargo-binstall")),
        }
    );

    let cargo_home = root.join("cargo");
    fs::create_dir_all(cargo_home.join("bin")).unwrap();
    fs::write(cargo_home.join("bin/orch"), "").unwrap();
    // cargo-binstall is found in another cargo bin directory too
    assert_eq!(
        detect(&cargo_home.join("bin/orch"), Some(&cargo_home), Some(&home)),
        Install::Cargo {
            dir: cargo_home.join("bin"),
            binstall: Some(bin.join("cargo-binstall")),
        }
    );

    let other = root.join("usr/local/bin");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("orch"), "").unwrap();
    assert_eq!(
        detect(&other.join("orch"), Some(&cargo_home), Some(&home)),
        Install::Other(other.join("orch"))
    );
}

#[test]
fn only_an_install_that_takes_an_exact_version_upgrades_itself() {
    let binstall = Install::Cargo {
        dir: "/bin".into(),
        binstall: Some("/bin/cargo-binstall".into()),
    };
    assert_eq!(binstall.manual_for(Some(ASSET_NAME)), None);
    for manual in [
        Install::Brew,
        Install::Cargo {
            dir: "/bin".into(),
            binstall: None,
        },
        Install::Other("/usr/local/bin/orch".into()),
    ] {
        assert!(manual.manual().is_some(), "{manual:?}");
    }
}

#[tokio::test]
async fn a_leader_with_a_peer_above_it_waits_for_the_operator() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    let w = led_by(2, view(2, &v, vec![peer(1, NEW), peer(3, NEW)]));
    assert_eq!(
        u.step(&w, &v, Instant::now()).await,
        Step::Waited(Wait::Leader)
    );
    assert!(calls(&u).is_empty());
}

#[tokio::test]
async fn a_follower_targets_the_leader_version_not_the_highest_peer() {
    let newest = Version(0, 112, 0);
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    let w = view(2, &v, vec![peer(1, NEW), peer(3, newest)]);
    assert_eq!(turn(&w), Ok(NEW));
    assert_eq!(u.step(&w, &v, Instant::now()).await, Step::Restarted);
    assert_eq!(calls(&u), ["upgrade 0.111.0", "restart"]);
}

#[tokio::test]
async fn a_follower_with_no_known_leader_waits() {
    let v = versions(OLD, true);
    let mut u = Upgrader::new(Fake::default());
    let peers = vec![peer(1, NEW), peer(3, NEW)];
    let none = View {
        leader: None,
        ..view(2, &v, peers.clone())
    };
    assert_eq!(
        u.step(&none, &v, Instant::now()).await,
        Step::Waited(Wait::NoLeader)
    );

    // A leader that did not answer has no known version
    let silent = Peer {
        reachable: false,
        version: None,
        ..peer(1, NEW)
    };
    let quiet = View {
        voter: false,
        ..view(2, &v, vec![silent, peer(3, NEW)])
    };
    assert_eq!(
        u.step(&quiet, &v, Instant::now()).await,
        Step::Waited(Wait::NoLeader)
    );
    assert!(calls(&u).is_empty());
}

#[tokio::test]
async fn a_follower_at_or_above_the_leader_version_does_nothing() {
    let mut u = Upgrader::new(Fake::default());
    for mine in [NEW, Version(0, 112, 0)] {
        let v = versions(mine, true);
        let w = view(2, &v, vec![peer(1, NEW)]);
        assert_eq!(
            u.step(&w, &v, Instant::now()).await,
            Step::Waited(Wait::Current)
        );
    }

    assert!(calls(&u).is_empty());
}

#[tokio::test]
async fn a_homebrew_install_never_upgrades_itself() {
    let v = versions(OLD, true);
    let w = view(2, &v, vec![peer(1, NEW)]);
    let mut brew = Upgrader::new(Fake {
        install: Some(Install::Brew),
        ..Fake::default()
    });
    let mut other = Upgrader::new(Fake {
        install: Some(Install::Other("/usr/local/bin/orch".into())),
        ..Fake::default()
    });
    let waited = Step::Waited(Wait::Unsupported);
    assert_eq!(brew.step(&w, &v, Instant::now()).await, waited);
    assert_eq!(other.step(&w, &v, Instant::now()).await, waited);
    assert!(calls(&brew).is_empty());
    assert!(calls(&other).is_empty());
    assert_eq!(v.upgrade_error(), None);
}

#[test]
fn a_peer_that_waits_for_a_manual_upgrade_does_not_hold_the_others() {
    let v = versions(OLD, true);
    let member = |id: NodeId, version: Version, manual: Option<&str>| Member {
        id,
        addr: String::new(),
        voter: true,
        leader: id == 3,
        me: id == 2,
        version: Some(version),
        needs_upgrade: None,
        answered: Some(Answered {
            auto_upgrade: true,
            manual: manual.map(Into::into),
            ..Answered::default()
        }),
        problem: None,
        behind: None,
    };
    let members = [
        member(1, OLD, Some("It was installed with Homebrew")),
        member(2, OLD, None),
        member(3, NEW, None),
    ];
    let w = View::of(2, &v, &members).unwrap();
    assert_eq!(w.leader, Some(3));
    assert!(!w.peers[0].auto_upgrade);
    assert_eq!(turn(&w), Ok(NEW));
}

const ASSET_NAME: &str = "orch-x86_64-unknown-linux-gnu";

/// A staged download, the path it replaces, and a checksums file in the release's own format
fn staged(content: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join(".orch-upgrade");
    fs::create_dir(&staging).unwrap();
    let new = staging.join("orch");
    fs::write(&new, content).unwrap();
    let dest = dir.path().join("orch");
    fs::write(&dest, b"old binary").unwrap();
    (dir, new, dest)
}

fn checksums_for(hash: &str) -> String {
    format!(
        "{}  orch-arm64/orch-arm64\n{hash}  {ASSET_NAME}/{ASSET_NAME}\n",
        "0".repeat(64)
    )
}

#[test]
fn a_download_that_matches_its_checksum_replaces_the_binary() {
    let (_dir, new, dest) = staged(b"new binary");
    let hash = sha256_file(&new).unwrap();

    install_checked(&new, &dest, &checksums_for(&hash), ASSET_NAME).unwrap();

    assert_eq!(fs::read(&dest).unwrap(), b"new binary");
    assert!(!new.exists());
}

#[test]
fn a_download_that_does_not_match_keeps_the_old_binary() {
    let (_dir, new, dest) = staged(b"tampered binary");
    let other = "a".repeat(64);

    let err = install_checked(&new, &dest, &checksums_for(&other), ASSET_NAME).unwrap_err();

    assert!(matches!(&err, UpgradeError::Failed(m) if m.contains("checksum mismatch")));
    assert_eq!(fs::read(&dest).unwrap(), b"old binary");
}

#[test]
fn a_release_without_a_checksum_for_this_machine_keeps_the_old_binary() {
    let (_dir, new, dest) = staged(b"new binary");
    let only_arm = format!("{}  orch-arm64/orch-arm64\n", "0".repeat(64));

    for checksums in [only_arm.as_str(), "", "<html>Not Found</html>"] {
        let err = install_checked(&new, &dest, checksums, ASSET_NAME).unwrap_err();
        assert!(matches!(&err, UpgradeError::Failed(m) if m.contains("no checksum")));
    }
    assert_eq!(fs::read(&dest).unwrap(), b"old binary");
}

#[test]
fn a_checksum_line_is_matched_by_file_name_and_must_be_a_sha256() {
    let hash = "b".repeat(64);

    assert_eq!(
        listed_hash(&checksums_for(&hash), ASSET_NAME),
        Some(hash.as_str())
    );
    // `sha256sum -b` marks the path with a star
    assert_eq!(
        listed_hash(&format!("{hash} *{ASSET_NAME}"), ASSET_NAME),
        Some(hash.as_str())
    );
    // A name that only starts the same is another file
    assert_eq!(
        listed_hash(&format!("{hash}  {ASSET_NAME}.sig"), ASSET_NAME),
        None
    );
    assert_eq!(
        listed_hash(&format!("abc123  {ASSET_NAME}"), ASSET_NAME),
        None
    );
}

#[test]
fn the_staging_directory_replaces_one_a_killed_upgrade_left() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join(".orch-upgrade");
    fs::create_dir(&left).unwrap();
    fs::write(left.join("orch"), b"half a download").unwrap();

    let staging = Staging::create(dir.path()).unwrap();
    assert!(!staging.0.join("orch").exists());

    let path = staging.0.clone();
    drop(staging);
    assert!(!path.exists());
}

#[test]
fn the_checksums_come_from_the_release_of_the_exact_version() {
    assert_eq!(
        checksums_url(NEW),
        "https://github.com/gabrielkoerich/orch/releases/download/v0.111.0/checksums.txt"
    );
}

#[test]
fn a_cargo_install_with_no_release_binary_waits_for_the_operator() {
    let cargo = Install::Cargo {
        dir: PathBuf::from("/home/u/.cargo/bin"),
        binstall: Some(PathBuf::from("/home/u/.cargo/bin/cargo-binstall")),
    };

    assert_eq!(cargo.manual_for(Some(ASSET_NAME)), None);
    // Reported at startup like any install with no command, so the leader tells the operator
    assert_eq!(
        cargo.manual_for(None).as_deref(),
        Some("The releases have no binary for this machine")
    );
    // The other reasons do not depend on the binary
    assert!(
        Install::Brew
            .manual_for(None)
            .is_some_and(|m| m.contains("Homebrew"))
    );
}

#[test]
fn binstall_takes_only_the_release_binary() {
    let args = binstall_args(Path::new("/stage"), NEW);
    let at = args
        .iter()
        .position(|a| a == "--disable-strategies")
        .unwrap();

    assert_eq!(args[at + 1], "quick-install,compile");
}

#[test]
fn the_staging_directory_never_deletes_through_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join("kept");
    fs::create_dir(&kept).unwrap();
    fs::write(kept.join("file"), b"keep me").unwrap();
    symlink(&kept, dir.path().join(".orch-upgrade")).unwrap();

    let staging = Staging::create(dir.path()).unwrap();

    assert_eq!(fs::read(kept.join("file")).unwrap(), b"keep me");
    assert!(staging.0.is_dir());
    assert!(!staging.0.is_symlink());
}

#[test]
fn a_wait_is_reported_only_when_the_node_is_behind_and_could_upgrade() {
    for quiet in [Wait::Off, Wait::Leader, Wait::Current, Wait::Unsupported] {
        assert_eq!(quiet.report(true), None, "{quiet:?}");
    }

    let unreachable = Wait::VoterUnreachable(7).report(false).unwrap();
    assert_eq!(
        (unreachable.kind.as_str(), unreachable.node),
        ("voter_unreachable", Some(7))
    );
    let sessions = Wait::Sessions(2).report(false).unwrap();
    assert_eq!(
        (sessions.kind.as_str(), sessions.count),
        ("sessions", Some(2))
    );
    assert_eq!(Wait::Behind(3).report(false).unwrap().node, Some(3));
    assert_eq!(Wait::Backoff.report(false).unwrap().kind, "backoff");
}

#[test]
fn a_current_node_with_no_leader_reports_nothing() {
    // The check stops at "no leader" before it compares versions, as in every election
    let current = versions(NEW, true);
    assert!(!knows_newer(&current, NEW));
    assert_eq!(Wait::NoLeader.report(knows_newer(&current, NEW)), None);

    // A peer on a newer version is this node's own evidence that it is behind
    let behind = versions(OLD, true);
    behind.saw_peer(NEW);
    assert!(knows_newer(&behind, OLD));
    assert_eq!(
        Wait::NoLeader
            .report(knows_newer(&behind, OLD))
            .unwrap()
            .kind,
        "no_leader"
    );
}

#[test]
fn the_wait_reason_changes_once_and_an_unknown_kind_still_parses() {
    let v = versions(OLD, true);
    let wait = Wait::VoterUnreachable(7).report(true);

    assert!(v.set_upgrade_wait(wait.clone()));
    // The same reason at the next check is not a change, so it is logged once
    assert!(!v.set_upgrade_wait(wait.clone()));
    assert_eq!(v.upgrade_wait(), wait);
    assert!(v.set_upgrade_wait(None));

    // A session count that moves is the same reason, and the new count is kept
    assert!(v.set_upgrade_wait(Wait::Sessions(1).report(true)));
    assert!(!v.set_upgrade_wait(Wait::Sessions(2).report(true)));
    assert_eq!(v.upgrade_wait().unwrap().count, Some(2));

    // An older node reads a reason it has no name for, and a hello without the field
    let newer: WaitReport = serde_json::from_str(r#"{"kind":"disk_full","extra":1}"#).unwrap();
    assert_eq!(newer.kind, "disk_full");
    let hello: Hello = serde_json::from_str(r#"{"name":"n","id":1,"witness":false}"#).unwrap();
    assert_eq!(hello.upgrade_wait, None);
}
