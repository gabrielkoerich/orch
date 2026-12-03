//! `orch notify` — send a Telegram message from the command line.
//!
//! Allows agents (and humans) to send Telegram messages directly by running:
//!
//! ```bash
//! orch notify "Job completed successfully"
//! orch notify --target 602365815 "Job failed: backup.sh exited with code 1"
//! orch notify --from backup "Backup finished"
//! ```
//!
//! The `--target` flag overrides the `channels.telegram.chat_id` from config.
//! If both are absent, the command returns an error.

use std::future::Future;

use tokio::process::Command;
use tokio::task;

use crate::channels::telegram::TelegramChannel;
use crate::channels::{Channel, OutgoingMessage};
use crate::config;
use crate::security::secret_ref;
use crate::store::cluster::discovery;

const TOKEN_KEY: &str = "channels.telegram.bot_token";

/// Who a message names in front of its text
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sender {
    /// The node name when the config has a `cluster` section, else nothing
    Default,
    /// The node name, also without a `cluster` section
    Node,
    /// A name the caller gives, in place of the node name
    Named(String),
    /// Nothing, also with a `cluster` section
    Nobody,
}

/// Send a Telegram notification message.
///
/// # Arguments
///
/// * `message` — the text to send
/// * `target`  — optional chat_id override; falls back to `channels.telegram.chat_id`
/// * `sender`  — who the message names in front of its text
pub async fn send(message: &str, target: Option<&str>, sender: &Sender) -> anyhow::Result<()> {
    let token = bot_token().await?;

    // Resolve chat_id: --target arg → config default
    let chat_id: Option<String> = target
        .map(ToString::to_string)
        .or_else(|| config::get("channels.telegram.chat_id").ok());

    if chat_id.is_none() {
        anyhow::bail!(
            "No Telegram chat_id configured.\n\
             Use --target <chat_id> or set `channels.telegram.chat_id` in ~/.orch/config.yml"
        );
    }

    let name = sender_name(
        sender,
        in_cluster(),
        node_name(tailscale_name(), hostname()),
    )
    .await;

    // Build the channel with the resolved chat_id
    let channel = TelegramChannel::new(token, chat_id.clone())?;

    // The channel escapes HTML in the body, the name included
    let msg = OutgoingMessage {
        thread_id: chat_id.unwrap_or_default(),
        body: text(message, name.as_deref()),
        reply_to: None,
        metadata: serde_json::Value::Null,
        topic_id: None,
    };

    channel.send(&msg).await?;

    println!("Telegram message sent.");
    Ok(())
}

/// The token through the same reference forms as the service, from the global config only
async fn bot_token() -> anyhow::Result<String> {
    let raw = config::get_global(TOKEN_KEY)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Telegram bot token not configured.\n\
                 Set `{TOKEN_KEY}` in ~/.orch/config.yml"
            )
        })?;
    let token =
        task::spawn_blocking(move || secret_ref::resolve_for("orch notify", TOKEN_KEY, &raw))
            .await?
            .map_err(|e| e.context(format!("could not read {TOKEN_KEY}")))?;
    anyhow::ensure!(!token.is_empty(), "{TOKEN_KEY} resolved to an empty value");
    Ok(token)
}

fn in_cluster() -> bool {
    config::get_global("cluster").is_ok_and(|v| !v.trim().is_empty())
}

/// The name in front of the message. `node` runs only when the name is the node's
async fn sender_name(
    sender: &Sender,
    cluster: bool,
    node: impl Future<Output = Option<String>>,
) -> Option<String> {
    match sender {
        Sender::Node => node.await,
        Sender::Default if cluster => node.await,
        Sender::Named(name) => Some(name.clone()),
        Sender::Default | Sender::Nobody => None,
    }
}

fn text(message: &str, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("[{name}] {message}"),
        None => message.to_string(),
    }
}

/// The cluster's name for this machine, or the hostname when Tailscale does not answer
async fn node_name(
    tailscale: impl Future<Output = anyhow::Result<String>>,
    hostname: impl Future<Output = Option<String>>,
) -> Option<String> {
    match tailscale.await {
        Ok(name) if !name.is_empty() => Some(name),
        _ => hostname.await,
    }
}

async fn tailscale_name() -> anyhow::Result<String> {
    Ok(discovery::status().await?.me.name)
}

async fn hostname() -> Option<String> {
    let out = Command::new("hostname").output().await.ok()?;
    let name = String::from_utf8_lossy(&out.stdout);
    let name = name.trim().split('.').next()?.to_ascii_lowercase();
    (out.status.success() && !name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::fs;
    use std::fs::Permissions;
    use std::future;
    use std::future::Ready;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::channels::html_escape;

    /// A home whose global config holds `yaml`
    fn home_with(yaml: &str) -> TempDir {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.yml"), yaml).unwrap();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        home
    }

    /// A fake `passbox` first on PATH that prints `script`'s output
    fn fake_passbox(dir: &Path, script: &str) {
        let path = dir.join("passbox");
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", dir.display(), env::var("PATH").unwrap_or_default());
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("PATH", path) };
    }

    fn named(name: &str) -> Ready<anyhow::Result<String>> {
        future::ready(Ok(name.to_string()))
    }

    fn no_tailscale() -> Ready<anyhow::Result<String>> {
        future::ready(Err(anyhow::anyhow!("tailscale is not installed")))
    }

    fn host(name: Option<&str>) -> Ready<Option<String>> {
        future::ready(name.map(ToString::to_string))
    }

    async fn message(sender: Sender, cluster: bool) -> String {
        let node = node_name(named("node-a"), host(None));
        let name = sender_name(&sender, cluster, node).await;
        text("Backup finished", name.as_deref())
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn a_plain_token_is_used_as_written() {
        let _home = home_with("channels:\n  telegram:\n    bot_token: '123:plain'\n");
        assert_eq!(bot_token().await.unwrap(), "123:plain");
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn an_env_token_reads_the_variable() {
        let _home =
            home_with("channels:\n  telegram:\n    bot_token: '${ORCH_NOTIFY_TEST_TOKEN}'\n");
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_NOTIFY_TEST_TOKEN", "123:env") };
        assert_eq!(bot_token().await.unwrap(), "123:env");
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn a_passbox_token_names_orch_notify_and_the_key() {
        let _home = home_with("channels:\n  telegram:\n    bot_token: 'passbox:orch/telegram'\n");
        let bin = tempfile::tempdir().unwrap();
        fake_passbox(
            bin.path(),
            r#"[ "$1 $2 $3" = "exec --stdin orch/telegram" ] && printf '123:passbox|%s\n' "$PASSBOX_AGENT""#,
        );
        assert_eq!(
            bot_token().await.unwrap(),
            "123:passbox|orch notify (channels.telegram.bot_token)"
        );
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn a_failed_passbox_read_names_the_key_and_not_the_reference_text() {
        let _home = home_with("channels:\n  telegram:\n    bot_token: 'passbox:orch/telegram'\n");
        let bin = tempfile::tempdir().unwrap();
        fake_passbox(bin.path(), "echo 'error: denied' >&2; exit 1");
        let err = format!("{:#}", bot_token().await.unwrap_err());
        assert!(
            err.contains("could not read channels.telegram.bot_token"),
            "{err}"
        );
    }

    #[test]
    #[serial_test::serial(orch_home)]
    fn a_cluster_section_is_read_from_the_global_config() {
        let _home = home_with("cluster:\n  secret: s\n  voters: [node-a]\n");
        assert!(in_cluster());
        let _home = home_with("channels:\n  telegram:\n    chat_id: '1'\n");
        assert!(!in_cluster());
    }

    #[tokio::test]
    async fn no_cluster_and_no_option_leaves_the_message_unchanged() {
        assert_eq!(message(Sender::Default, false).await, "Backup finished");
    }

    #[tokio::test]
    async fn a_cluster_names_the_node() {
        assert_eq!(
            message(Sender::Default, true).await,
            "[node-a] Backup finished"
        );
    }

    #[tokio::test]
    async fn from_node_names_the_node_without_a_cluster() {
        assert_eq!(
            message(Sender::Node, false).await,
            "[node-a] Backup finished"
        );
    }

    #[tokio::test]
    async fn from_replaces_the_node_name() {
        let sender = Sender::Named("backup".into());
        assert_eq!(message(sender, true).await, "[backup] Backup finished");
    }

    #[tokio::test]
    async fn no_from_drops_the_name_in_a_cluster() {
        assert_eq!(message(Sender::Nobody, true).await, "Backup finished");
    }

    #[test]
    fn a_name_goes_through_the_channel_escaping() {
        let body = text("a & b", Some("<x&y>"));
        assert_eq!(html_escape(&body), "[&lt;x&amp;y&gt;] a &amp; b");
    }

    #[tokio::test]
    async fn an_unreadable_node_name_falls_back_to_the_hostname() {
        assert_eq!(
            node_name(no_tailscale(), host(Some("box")))
                .await
                .as_deref(),
            Some("box")
        );
        assert_eq!(
            node_name(named(""), host(Some("box"))).await.as_deref(),
            Some("box")
        );
        assert_eq!(node_name(no_tailscale(), host(None)).await, None);
    }
}
