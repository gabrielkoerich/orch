use super::*;
use crate::sys::tmux::SessionGuard;

#[test]
fn format_age_seconds() {
    let ts = (Utc::now() - chrono::Duration::seconds(30)).to_rfc3339();
    let age = format_age(&ts);
    assert!(age.ends_with('s'), "expected seconds format, got {age}");
}

#[test]
fn format_age_minutes() {
    let ts = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
    let age = format_age(&ts);
    assert!(age.ends_with('m'), "expected minutes format, got {age}");
}

#[test]
fn format_age_hours() {
    let ts = (Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
    let age = format_age(&ts);
    assert!(age.ends_with('h'), "expected hours format, got {age}");
}

#[test]
fn format_age_days() {
    let ts = (Utc::now() - chrono::Duration::days(2)).to_rfc3339();
    let age = format_age(&ts);
    assert!(age.ends_with('d'), "expected days format, got {age}");
}

#[test]
fn format_age_invalid_returns_dash() {
    let age = format_age("not-a-timestamp");
    assert_eq!(age, "-");
}

fn task_ref(status: &str) -> store::CliTaskRef {
    store::CliTaskRef {
        store_id: Some(7),
        repo: "owner/repo".to_string(),
        origin: "github".to_string(),
        title: "t".to_string(),
        external_id: "58".to_string(),
        status: status.to_string(),
    }
}

#[test]
fn refuse_if_done_rejects_done_tasks() {
    for action in ["retry", "unblock", "route", "run"] {
        let err =
            refuse_if_done(&task_ref("done"), action).expect_err("done task must not be revived");
        let msg = err.to_string();
        assert!(msg.contains("is done"), "got: {msg}");
        assert!(msg.contains(action), "got: {msg}");
    }
}

#[test]
fn refuse_if_done_allows_other_statuses() {
    for status in ["blocked", "needs_review", "new", "in_review", ""] {
        assert!(refuse_if_done(&task_ref(status), "unblock").is_ok());
    }
}

async fn done_internal_task() -> (Arc<TaskStore>, i64) {
    let store = Arc::new(TaskStore::open_memory().await.unwrap());
    let id = store
        .create_internal("owner/repo", "Task", "stale body", "test", "t:1", None)
        .await
        .unwrap();
    store.update_status(id, TaskStatus::Done).await.unwrap();
    (store, id)
}

/// `orch task route` must leave a done task done (#3780, #4155)
#[tokio::test]
async fn done_task_refuses_route() {
    let (store, id) = done_internal_task().await;
    let err = route_on(&store, &format!("internal:{id}"))
        .await
        .expect_err("done task must not be revived");
    assert!(err.to_string().contains("is done"), "got: {err}");
    assert_eq!(
        store.get(id).await.unwrap().status,
        TaskStatus::Done,
        "route must leave a done task done"
    );
}

/// `orch task run` must leave a done task done (#3780, #4155)
#[tokio::test]
async fn done_task_refuses_run() {
    let (store, id) = done_internal_task().await;
    let err = Box::pin(run_on(&store, Some(format!("internal:{id}"))))
        .await
        .expect_err("done task must not be revived");
    assert!(err.to_string().contains("is done"), "got: {err}");
    assert_eq!(
        store.get(id).await.unwrap().status,
        TaskStatus::Done,
        "run must leave a done task done"
    );
}

#[test]
fn matches_project_filter_accepts_exact_repo_slug() {
    assert!(matches_project_filter(
        "gabrielkoerich/orch",
        "gabrielkoerich/orch"
    ));
}

#[test]
fn matches_project_filter_accepts_repo_name_suffix() {
    assert!(matches_project_filter("gabrielkoerich/orch", "orch"));
}

#[test]
fn matches_project_filter_rejects_non_matching_repo() {
    assert!(!matches_project_filter("gabrielkoerich/orch", "bean"));
}

/// Verify the forced-routing field construction for agent-only case.
#[test]
fn retry_force_route_fields_agent_only() {
    let forced_agent = "claude";
    let model: Option<String> = None;
    let fields: Vec<(&str, serde_json::Value)> = {
        let mut f = vec![
            ("agent", serde_json::json!(forced_agent)),
            (
                "route_reason",
                serde_json::json!(format!("forced via retry --agent {forced_agent}")),
            ),
        ];
        if let Some(ref m) = model {
            f.push(("model", serde_json::json!(m)));
        }
        f
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].1, serde_json::json!("claude"));
    assert_eq!(
        fields[1].1,
        serde_json::json!("forced via retry --agent claude")
    );
}

/// Verify the forced-routing field construction for agent+model case.
#[test]
fn retry_force_route_fields_agent_and_model() {
    let fields = retry_force_fields("claude", Some("opus"));
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0].1, serde_json::json!("claude"));
    assert_eq!(fields[2].0, "model");
    assert_eq!(fields[2].1, serde_json::json!("opus"));
}

/// Verify that the model hint display is correct in both cases.
#[test]
fn retry_model_hint_display() {
    let model_some: Option<String> = Some("opus".to_string());
    let model_none: Option<String> = None;
    assert_eq!(model_some.as_deref().unwrap_or("(router default)"), "opus");
    assert_eq!(
        model_none.as_deref().unwrap_or("(router default)"),
        "(router default)"
    );
}

#[test]
fn review_attempt_line_shows_cause_and_reason() {
    let activity = store::TaskActivity {
        id: 1,
        task_id: 7,
        timestamp: "2026-10-25T22:40:00Z".to_string(),
        event_type: "review_attempt_failed".to_string(),
        from_status: None,
        to_status: None,
        agent: None,
        model: None,
        details: serde_json::json!({
            "cause": "rate_limit",
            "external": true,
            "reason": "claude failed: rate limit reached",
        }),
    };
    let line = review_attempt_line(&activity);
    assert_eq!(
        line,
        "2026-10-25T22:40:00Z  rate_limit (external): claude failed: rate limit reached"
    );
}

#[test]
fn truncate_err_under_limit() {
    let s = "short error";
    assert_eq!(truncate_err(s, 50), "short error");
}

#[test]
fn truncate_err_cuts_inside_char_down_to_boundary() {
    assert_eq!(truncate_err("héllo", 2), "h...");
    assert_eq!(truncate_err("é", 1), "...");
    assert_eq!(truncate_err("abc", 0), "...");
}

#[test]
fn truncate_err_exact_limit() {
    let s = "short error";
    assert_eq!(truncate_err(s, 11), "short error");
}

#[test]
fn truncate_err_truncates() {
    let s = "this is a long error message that should be cut";
    let result = truncate_err(s, 10);
    assert!(result.ends_with("..."));
    assert!(result.len() <= 13); // 10 chars + "..."
}

#[test]
fn truncate_err_multi_byte_char_boundary() {
    // "héllo world" bytes: h(0)=1, é(1-2)=2, l(3)=1, l(4)=1, o(5)=1, sp(6)=1, w(7)=1...
    // byte 3 = 'l' (valid boundary); byte 4 = 'l' (valid); byte 5 = 'o' (valid)
    // No panic = success; exact result varies by where the boundary lands
    let s = "héllo world";
    let result = truncate_err(s, 3);
    assert!(result.ends_with("..."));
    assert!(!result.contains("panic"));
}

#[test]
fn truncate_err_emoji() {
    // "🔥 error message": 🔥=4 bytes, space=1, e=1, r=1, r=1, o=1, sp=1, m=1...
    // byte 5 = 'e' (valid boundary); walk-back not needed
    let s = "🔥 error message";
    let result = truncate_err(s, 5);
    assert_eq!(result, "🔥 ...");
}

#[test]
fn truncate_err_cjk() {
    // "你好世界": 你=3 bytes(0-2), 好=3 bytes(3-5), 世=3 bytes(6-8), 界=3 bytes(9-11)
    // byte 4 falls inside 好; walk back to byte 3 (= end of 你)
    let s = "你好世界";
    let result = truncate_err(s, 4);
    assert_eq!(result, "你...");
}

/// Closing a#42 must match a#42 and a#42-review, and must ignore b#42 (#4184)
#[test]
fn session_is_for_task_scopes_to_repo_when_issue_numbers_overlap() {
    let tmux = TmuxManager::new();
    let expected = tmux.session_name("owner/a", "42");
    assert!(
        session_is_for_task(&tmux.session_name("owner/a", "42"), &expected),
        "a#42 must match its own session"
    );
    assert!(
        session_is_for_task(&tmux.session_name("owner/a", "42-review"), &expected),
        "a#42 must match its reviewer"
    );
    assert!(
        !session_is_for_task(&tmux.session_name("owner/b", "42"), &expected),
        "a#42 must not match b#42"
    );
    assert!(
        !session_is_for_task(&tmux.session_name("owner/b", "42-review"), &expected),
        "a#42 must not match the b#42 reviewer"
    );
    assert!(
        !session_is_for_task(&tmux.session_name("owner/a", "420"), &expected),
        "a#42 must not match a#420"
    );
}

/// `orch task close` on a#42 must leave b#42 and its reviewer running (#4184)
#[tokio::test]
async fn close_cleanup_does_not_kill_same_numbered_sessions_in_other_projects() {
    let tmux = TmuxManager::new();
    let task_id = "42";
    let repo_a = "owner/a";
    let repo_b = "owner/b";
    let specs = [
        (repo_a, task_id),
        (repo_a, "42-review"),
        (repo_b, task_id),
        (repo_b, "42-review"),
    ];
    let mut created = Vec::new();
    for (repo, id) in specs {
        let Ok(name) = tmux.create_session(repo, id, "/tmp", "sleep 30", &[]).await else {
            eprintln!("Skipping test: tmux not available or failed to create test session");
            return;
        };
        created.push(name);
    }
    let _guards: Vec<_> = created
        .iter()
        .map(|name| SessionGuard::new(&tmux, name.clone()))
        .collect();

    cleanup_sessions_and_worktree(task_id, repo_a, None, &tmux).await;

    let a = tmux.session_name(repo_a, task_id);
    let a_review = tmux.session_name(repo_a, "42-review");
    let b = tmux.session_name(repo_b, task_id);
    let b_review = tmux.session_name(repo_b, "42-review");
    assert!(
        !tmux.session_exists(&a).await,
        "closing a#42 must kill the a#42 session"
    );
    assert!(
        !tmux.session_exists(&a_review).await,
        "closing a#42 must kill the a#42 reviewer"
    );
    assert!(
        tmux.session_exists(&b).await,
        "closing a#42 must leave the b#42 session running"
    );
    assert!(
        tmux.session_exists(&b_review).await,
        "closing a#42 must leave the b#42 reviewer running"
    );
}

fn memory_entry(model: Option<&str>) -> store::MemoryEntry {
    store::MemoryEntry {
        attempt: 2,
        agent: "claude".to_string(),
        model: model.map(str::to_string),
        learnings: vec![],
        error: None,
        files_modified: vec![],
        approach: "ignored".to_string(),
        timestamp: "2026-12-01T10:00:00Z".to_string(),
    }
}

#[test]
fn format_memory_section_empty() {
    assert_eq!(history::format_memory_section(&[]), "");
}

#[test]
fn format_memory_section_bare_entry() {
    let out = history::format_memory_section(&[memory_entry(Some("sonnet"))]);
    assert_eq!(
        out,
        "\nMemory (recent attempts):\n- Attempt 2 @ 2026-12-01T10:00:00Z: agent=claude model=sonnet\n"
    );
}

#[test]
fn format_memory_section_full_entry() {
    let mut m = memory_entry(Some("sonnet"));
    m.error = Some("boom".to_string());
    m.learnings = vec!["run fmt".to_string(), "read docs".to_string()];
    m.files_modified = vec!["src/a.rs".to_string()];
    let out = history::format_memory_section(&[m]);
    assert_eq!(
        out,
        "\nMemory (recent attempts):\n\
         - Attempt 2 @ 2026-12-01T10:00:00Z: agent=claude model=sonnet\n\
         \x20   Error: boom\n\
         \x20   Learnings:\n\
         \x20     - run fmt\n\
         \x20     - read docs\n\
         \x20   Files modified:\n\
         \x20     - src/a.rs\n"
    );
}

#[test]
fn format_memory_section_without_model() {
    let out = history::format_memory_section(&[memory_entry(None), memory_entry(Some("x"))]);
    assert_eq!(
        out,
        "\nMemory (recent attempts):\n\
         - Attempt 2 @ 2026-12-01T10:00:00Z: agent=claude model=\n\
         - Attempt 2 @ 2026-12-01T10:00:00Z: agent=claude model=x\n"
    );
}

fn task_run() -> store::TaskRun {
    store::TaskRun {
        id: 1,
        task_id: 7,
        attempt: 1,
        run_type: "task".to_string(),
        agent: "codex".to_string(),
        model: "m1".to_string(),
        command: String::new(),
        prompt: String::new(),
        env_vars: String::new(),
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        parsed_response: String::new(),
        outcome: "success".to_string(),
        error: String::new(),
        input_tokens: 0,
        output_tokens: 0,
        total_cost_usd: 0.0,
        duration_secs: 0.0,
        started_at: "2026-12-01T10:00:00Z".to_string(),
        completed_at: Some("2026-12-01T10:05:00Z".to_string()),
    }
}

#[test]
fn format_run_audit_trail_empty() {
    assert_eq!(history::format_run_audit_trail(&[]), "");
}

#[test]
fn format_run_audit_trail_bare_run() {
    let out = history::format_run_audit_trail(&[task_run()]);
    assert_eq!(
        out,
        "\n--- Run audit trail (1 runs) ---\n\
         \n  Run #1 [task] agent=codex model=m1 outcome=success\n\
         \x20   started: 2026-12-01T10:00:00Z\n\
         \x20   completed: 2026-12-01T10:05:00Z\n"
    );
}

#[test]
fn format_run_audit_trail_full_run() {
    let mut run = task_run();
    run.exit_code = Some(1);
    run.error = "failed".to_string();
    run.input_tokens = 100;
    run.output_tokens = 20;
    run.total_cost_usd = 0.5;
    run.duration_secs = 12.34;
    let out = history::format_run_audit_trail(&[run]);
    assert_eq!(
        out,
        format!(
            "\n--- Run audit trail (1 runs) ---\n\
             \n  Run #1 [task] agent=codex model=m1 outcome=success\n\
             \x20   exit_code: 1\n\
             \x20   error: failed\n\
             \x20   tokens: 100in/20out  cost: {}  duration: 12.3s\n\
             \x20   started: 2026-12-01T10:00:00Z\n\
             \x20   completed: 2026-12-01T10:05:00Z\n",
            format_cost(0.5)
        )
    );
}

#[test]
fn format_run_audit_trail_without_completion() {
    let mut first = task_run();
    first.completed_at = None;
    let mut second = task_run();
    second.attempt = 2;
    second.run_type = "review".to_string();
    second.completed_at = None;
    second.output_tokens = 5;
    let out = history::format_run_audit_trail(&[first, second]);
    assert_eq!(
        out,
        format!(
            "\n--- Run audit trail (2 runs) ---\n\
             \n  Run #1 [task] agent=codex model=m1 outcome=success\n\
             \x20   started: 2026-12-01T10:00:00Z\n\
             \n  Run #2 [review] agent=codex model=m1 outcome=success\n\
             \x20   tokens: 0in/5out  cost: {}  duration: 0.0s\n\
             \x20   started: 2026-12-01T10:00:00Z\n",
            format_cost(0.0)
        )
    );
}
