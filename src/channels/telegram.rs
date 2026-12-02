//! Telegram channel — receives commands and streams agent output.
//!
//! Uses the Telegram Bot API to receive commands and stream agent output.

use super::access::Access;
use super::{Channel, IncomingMessage, OutgoingMessage, Poller, html_escape};
use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::fmt::Write as _;
use std::mem;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Receiver;
use tokio::time;

const TELEGRAM_LONG_POLL_TIMEOUT_SECS: u64 = 30;
const TELEGRAM_HTTP_TIMEOUT_SECS: u64 = TELEGRAM_LONG_POLL_TIMEOUT_SECS + 15;
const TELEGRAM_MAX_RETRIES: u32 = 3;
const _: () = assert!(
    TELEGRAM_HTTP_TIMEOUT_SECS > TELEGRAM_LONG_POLL_TIMEOUT_SECS,
    "the HTTP timeout must outlast the long poll"
);

/// Escape text for Telegram HTML parse_mode.
///
/// Telegram's HTML parser is strict: bare `<`, `>`, or `&` cause
/// "can't parse entities" errors. This function escapes those characters.
// Telegram refuses a message over 4096 characters, so parts stay below it with room to spare
const MAX_MESSAGE_CHARS: usize = 4000;

/* Split plain text into parts whose escaped form fits one message. It breaks at line ends, and
hard-splits only a line too long by itself. Splitting before escaping means no part can cut an
entity such as `&amp;` in half */
fn split_for_telegram(text: &str, max: usize) -> Vec<String> {
    let size = |s: &str| html_escape(s).chars().count();
    let mut parts = Vec::new();
    let mut current = String::new();
    for line in text.split_inclusive('\n') {
        if !current.is_empty() && size(&current) + size(line) > max {
            parts.push(mem::take(&mut current));
        }
        if size(line) <= max {
            current.push_str(line);
            continue;
        }

        for c in line.chars() {
            let mut buf = [0u8; 4];
            let c = c.encode_utf8(&mut buf);
            if size(&current) + size(c) > max {
                parts.push(mem::take(&mut current));
            }
            current.push_str(c);
        }
    }
    if !current.is_empty() || parts.is_empty() {
        parts.push(current);
    }
    parts
}

fn is_preformatted_html(msg: &OutgoingMessage) -> bool {
    msg.metadata
        .get("preformatted_html")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

pub struct TelegramChannel {
    pub token: String,
    pub client: Client,
    pub chat_id: Option<String>,
    pub allowed_user_ids: Vec<String>,
    pub offset: Arc<Mutex<i64>>,
    poller: Poller,
}

impl Debug for TelegramChannel {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramChannel")
            .field("chat_id", &self.chat_id)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct TelegramUser {
    id: i64,
    first_name: String,
    #[serde(default)]
    username: Option<String>,
}

#[derive(Deserialize)]
struct TelegramMessage {
    message_id: i64,
    from: Option<TelegramUser>,
    chat: TelegramChat,
    text: Option<String>,
    date: i64,
    #[serde(default)]
    message_thread_id: Option<i64>,
}

#[derive(Deserialize)]
struct TelegramChat {
    id: i64,
}

#[derive(Deserialize)]
struct CallbackQuery {
    id: String,
    from: TelegramUser,
    message: Option<TelegramMessage>,
    data: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    #[serde(rename = "update_id")]
    id: i64,
    message: Option<TelegramMessage>,
    callback_query: Option<CallbackQuery>,
}

#[derive(Deserialize)]
struct GetUpdatesResponse {
    ok: bool,
    result: Vec<Update>,
}

impl TelegramChannel {
    pub fn new(token: String, chat_id: Option<String>) -> anyhow::Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(TELEGRAM_HTTP_TIMEOUT_SECS))
            .build()
            .context("failed to build HTTP client")?;

        Ok(Self {
            token,
            client,
            chat_id,
            allowed_user_ids: Vec::new(),
            offset: Arc::new(Mutex::new(0)),
            poller: Poller::default(),
        })
    }

    /// User IDs allowed to send commands. With none, every incoming message is dropped
    #[must_use]
    pub fn with_allowed_users(mut self, user_ids: Vec<String>) -> Self {
        self.allowed_user_ids = user_ids;
        self
    }

    fn api_url(&self, method: &str) -> String {
        format!("https://api.telegram.org/bot{}/{}", self.token, method)
    }

    async fn get_updates(&self, offset: i64) -> anyhow::Result<Vec<Update>> {
        let url = self.api_url("getUpdates");

        let params = serde_json::json!({
            "offset": offset,
            "timeout": TELEGRAM_LONG_POLL_TIMEOUT_SECS,
            "allowed_updates": ["message", "callback_query"]
        });

        for attempt in 0..TELEGRAM_MAX_RETRIES {
            let response = match self
                .client
                .post(&url)
                .json(&params)
                .send()
                .await
                .map_err(reqwest::Error::without_url)
            {
                Ok(r) => r,
                Err(e) => {
                    if attempt + 1 < TELEGRAM_MAX_RETRIES {
                        time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    anyhow::bail!(
                        "telegram getUpdates failed after {TELEGRAM_MAX_RETRIES} attempts: {e}",
                    );
                }
            };

            if !response.status().is_success() {
                let body = response.text().await.unwrap_or_default();
                anyhow::bail!("telegram API error: {body}");
            }

            let updates: GetUpdatesResponse =
                response.json().await.map_err(reqwest::Error::without_url)?;

            if !updates.ok {
                anyhow::bail!("telegram API returned ok=false");
            }

            return Ok(updates.result);
        }

        anyhow::bail!("telegram getUpdates failed after {TELEGRAM_MAX_RETRIES} attempts");
    }

    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        topic_id: Option<i64>,
    ) -> anyhow::Result<()> {
        for part in split_for_telegram(text, MAX_MESSAGE_CHARS) {
            self.send_formatted_message(chat_id, &html_escape(&part), topic_id)
                .await?;
        }
        Ok(())
    }

    async fn send_formatted_message(
        &self,
        chat_id: i64,
        text: &str,
        topic_id: Option<i64>,
    ) -> anyhow::Result<()> {
        let url = self.api_url("sendMessage");

        // Use HTML parse mode. Callers must ensure text is properly escaped
        // (send_message escapes automatically; send_formatted_message expects
        // pre-escaped/pre-formatted input from TaskNotification::format_telegram).
        let mut params = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML"
        });
        if let Some(tid) = topic_id {
            params["message_thread_id"] = serde_json::json!(tid);
        }

        let response = self
            .client
            .post(&url)
            .json(&params)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("telegram API error: {body}");
        }

        Ok(())
    }

    pub async fn send_inline_keyboard(
        &self,
        chat_id: i64,
        topic_id: Option<i64>,
        text: &str,
        buttons: &[(String, String)], // (label, callback_data)
    ) -> anyhow::Result<i64> {
        let keyboard: Vec<Vec<serde_json::Value>> = buttons
            .iter()
            .map(|(label, data)| {
                vec![serde_json::json!({
                    "text": label,
                    "callback_data": data
                })]
            })
            .collect();

        let mut params = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "reply_markup": { "inline_keyboard": keyboard }
        });
        if let Some(tid) = topic_id {
            params["message_thread_id"] = serde_json::json!(tid);
        }

        let url = self.api_url("sendMessage");
        let response = self
            .client
            .post(&url)
            .json(&params)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("telegram API error: {body}");
        }
        let result: serde_json::Value =
            response.json().await.map_err(reqwest::Error::without_url)?;
        let message_id = result["result"]["message_id"].as_i64().unwrap_or(0);
        Ok(message_id)
    }

    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        let url = self.api_url("answerCallbackQuery");
        let params = serde_json::json!({
            "callback_query_id": callback_query_id,
            "text": text
        });
        let response = self
            .client
            .post(&url)
            .json(&params)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("telegram API error: {body}");
        }
        Ok(())
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }

    async fn start(&self) -> anyhow::Result<Receiver<IncomingMessage>> {
        let (tx, rx) = mpsc::channel(64);
        let token = self.token.clone();
        let client = self.client.clone();
        let chat_id = self.chat_id.clone();
        let access = Access::new(chat_id.clone(), self.allowed_user_ids.clone());
        access.warn_if_closed("telegram");
        let allowed_user_ids = self.allowed_user_ids.clone();
        let offset = Arc::clone(&self.offset);

        let token_fingerprint = {
            let mut hasher = Sha256::new();
            hasher.update(token.as_bytes());
            let hash = hasher.finalize();
            let hex = hash[..8].iter().fold(String::new(), |mut hex, b| {
                let _ = write!(hex, "{b:02x}");
                hex
            });
            format!("sha256:{hex}")
        };

        tracing::info!(token_fingerprint = %token_fingerprint, "telegram channel started");

        // Create a single TelegramChannel instance to reuse for all API calls
        let channel = TelegramChannel {
            token,
            client,
            chat_id,
            allowed_user_ids,
            offset: Arc::clone(&offset),
            poller: Poller::default(),
        };

        let poll = tokio::spawn(async move {
            const POLL_BACKOFF_BASE: Duration = Duration::from_secs(5);
            const POLL_BACKOFF_CAP: Duration = Duration::from_secs(60);
            let mut backoff = POLL_BACKOFF_BASE;

            loop {
                let current_offset = {
                    let off = offset.lock().await;
                    *off
                };

                let updates = match channel.get_updates(current_offset).await {
                    Ok(u) => u,
                    Err(e) => {
                        tracing::warn!(
                            ?e,
                            backoff_secs = backoff.as_secs(),
                            "failed to get telegram updates"
                        );
                        time::sleep(backoff).await;
                        backoff = (backoff * 2).min(POLL_BACKOFF_CAP);
                        continue;
                    }
                };
                backoff = POLL_BACKOFF_BASE;

                let has_updates = !updates.is_empty();

                for update in updates {
                    // Update offset
                    {
                        let mut off = offset.lock().await;
                        if update.id + 1 > *off {
                            *off = update.id + 1;
                        }
                    }

                    // Handle callback queries
                    if let Some(cb) = update.callback_query {
                        let cb_chat = cb.message.as_ref().map(|m| m.chat.id.to_string());
                        if !cb_chat
                            .as_deref()
                            .is_some_and(|c| access.allows(c, &cb.from.id.to_string()))
                        {
                            tracing::warn!(chat = ?cb_chat, user = cb.from.id, "dropping telegram callback from unauthorized sender");
                            continue;
                        }
                        let chat_id_val = cb
                            .message
                            .as_ref()
                            .map(|m| m.chat.id.to_string())
                            .unwrap_or_default();
                        let topic_id = cb
                            .message
                            .as_ref()
                            .and_then(|m| m.message_thread_id)
                            .map(|id| id.to_string());
                        let author = cb
                            .from
                            .username
                            .clone()
                            .unwrap_or(cb.from.first_name.clone());
                        let body = cb.data.clone().unwrap_or_default();
                        let msg_id = cb
                            .message
                            .as_ref()
                            .map(|m| m.message_id.to_string())
                            .unwrap_or_default();
                        let msg_date = cb.message.as_ref().map_or(0, |m| m.date);

                        let incoming = IncomingMessage {
                            channel: "telegram".to_string(),
                            id: msg_id,
                            thread_id: chat_id_val,
                            author,
                            body,
                            timestamp: DateTime::from_timestamp(msg_date, 0)
                                .unwrap_or_else(Utc::now),
                            metadata: serde_json::json!({
                                "callback_query_id": cb.id,
                                "callback_data": cb.data
                            }),
                            topic_id,
                        };

                        if tx.send(incoming).await.is_err() {
                            tracing::debug!("telegram channel receiver dropped");
                            return;
                        }
                        continue;
                    }

                    // Handle regular messages
                    let Some(msg) = update.message else { continue };

                    if !msg
                        .from
                        .as_ref()
                        .is_some_and(|u| access.allows(&msg.chat.id.to_string(), &u.id.to_string()))
                    {
                        tracing::warn!(
                            chat = msg.chat.id,
                            user = msg.from.as_ref().map(|u| u.id),
                            "dropping telegram message from unauthorized sender"
                        );
                        continue;
                    }

                    let author = msg.from.as_ref().map_or_else(
                        || "unknown".to_string(),
                        |u| u.username.clone().unwrap_or(u.first_name.clone()),
                    );

                    let body = msg.text.unwrap_or_default();

                    // Skip empty messages or non-command messages unless we have a specific chat_id
                    if body.is_empty() {
                        continue;
                    }

                    let topic_id = msg.message_thread_id.map(|id| id.to_string());

                    let incoming = IncomingMessage {
                        channel: "telegram".to_string(),
                        id: msg.message_id.to_string(),
                        thread_id: msg.chat.id.to_string(),
                        author,
                        body,
                        timestamp: DateTime::from_timestamp(msg.date, 0).unwrap_or_else(Utc::now),
                        metadata: serde_json::json!({ "chat_id": msg.chat.id }),
                        topic_id,
                    };

                    if tx.send(incoming).await.is_err() {
                        tracing::debug!("telegram channel receiver dropped");
                        return;
                    }
                }

                // If no updates, sleep briefly to avoid busy looping
                if !has_updates {
                    time::sleep(Duration::from_secs(1)).await;
                }
            }
        });
        self.poller.set(&poll);

        Ok(rx)
    }

    async fn stop(&self) {
        self.poller.stop();
    }

    async fn send(&self, msg: &OutgoingMessage) -> anyhow::Result<()> {
        // Resolve chat_id: metadata override → configured default.
        let chat_id = if let Some(override_val) = msg.metadata.get("chat_id_override") {
            override_val
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("chat_id_override is not a string"))?
                .parse::<i64>()
                .map_err(|_| anyhow::anyhow!("invalid chat_id_override"))?
        } else {
            self.chat_id
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("telegram chat_id not configured"))?
                .parse::<i64>()
                .map_err(|_| anyhow::anyhow!("invalid chat_id"))?
        };

        let topic_id = msg.topic_id.as_ref().and_then(|t| t.parse::<i64>().ok());

        // If metadata carries inline keyboard buttons, send as interactive message.
        if let Some(buttons_val) = msg.metadata.get("buttons")
            && let Some(buttons_arr) = buttons_val.as_array()
        {
            let buttons: Vec<(String, String)> = buttons_arr
                .iter()
                .filter_map(|b| {
                    let text = b["text"].as_str()?.to_string();
                    let callback_data = b["callback_data"].as_str()?.to_string();
                    Some((text, callback_data))
                })
                .collect();
            if !buttons.is_empty() {
                self.send_inline_keyboard(chat_id, topic_id, &msg.body, &buttons)
                    .await?;
                return Ok(());
            }
        }

        // Check if body is already pre-formatted HTML (e.g. TaskNotification::format_telegram)
        // or raw text that needs escaping (e.g. streamed agent output).
        let preformatted = is_preformatted_html(msg);

        if preformatted {
            self.send_formatted_message(chat_id, &msg.body, topic_id)
                .await
        } else {
            self.send_message(chat_id, &msg.body, topic_id).await
        }
    }

    async fn ack_interaction(&self, callback_query_id: &str) -> anyhow::Result<()> {
        self.answer_callback_query(callback_query_id, "").await
    }

    async fn health_check(&self) -> anyhow::Result<()> {
        let url = self.api_url("getMe");

        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("telegram health check failed: {body}");
        }

        tracing::info!("telegram bot health check passed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn request_errors_do_not_contain_the_token_url() {
        let token = "123456:FAKE-TOKEN";
        let url = format!("http://127.0.0.1:1/bot{token}/getUpdates");
        let err = Client::new()
            .post(&url)
            .send()
            .await
            .expect_err("port 1 refuses connections");
        assert!(err.to_string().contains(token));

        let err = reqwest::Error::without_url(err);
        assert!(!err.to_string().contains(token));
        assert!(!format!("{err:?}").contains(token));
    }

    #[test]
    fn a_short_message_is_one_part() {
        assert_eq!(split_for_telegram("hello\nworld", 4000), ["hello\nworld"]);
        assert_eq!(split_for_telegram("", 4000), [""]);
    }

    #[test]
    fn a_long_message_splits_at_line_ends_and_loses_nothing() {
        let text = (0..400).fold(String::new(), |mut text, i| {
            let _ = writeln!(text, "line {i} with some text");
            text
        });
        let parts = split_for_telegram(&text, 4000);
        assert!(parts.len() > 1);
        assert_eq!(parts.concat(), text);
        for part in &parts {
            assert!(html_escape(part).chars().count() <= 4000);
            assert!(part.ends_with('\n'), "a part ended mid line");
        }
    }

    #[test]
    fn escaping_counts_toward_the_limit_and_an_entity_is_never_cut() {
        let text = "&".repeat(3000);
        let parts = split_for_telegram(&text, 4000);
        assert_eq!(parts.concat(), text);
        for part in &parts {
            let escaped = html_escape(part);
            assert!(escaped.chars().count() <= 4000);
            assert_eq!(escaped.matches("&amp;").count(), part.len());
        }
    }

    #[test]
    fn a_line_longer_than_the_limit_is_hard_split_on_char_boundaries() {
        let text = "é".repeat(9000);
        let parts = split_for_telegram(&text, 4000);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn html_escape_escapes_telegram_html_entities() {
        assert_eq!(
            html_escape("a < b && c > d"),
            "a &lt; b &amp;&amp; c &gt; d"
        );
    }

    #[test]
    fn preformatted_html_defaults_to_false() {
        let msg = OutgoingMessage {
            thread_id: "thread".to_string(),
            body: "raw <text>".to_string(),
            reply_to: None,
            metadata: serde_json::Value::Null,
            topic_id: None,
        };

        assert!(!is_preformatted_html(&msg));
    }

    #[test]
    fn preformatted_html_honors_metadata_flag() {
        let msg = OutgoingMessage {
            thread_id: "thread".to_string(),
            body: "<b>formatted</b>".to_string(),
            reply_to: None,
            metadata: json!({ "preformatted_html": true }),
            topic_id: None,
        };

        assert!(is_preformatted_html(&msg));
    }
}
