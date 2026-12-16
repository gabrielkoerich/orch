use super::comments::{
    CommentAction, MentionCursor, classify_comment, handle_slash_command, mentions_cursor_key,
    read_mention_cursor,
};
use super::*;
use crate::backends::test_helpers::NoopBackend;
use crate::backends::{Conversation, MergeState, TaskReader, TaskWriter, Tracker};
use crate::backends::{ExternalId, ExternalTask, Mention, Status};
use crate::engine::tasks::commands::CommandGh;
use crate::engine::tasks::commands::OwnerCommand;
use crate::github::types::GitHubIssue;
use crate::github::types::GitHubUser;
use crate::store::TaskStore;
use async_trait::async_trait;
use serial_test::serial;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::{Mutex, oneshot};

#[serial(cooldown_state)]
#[test]
fn classify_skip_already_processed() {
    let action = classify_comment(
        "@orch /retry",
        Some("https://api.github.com/repos/o/r/issues/1"),
        "@bot",
        true,
    );
    assert_eq!(action, CommentAction::Skip);
}

#[serial(cooldown_state)]
#[test]
fn classify_skip_irrelevant_comment() {
    let action = classify_comment("just a regular comment", None, "@bot", false);
    assert_eq!(action, CommentAction::Skip);
}

#[serial(cooldown_state)]
#[test]
fn classify_command_without_mention() {
    let action = classify_comment(
        "/retry",
        Some("https://api.github.com/repos/o/r/issues/42"),
        "@bot",
        false,
    );
    assert_eq!(
        action,
        CommentAction::ExecuteCommand {
            command: OwnerCommand::Retry,
            issue_num: "42".to_string(),
        }
    );
}

#[serial(cooldown_state)]
#[test]
fn classify_command_with_mention() {
    let action = classify_comment(
        "@orch /close",
        Some("https://api.github.com/repos/o/r/issues/7"),
        "@bot",
        false,
    );
    assert_eq!(
        action,
        CommentAction::ExecuteCommandForMention {
            command: OwnerCommand::Close,
            issue_num: "7".to_string(),
        }
    );
}

#[serial(cooldown_state)]
#[test]
fn classify_mention_without_command() {
    let action = classify_comment(
        "@orch can you look at this?",
        Some("https://api.github.com/repos/o/r/issues/99"),
        "@bot",
        false,
    );
    assert_eq!(
        action,
        CommentAction::CreateMentionTask {
            issue_num: Some("99".to_string()),
        }
    );
}

#[serial(cooldown_state)]
#[test]
fn classify_mention_without_issue_url() {
    let action = classify_comment("@orch help me", None, "@bot", false);
    assert_eq!(action, CommentAction::CreateMentionTask { issue_num: None });
}

#[serial(cooldown_state)]
#[test]
fn classify_command_no_mention_no_url_skips() {
    let action = classify_comment("/retry", None, "@bot", false);
    assert_eq!(action, CommentAction::Skip);
}

#[serial(cooldown_state)]
#[test]
fn classify_mention_via_current_user() {
    let action = classify_comment(
        "@bot please help",
        Some("https://api.github.com/repos/o/r/issues/5"),
        "@bot",
        false,
    );
    assert_eq!(
        action,
        CommentAction::CreateMentionTask {
            issue_num: Some("5".to_string()),
        }
    );
}

#[serial(cooldown_state)]
#[test]
fn classify_command_with_mention_no_url_creates_task() {
    // @mention + command but no issue URL → can't run command, create mention task
    let action = classify_comment("@orch /retry", None, "@bot", false);
    assert_eq!(action, CommentAction::CreateMentionTask { issue_num: None });
}

#[serial(cooldown_state)]
#[test]
fn mention_cursor_stops_advancing_after_gap() {
    let mut cursor = MentionCursor::default();
    cursor.advance("2026-01-01T00:00:00Z");
    cursor.block_on_gap();
    cursor.advance("2026-01-02T00:00:00Z");

    assert_eq!(
        cursor.into_last_safe_ts().as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
}

#[serial(cooldown_state)]
#[test]
fn mention_cursor_tracks_max_timestamp_until_gap() {
    let mut cursor = MentionCursor::default();
    cursor.advance("2026-01-01T00:00:00Z");
    cursor.advance("2026-01-01T00:05:00Z");
    cursor.block_on_gap();
    cursor.advance("2026-01-01T00:10:00Z");

    assert_eq!(
        cursor.into_last_safe_ts().as_deref(),
        Some("2026-01-01T00:05:00Z")
    );
}

/// Backend that tracks acknowledge_mention calls and can be configured to fail them.
struct AckTrackingBackend {
    ack_calls: Mutex<Vec<String>>,
    posted: Mutex<Vec<String>>,
    since_calls: Mutex<Vec<String>>,
    ack_failure: bool,
    inner: NoopBackend,
    mentions: Vec<Mention>,
}

impl AckTrackingBackend {
    fn new(ack_failure: bool) -> Arc<Self> {
        Self::with_mentions(ack_failure, Vec::new())
    }

    fn with_mentions(ack_failure: bool, mentions: Vec<Mention>) -> Arc<Self> {
        Arc::new(Self {
            ack_calls: Mutex::new(Vec::new()),
            posted: Mutex::new(Vec::new()),
            since_calls: Mutex::new(Vec::new()),
            ack_failure,
            inner: NoopBackend,
            mentions,
        })
    }

    fn fail_on_ack(&self) -> bool {
        self.ack_failure
    }
}

#[async_trait]
impl TaskReader for AckTrackingBackend {
    async fn get_task(&self, id: &ExternalId) -> anyhow::Result<ExternalTask> {
        self.inner.get_task(id).await
    }

    async fn list_by_status(&self, s: Status) -> anyhow::Result<Vec<ExternalTask>> {
        self.inner.list_by_status(s).await
    }

    async fn list_routable(&self) -> anyhow::Result<Vec<ExternalTask>> {
        self.inner.list_routable().await
    }

    async fn has_open_issue_with_title(&self, t: &str, l: &str) -> anyhow::Result<bool> {
        self.inner.has_open_issue_with_title(t, l).await
    }
}

#[async_trait]
impl TaskWriter for AckTrackingBackend {
    // Delegate everything else to NoopBackend.
    async fn create_task(&self, t: &str, b: &str, l: &[String]) -> anyhow::Result<ExternalId> {
        self.inner.create_task(t, b, l).await
    }

    async fn set_labels(&self, id: &ExternalId, l: &[String]) -> anyhow::Result<()> {
        self.inner.set_labels(id, l).await
    }

    async fn remove_label(&self, id: &ExternalId, l: &str) -> anyhow::Result<()> {
        self.inner.remove_label(id, l).await
    }

    async fn get_sub_issues(&self, id: &ExternalId) -> anyhow::Result<Vec<ExternalId>> {
        self.inner.get_sub_issues(id).await
    }

    async fn create_sub_task(
        &self,
        p: &ExternalId,
        t: &str,
        b: &str,
        l: &[String],
    ) -> anyhow::Result<ExternalId> {
        self.inner.create_sub_task(p, t, b, l).await
    }

    async fn ensure_status_label(&self, l: &str) -> anyhow::Result<()> {
        self.inner.ensure_status_label(l).await
    }

    async fn update_status(&self, id: &ExternalId, s: Status) -> anyhow::Result<()> {
        self.inner.update_status(id, s).await
    }
}

#[async_trait]
impl Conversation for AckTrackingBackend {
    async fn acknowledge_mention(&self, comment_id: &str) -> anyhow::Result<()> {
        self.ack_calls.lock().await.push(comment_id.to_string());
        if self.fail_on_ack() {
            // Return a transient error to simulate network glitch.
            anyhow::bail!("network error: temporary failure posting reaction");
        }
        Ok(())
    }

    // Override get_authenticated_user to ensure scan proceeds.
    async fn get_authenticated_user(&self) -> anyhow::Result<Option<String>> {
        Ok(Some("bot".into()))
    }

    async fn get_mentions(&self, since: &str) -> anyhow::Result<Vec<Mention>> {
        self.since_calls.lock().await.push(since.to_string());
        Ok(self
            .mentions
            .iter()
            .filter(|comment| comment.created_at.as_str() > since)
            .cloned()
            .collect())
    }

    async fn post_comment(&self, id: &ExternalId, b: &str) -> anyhow::Result<()> {
        self.posted.lock().await.push(b.to_string());
        self.inner.post_comment(id, b).await
    }
}

#[async_trait]
impl MergeState for AckTrackingBackend {
    async fn is_pr_merged(&self, b: &str) -> anyhow::Result<bool> {
        self.inner.is_pr_merged(b).await
    }
}

#[async_trait]
impl Tracker for AckTrackingBackend {
    fn name(&self) -> &'static str {
        "ack-tracking"
    }

    async fn health_check(&self) -> anyhow::Result<()> {
        self.inner.health_check().await
    }
}

/// When acknowledge_mention fails for CreateMentionTask, the cursor must NOT
/// advance and no mention task should be created. The next tick will retry.
#[serial(cooldown_state)]
#[tokio::test]
async fn create_mention_task_skips_on_ack_failure() {
    cooldown::reset_global_state().await;
    let backend: Arc<AckTrackingBackend> = AckTrackingBackend::new(true);
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());

    // Set an initial cursor so we can verify it wasn't advanced.
    let initial_ts = "2026-01-01T00:00:00Z";
    store
        .kv_set(&mentions_cursor_key("owner/repo"), initial_ts)
        .await
        .unwrap();

    let mention = Mention {
        id: "mention-abc".into(),
        body: "@bot can you help?".into(),
        author: "alice".into(),
        created_at: "2026-01-02T00:00:00Z".into(),
        issue_url: Some("https://api.github.com/repos/owner/repo/issues/42".into()),
    };

    let backend_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend);
    let task_manager = Arc::new(TaskManager::new(Arc::clone(&backend_trait)));

    scan_comments(
        &backend_trait,
        Some(&store),
        "owner/repo",
        &task_manager,
        Some(&[mention]),
    )
    .await
    .unwrap();

    // acknowledge_mention was called with the mention ID.
    let calls = backend.ack_calls.lock().await;
    assert_eq!(
        &**calls,
        &["mention-abc"],
        "acknowledge_mention must be called"
    );

    // No mention task was created.
    let all = store.list_all("owner/repo").await.unwrap();
    assert!(
        all.is_empty(),
        "no task should be created when acknowledge_mention fails"
    );

    // Cursor was NOT advanced.
    let cursor = store
        .kv_get(&mentions_cursor_key("owner/repo"))
        .await
        .unwrap();
    assert_eq!(
        cursor.as_deref(),
        Some(initial_ts),
        "cursor must not advance when acknowledge_mention fails"
    );
}

/// When acknowledge_mention fails for ExecuteCommandForMention, handle_slash_command
/// must NOT be called and no mention task should be created.
#[serial(cooldown_state)]
#[tokio::test]
async fn execute_command_for_mention_skips_on_ack_failure() {
    cooldown::reset_global_state().await;
    let backend: Arc<AckTrackingBackend> = AckTrackingBackend::new(true);
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());

    let initial_ts = "2026-01-01T00:00:00Z";
    store
        .kv_set(&mentions_cursor_key("owner/repo"), initial_ts)
        .await
        .unwrap();

    // Mention with a slash command and issue URL → ExecuteCommandForMention.
    let mention = Mention {
        id: "mention-def".into(),
        body: "@bot /close".into(),
        author: "alice".into(),
        created_at: "2026-01-02T00:00:00Z".into(),
        issue_url: Some("https://api.github.com/repos/owner/repo/issues/42".into()),
    };

    let backend_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend);
    let task_manager = Arc::new(TaskManager::new(Arc::clone(&backend_trait)));

    scan_comments(
        &backend_trait,
        Some(&store),
        "owner/repo",
        &task_manager,
        Some(&[mention]),
    )
    .await
    .unwrap();

    // acknowledge_mention was called.
    let calls = backend.ack_calls.lock().await;
    assert_eq!(&**calls, &["mention-def"]);

    // No mention task was created (handle_slash_command was not called).
    let all = store.list_all("owner/repo").await.unwrap();
    assert!(
        all.is_empty(),
        "no task should be created when acknowledge_mention fails for ExecuteCommandForMention"
    );

    // Cursor was NOT advanced.
    let cursor = store
        .kv_get(&mentions_cursor_key("owner/repo"))
        .await
        .unwrap();
    assert_eq!(
        cursor.as_deref(),
        Some(initial_ts),
        "cursor must not advance when acknowledge_mention fails for ExecuteCommandForMention"
    );
}

/// A later skipped comment must not move the cursor past a mention whose reaction failed.
#[serial(cooldown_state)]
#[tokio::test]
async fn ack_failure_holds_cursor_before_later_skipped_comment() {
    cooldown::reset_global_state().await;
    let backend: Arc<AckTrackingBackend> = AckTrackingBackend::new(true);
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());

    let initial_ts = "2026-01-01T00:00:00Z";
    store
        .kv_set(&mentions_cursor_key("owner/repo"), initial_ts)
        .await
        .unwrap();

    let issue_url = Some("https://api.github.com/repos/owner/repo/issues/42".to_string());
    let mentions = [
        Mention {
            id: "mention-failed".into(),
            body: "@bot /retry".into(),
            author: "alice".into(),
            created_at: "2026-01-02T00:00:00Z".into(),
            issue_url: issue_url.clone(),
        },
        Mention {
            id: "unrelated".into(),
            body: "just a comment".into(),
            author: "bob".into(),
            created_at: "2026-01-02T00:01:00Z".into(),
            issue_url,
        },
    ];

    let backend_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend);
    let task_manager = Arc::new(TaskManager::new(Arc::clone(&backend_trait)));

    scan_comments(
        &backend_trait,
        Some(&store),
        "owner/repo",
        &task_manager,
        Some(&mentions),
    )
    .await
    .unwrap();

    let cursor = store
        .kv_get(&mentions_cursor_key("owner/repo"))
        .await
        .unwrap();
    assert_eq!(
        cursor.as_deref(),
        Some(initial_ts),
        "cursor must stay before the mention whose reaction failed"
    );
}

/// GitHub stub whose `get_issue` fails once, then succeeds.
#[derive(Default)]
struct FlakyGh {
    get_issue_calls: AtomicUsize,
}

#[async_trait]
impl CommandGh for FlakyGh {
    async fn get_issue(&self, _repo: &str, number: &str) -> anyhow::Result<GitHubIssue> {
        if self.get_issue_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            anyhow::bail!("network error: temporary failure fetching issue");
        }
        Ok(GitHubIssue {
            number: number.parse().unwrap_or(0),
            id: 1,
            title: "t".into(),
            body: None,
            state: "open".into(),
            labels: Vec::new(),
            user: GitHubUser {
                login: "alice".into(),
            },
            created_at: String::new(),
            updated_at: String::new(),
            html_url: String::new(),
            node_id: None,
            pull_request: None,
            author_association: Some("OWNER".into()),
            state_reason: None,
        })
    }

    async fn is_collaborator(&self, _repo: &str, _username: &str) -> anyhow::Result<bool> {
        Ok(true)
    }

    async fn close_issue(&self, _repo: &str, _number: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A transient `get_issue` failure must leave the cursor before the comment so
/// the next scan retries it — and the command must then run exactly once.
#[serial(cooldown_state)]
#[tokio::test]
async fn slash_command_retries_after_transient_fetch_failure() {
    cooldown::reset_global_state().await;
    let backend: Arc<AckTrackingBackend> = AckTrackingBackend::new(false);
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());
    let initial_ts = "2026-01-01T00:00:00Z";

    let mention = Mention {
        id: "mention-ghi".into(),
        body: "@bot /unblock".into(),
        author: "alice".into(),
        created_at: "2026-01-02T00:00:00Z".into(),
        issue_url: Some("https://api.github.com/repos/owner/repo/issues/42".into()),
    };

    let backend_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend);
    let task_manager = Arc::new(TaskManager::new(Arc::clone(&backend_trait)));
    let gh = FlakyGh::default();
    let mut cursor = MentionCursor::default();

    // First scan: get_issue fails.
    let advanced_safely = handle_slash_command(
        &backend_trait,
        Some(&store),
        "owner/repo",
        &task_manager,
        &gh,
        &mention,
        &OwnerCommand::Unblock,
        &mut cursor,
    )
    .await
    .unwrap();

    assert!(
        !advanced_safely,
        "a transient fetch failure must stop cursor advancement"
    );
    assert!(
        cursor.last_safe_ts.is_none(),
        "cursor must stay before the comment so the next tick retries it"
    );
    assert!(
        store.list_all("owner/repo").await.unwrap().is_empty(),
        "no mention task on a transient failure"
    );
    assert!(
        backend.posted.lock().await.is_empty(),
        "nothing is posted to GitHub on a transient failure"
    );
    assert_eq!(
        filter_mentions_by_since(slice::from_ref(&mention), initial_ts).len(),
        1,
        "the comment is still in range for the next scan"
    );

    // Second scan: get_issue succeeds and the command runs.
    let mut cursor = MentionCursor::default();
    let advanced_safely = handle_slash_command(
        &backend_trait,
        Some(&store),
        "owner/repo",
        &task_manager,
        &gh,
        &mention,
        &OwnerCommand::Unblock,
        &mut cursor,
    )
    .await
    .unwrap();

    assert!(advanced_safely);
    assert_eq!(
        cursor.into_last_safe_ts().as_deref(),
        Some("2026-01-02T00:00:00Z"),
        "cursor advances once the command actually runs"
    );
    assert_eq!(
        backend.posted.lock().await.len(),
        1,
        "the command runs once, posting a single confirmation"
    );
    assert_eq!(
        store.list_all("owner/repo").await.unwrap().len(),
        1,
        "one sentinel mention task for the executed command"
    );
}

/// In the plain `ExecuteCommand` arm the GitHub client points at a dead port
/// under `cfg(test)`, so `get_issue` always fails — the cursor must stay put.
#[serial(cooldown_state)]
#[tokio::test]
async fn execute_command_keeps_cursor_on_fetch_failure() {
    cooldown::reset_global_state().await;
    let backend: Arc<AckTrackingBackend> = AckTrackingBackend::new(false);
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());

    let initial_ts = "2026-01-01T00:00:00Z";
    store
        .kv_set(&mentions_cursor_key("owner/repo"), initial_ts)
        .await
        .unwrap();

    // Slash command without a mention → ExecuteCommand.
    let comment = Mention {
        id: "comment-jkl".into(),
        body: "/unblock".into(),
        author: "alice".into(),
        created_at: "2026-01-02T00:00:00Z".into(),
        issue_url: Some("https://api.github.com/repos/owner/repo/issues/42".into()),
    };

    let backend_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend);
    let task_manager = Arc::new(TaskManager::new(Arc::clone(&backend_trait)));

    scan_comments(
        &backend_trait,
        Some(&store),
        "owner/repo",
        &task_manager,
        Some(&[comment]),
    )
    .await
    .unwrap();

    assert!(
        backend.posted.lock().await.is_empty(),
        "nothing is posted when the issue fetch fails"
    );
    assert_eq!(
        store
            .kv_get(&mentions_cursor_key("owner/repo"))
            .await
            .unwrap()
            .as_deref(),
        Some(initial_ts),
        "cursor must not advance past a command that never ran"
    );
}

fn skip_comment(id: &str, created_at: &str, repo: &str) -> Mention {
    Mention {
        id: id.into(),
        body: "just a comment".into(),
        author: "alice".into(),
        created_at: created_at.into(),
        issue_url: Some(format!("https://api.github.com/repos/{repo}/issues/1")),
    }
}

#[serial(cooldown_state)]
#[tokio::test]
async fn mention_cursor_prefers_per_repo_key_and_falls_back_to_global() {
    cooldown::reset_global_state().await;
    let store = Arc::new(TaskStore::open_memory().await.unwrap());
    store
        .kv_set("mentions_last_checked", "2026-01-01T00:00:00Z")
        .await
        .unwrap();
    store
        .kv_set(&mentions_cursor_key("owner/alpha"), "2026-02-01T00:00:00Z")
        .await
        .unwrap();

    assert_eq!(
        read_mention_cursor(Some(&store), "owner/alpha").await,
        "2026-02-01T00:00:00Z"
    );
    assert_eq!(
        read_mention_cursor(Some(&store), "owner/beta").await,
        "2026-01-01T00:00:00Z"
    );
}

/// Two repos share one store. A's pass writes a later cursor, then B's pass
/// still fetches from the upgrade fallback, not A's timestamp
#[serial(cooldown_state)]
#[tokio::test]
async fn two_repos_keep_independent_mention_cursors() {
    cooldown::reset_global_state().await;
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());
    let initial_ts = "2026-01-01T00:00:00Z";
    store
        .kv_set("mentions_last_checked", initial_ts)
        .await
        .unwrap();

    let ts_a = "2026-01-03T00:00:00Z";
    let ts_b = "2026-01-02T12:00:00Z";
    let backend_a =
        AckTrackingBackend::with_mentions(false, vec![skip_comment("a1", ts_a, "owner/alpha")]);
    let backend_b =
        AckTrackingBackend::with_mentions(false, vec![skip_comment("b1", ts_b, "owner/beta")]);

    let backend_a_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend_a);
    let backend_b_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend_b);
    let task_manager_a = Arc::new(TaskManager::new(Arc::clone(&backend_a_trait)));
    let task_manager_b = Arc::new(TaskManager::new(Arc::clone(&backend_b_trait)));
    let (wrote_a, start_b) = oneshot::channel();
    let store_a = Arc::clone(&store);
    let store_b = Arc::clone(&store);

    let scan_a = async {
        scan_comments(
            &backend_a_trait,
            Some(&store_a),
            "owner/alpha",
            &task_manager_a,
            None,
        )
        .await
        .unwrap();
        wrote_a.send(()).unwrap();
    };
    let scan_b = async {
        start_b.await.unwrap();
        scan_comments(
            &backend_b_trait,
            Some(&store_b),
            "owner/beta",
            &task_manager_b,
            None,
        )
        .await
        .unwrap();
    };
    tokio::join!(scan_a, scan_b);

    assert_eq!(
        *backend_a.since_calls.lock().await,
        vec![initial_ts.to_string()]
    );
    assert_eq!(
        *backend_b.since_calls.lock().await,
        vec![initial_ts.to_string()],
        "B must keep scanning from the shared upgrade cursor, not A's later timestamp"
    );
    assert_eq!(
        store
            .kv_get(&mentions_cursor_key("owner/alpha"))
            .await
            .unwrap()
            .as_deref(),
        Some(ts_a)
    );
    assert_eq!(
        store
            .kv_get(&mentions_cursor_key("owner/beta"))
            .await
            .unwrap()
            .as_deref(),
        Some(ts_b)
    );
    assert_eq!(
        store
            .kv_get("mentions_last_checked")
            .await
            .unwrap()
            .as_deref(),
        Some(initial_ts),
        "the pre-split global key stays put"
    );
}

/// A command that ran must not run again when its mention task fails to write.
/// Later passes skip the comment and retry only the write
#[serial(cooldown_state)]
#[tokio::test]
async fn executed_command_does_not_run_again_when_its_mention_task_fails_to_write() {
    cooldown::reset_global_state().await;
    let backend: Arc<AckTrackingBackend> = AckTrackingBackend::new(false);
    let store: Arc<TaskStore> = Arc::new(TaskStore::open_memory().await.unwrap());
    let repo = "owner/unrecorded";
    let initial_ts = "2026-01-01T00:00:00Z";
    store
        .kv_set(&mentions_cursor_key(repo), initial_ts)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_mention_insert BEFORE INSERT ON tasks WHEN NEW.source = 'mention' \
         BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
    )
    .execute(store.pool())
    .await
    .unwrap();

    let mention = Mention {
        id: "mention-unrecorded".into(),
        body: "@bot /unblock".into(),
        author: "alice".into(),
        created_at: "2026-01-02T00:00:00Z".into(),
        issue_url: Some(format!("https://api.github.com/repos/{repo}/issues/42")),
    };

    let backend_trait: Arc<dyn ExternalBackend> = Arc::<AckTrackingBackend>::clone(&backend);
    let task_manager = Arc::new(TaskManager::new(Arc::clone(&backend_trait)));
    let gh = FlakyGh {
        get_issue_calls: AtomicUsize::new(1),
    };
    let mut cursor = MentionCursor::default();

    let advanced_safely = handle_slash_command(
        &backend_trait,
        Some(&store),
        repo,
        &task_manager,
        &gh,
        &mention,
        &OwnerCommand::Unblock,
        &mut cursor,
    )
    .await
    .unwrap();

    assert!(
        advanced_safely,
        "an executed command must not hold the cursor when its record fails"
    );
    assert_eq!(
        cursor.into_last_safe_ts().as_deref(),
        Some("2026-01-02T00:00:00Z")
    );
    assert_eq!(backend.posted.lock().await.len(), 1, "the command ran once");
    assert!(store.list_all(repo).await.unwrap().is_empty());

    // Second pass with the write still failing: the comment is skipped, not run again.
    scan_comments(
        &backend_trait,
        Some(&store),
        repo,
        &task_manager,
        Some(slice::from_ref(&mention)),
    )
    .await
    .unwrap();

    assert!(
        backend.ack_calls.lock().await.is_empty(),
        "the second pass must not handle the comment again"
    );
    assert_eq!(
        backend.posted.lock().await.len(),
        1,
        "no second confirmation is posted"
    );
    assert_eq!(
        store
            .kv_get(&mentions_cursor_key(repo))
            .await
            .unwrap()
            .as_deref(),
        Some("2026-01-02T00:00:00Z"),
        "the cursor moves past the executed command"
    );

    // Once the store accepts writes, a later pass records the sentinel without running the command.
    sqlx::query("DROP TRIGGER fail_mention_insert")
        .execute(store.pool())
        .await
        .unwrap();
    scan_comments(
        &backend_trait,
        Some(&store),
        repo,
        &task_manager,
        Some(slice::from_ref(&mention)),
    )
    .await
    .unwrap();

    let tasks = store.list_all(repo).await.unwrap();
    assert_eq!(tasks.len(), 1, "the sentinel is written on a later pass");
    assert!(backend.ack_calls.lock().await.is_empty());
    assert_eq!(backend.posted.lock().await.len(), 1);
}
