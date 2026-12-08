//! Finds the other orch nodes on the tailnet from `tailscale status --json`

use std::collections::HashMap;
use std::fmt;
use std::iter;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::time;

use super::NodeId;
use crate::sys::cmd::CommandErrorContext;

const FAILURE_DETAIL_MAX_BYTES: usize = 300;

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "Self")]
    me: Peer,
    #[serde(rename = "Peer", default)]
    peers: HashMap<String, Peer>,
}

#[derive(Deserialize)]
struct Peer {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    ips: Vec<String>,
    #[serde(rename = "Online", default)]
    online: bool,
}

/// A machine on the tailnet, by node name and Tailscale IPv4
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub name: String,
    pub ip: String,
    pub online: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tailnet {
    pub me: Host,
    /// Every peer, online or not, sorted by name. A voter that is down still has an address
    pub peers: Vec<Host>,
}

impl Tailnet {
    /// The address of a machine by node name, this one included
    pub fn ip_of(&self, name: &str) -> Option<&str> {
        self.all_named(name).first().map(|h| h.ip.as_str())
    }

    /// Every machine with this node name, this one included
    pub fn all_named(&self, name: &str) -> Vec<&Host> {
        iter::once(&self.me)
            .chain(&self.peers)
            .filter(|h| h.name == name)
            .collect()
    }
}

/// The first label of the MagicDNS name. `HostName` can hold spaces, like "m1 max"
fn node_name(dns_name: &str) -> String {
    dns_name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn host(peer: &Peer) -> Option<Host> {
    let name = node_name(&peer.dns_name);
    let ip = peer.ips.iter().find(|ip| ip.contains('.'))?.clone();
    (!name.is_empty()).then_some(Host {
        name,
        ip,
        online: peer.online,
    })
}

/// The MagicDNS suffix after the first label, which names the tailnet
fn tailnet_suffix(dns_name: &str) -> &str {
    dns_name
        .split_once('.')
        .map(|(_, rest)| rest)
        .unwrap_or_default()
}

/// Only machines of this tailnet. A device shared in from another tailnet has another suffix
pub fn parse(json: &str) -> anyhow::Result<Tailnet> {
    let status: Status = serde_json::from_str(json)?;
    let me = host(&status.me)
        .ok_or_else(|| anyhow::anyhow!("tailscale reports no name or IPv4 for this machine"))?;
    let suffix = tailnet_suffix(&status.me.dns_name).to_ascii_lowercase();
    let mut peers: Vec<Host> = status
        .peers
        .values()
        .filter(|p| tailnet_suffix(&p.dns_name).eq_ignore_ascii_case(&suffix))
        .filter_map(host)
        .collect();
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Tailnet { me, peers })
}

pub async fn status() -> anyhow::Result<Tailnet> {
    let out = time::timeout(
        Duration::from_secs(5),
        Command::new("tailscale")
            .args(["status", "--json"])
            .kill_on_drop(true)
            .output_with_context(),
    )
    .await??;
    anyhow::ensure!(
        out.status.success(),
        "{}",
        failure_message(&out.status, &out.stdout, &out.stderr)
    );
    parse(&String::from_utf8_lossy(&out.stdout))
}

/// The macOS CLI writes its failure to stdout, so an empty stderr falls back to stdout
fn failure_message(status: &dyn fmt::Display, stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stdout = stdout.trim();
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    let backend = serde_json::from_str::<Value>(stdout)
        .ok()
        .and_then(|v| v.get("BackendState")?.as_str().map(str::to_owned))
        .filter(|state| !state.is_empty());
    let mut msg = match backend {
        Some(state) => format!("tailscale status failed ({status}), backend state {state}"),
        None => format!("tailscale status failed ({status})"),
    };
    let detail = if stderr.is_empty() { stdout } else { stderr };
    if !detail.is_empty() {
        msg.push_str(": ");
        msg.push_str(capped(detail, FAILURE_DETAIL_MAX_BYTES));
    }
    msg
}

fn capped(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let end = (0..=max)
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    &text[..end]
}

/// A stable id from the node name, so a reinstall of orch keeps its Raft id
pub fn node_id(name: &str) -> NodeId {
    let digest = Sha256::digest(name.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = r#"{
        "Self": {"HostName": "m4", "DNSName": "m4.tail0.ts.net.", "TailscaleIPs": ["100.1.1.4", "fd7a::4"], "Online": true},
        "Peer": {
            "a": {"HostName": "m1 max", "DNSName": "m1-max.tail0.ts.net.", "TailscaleIPs": ["100.1.1.1"], "Online": true},
            "b": {"HostName": "legion", "DNSName": "Legion.tail0.ts.net.", "TailscaleIPs": ["fd7a::2", "100.1.1.2"], "Online": true},
            "c": {"HostName": "localhost", "DNSName": "phone.tail0.ts.net.", "TailscaleIPs": ["100.1.1.9"], "Online": false},
            "d": {"HostName": "odd", "DNSName": "", "TailscaleIPs": ["100.1.1.8"], "Online": true},
            "e": {"HostName": "legion", "DNSName": "legion.other.ts.net.", "TailscaleIPs": ["100.9.9.9"], "Online": true}
        }
    }"#;

    #[test]
    fn parse_names_hosts_by_dns_label_and_keeps_ipv4_peers_with_their_state() {
        let t = parse(STATUS).unwrap();
        assert_eq!(
            t.me,
            Host {
                name: "m4".into(),
                ip: "100.1.1.4".into(),
                online: true,
            }
        );
        let names: Vec<(&str, &str, bool)> = t
            .peers
            .iter()
            .map(|h| (h.name.as_str(), h.ip.as_str(), h.online))
            .collect();
        assert_eq!(
            names,
            [
                ("legion", "100.1.1.2", true),
                ("m1-max", "100.1.1.1", true),
                ("phone", "100.1.1.9", false)
            ]
        );
        assert_eq!(t.ip_of("m4"), Some("100.1.1.4"));
        assert_eq!(t.ip_of("phone"), Some("100.1.1.9"));
        assert_eq!(t.ip_of("nowhere"), None);
    }

    #[test]
    fn node_id_is_stable_and_distinct() {
        assert_eq!(node_id("legion"), node_id("legion"));
        assert_ne!(node_id("legion"), node_id("m1-max"));
        // Pinned, so a change of hash would show here before it renumbers a live cluster
        assert_eq!(
            node_id("m4"),
            u64::from_be_bytes(Sha256::digest(b"m4")[..8].try_into().unwrap())
        );
    }

    #[test]
    fn failure_message_uses_stdout_when_stderr_is_empty() {
        let msg = failure_message(
            &"exit status: 1",
            b"The Tailscale CLI failed to start: Failed to load preferences.\n",
            b"",
        );
        assert_eq!(
            msg,
            "tailscale status failed (exit status: 1): The Tailscale CLI failed to start: Failed to load preferences."
        );
    }

    #[test]
    fn failure_message_names_the_backend_state_from_json() {
        let msg = failure_message(&"exit status: 1", br#"{"BackendState": "NeedsLogin"}"#, b"");
        assert!(
            msg.starts_with("tailscale status failed (exit status: 1), backend state NeedsLogin: "),
            "{msg}"
        );
    }

    #[test]
    fn failure_message_prefers_stderr_and_caps_long_output() {
        let msg = failure_message(&"exit status: 2", b"ignored", b"daemon not running");
        assert_eq!(
            msg,
            "tailscale status failed (exit status: 2): daemon not running"
        );
        let long = "é".repeat(400);
        let msg = failure_message(&"exit status: 1", long.as_bytes(), b"");
        let detail = msg
            .strip_prefix("tailscale status failed (exit status: 1): ")
            .unwrap();
        assert_eq!(detail.len(), FAILURE_DETAIL_MAX_BYTES);
    }

    #[test]
    fn parse_rejects_a_machine_without_ipv4() {
        let json = r#"{"Self": {"DNSName": "m4.t.ts.net.", "TailscaleIPs": ["fd7a::4"]}}"#;
        assert!(parse(json).is_err());
    }
}
