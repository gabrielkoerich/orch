//! tmux channel — bridges agent sessions to the transport layer.
//!
//! This is the key channel for live session streaming:
//! - Captures pane output via `tmux capture-pane`
//! - Streams output chunks through the transport broadcast
//! - Accepts input via `tmux send-keys`
//!
//! Users can watch agent sessions in real-time from any connected channel,
//! and even join/intervene by sending input through the transport.

use super::{Channel, IncomingMessage, OutgoingMessage};
use crate::channels::transport::Transport;
use crate::sys::cmd::CommandErrorContext;
use crate::sys::tmux;
use async_trait::async_trait;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Receiver;

pub struct TmuxChannel {
    /// Shared transport for pushing output
    transport: Option<Arc<Transport>>,
}

impl Debug for TmuxChannel {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TmuxChannel")
            .field("has_transport", &self.transport.is_some())
            .finish()
    }
}

impl TmuxChannel {
    pub fn with_transport(transport: Arc<Transport>) -> Self {
        Self {
            transport: Some(transport),
        }
    }
}

#[async_trait]
impl Channel for TmuxChannel {
    fn name(&self) -> &'static str {
        "tmux"
    }

    async fn start(&self) -> anyhow::Result<Receiver<IncomingMessage>> {
        let (_tx, rx) = mpsc::channel(64);
        tracing::info!("tmux channel started");

        // Output streaming is handled by CaptureService now.
        // The transport-backed capture loop has been removed to avoid duplicate output.
        if self.transport.is_none() {
            tracing::warn!("tmux channel started without transport - output streaming disabled");
        }

        Ok(rx)
    }

    async fn send(&self, msg: &OutgoingMessage) -> anyhow::Result<()> {
        // Send input to a tmux session via send-keys
        let session = &msg.thread_id; // thread_id = tmux session name
        send_keys(session, &msg.body).await
    }

    async fn health_check(&self) -> anyhow::Result<()> {
        // Check if tmux server is running
        let output = tmux::default_server()
            .command()
            .args(["list-sessions"])
            .output_with_context()
            .await?;
        if !output.status.success() {
            anyhow::bail!("tmux server not running");
        }
        Ok(())
    }
}

/// Send keystrokes to a tmux session.
pub async fn send_keys(session: &str, text: &str) -> anyhow::Result<()> {
    Ok(tmux::default_server().send_keys(session, text).await?)
}

/// Capture the whole history of a tmux pane. A session that is gone is an error here, which
/// is how the capture service learns that a session ended
pub async fn capture_pane(session: &str) -> anyhow::Result<String> {
    let output = tmux::default_server()
        .command()
        .args(["capture-pane", "-t", session, "-p", "-S", "-"])
        .output_with_context()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("tmux capture-pane failed: {stderr}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// List active tmux sessions matching the orch- prefix.
pub async fn list_orch_sessions() -> anyhow::Result<Vec<String>> {
    let sessions = tmux::default_server().list().await?;
    Ok(sessions.into_iter().map(|session| session.name).collect())
}

/// Check if a tmux session is dead (no longer exists).
///
/// Used by the capture service to detect ended sessions and send
/// final output chunks.
pub async fn is_session_dead(session: &str) -> bool {
    !tmux::default_server().exists(session).await
}

// Capture loop removed — output streaming handled by CaptureService.
