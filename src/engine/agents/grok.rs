//! Grok agent runner.
//!
//! Headless Grok (`grok -p`) does not read the prompt from stdin. The task
//! message is `--prompt-file`. The system prompt is passed with
//! `--system-prompt-override`. Output is `streaming-messages-json`, the
//! Messages API NDJSON shape, so parsing delegates to the Claude runner.
//!
//! ```bash
//! grok --no-plan --no-wait-for-background \
//!   --output-format streaming-messages-json \
//!   --permission-mode bypassPermissions \
//!   --sandbox off \
//!   --deny 'Bash(rm *)' \
//!   --system-prompt-override "$(cat "{sys_file}")" \
//!   --prompt-file "{msg_file}"
//! ```
//!
//! `--sandbox workspace` only writes the cwd. A worktree's git dir lives
//! outside that cwd, and the CLI has no extra-dir flag, so task runs use
//! `--sandbox off`. Orch still isolates the agent in the worktree and denies
//! `rm` and `git push`. Control sessions (`deny_read_only`) use `read-only`.

use std::time::Duration;

use tokio::process::Command;

use super::claude::{self, ClaudeRunner};
use super::patterns::{
    RATE_LIMIT_SCAN_HEAD_BYTES, RATE_LIMIT_SCAN_TAIL_BYTES, TIMEOUT_EXIT_CODE, safe_head, safe_tail,
};
use super::{
    AgentError, AgentRunner, ParsedResponse, PermissionRules, SandboxLevel, StreamEvent,
    shell_single_quote,
};

/// Grok waits this long for background tools when no timeout flag is passed
const GROK_BACKGROUND_WAIT_SECS: u64 = 600;

/// Runner for the `grok` CLI
#[derive(Debug)]
pub struct GrokRunner;

impl GrokRunner {
    fn parser() -> ClaudeRunner {
        ClaudeRunner::new("grok")
    }
}

impl AgentRunner for GrokRunner {
    fn find_result(&self, ndjson: &str) -> Option<super::AgentResult> {
        find_grok_result(ndjson)
    }

    #[cfg(test)]
    fn name(&self) -> &'static str {
        "grok"
    }

    fn stream_events(&self, event: &serde_json::Value) -> Vec<StreamEvent> {
        claude::stream_events(event)
    }

    fn router_transcript(&self) -> super::RouterTranscript {
        super::RouterTranscript::Messages
    }

    fn extract_text(&self, raw: &str) -> Result<String, AgentError> {
        Self::parser().extract_text(raw)
    }

    fn build_command(
        &self,
        model: Option<&str>,
        timeout_cmd: &str,
        sys_file: &str,
        msg_file: &str,
        permissions: &PermissionRules,
    ) -> String {
        let sq_sys = shell_single_quote(sys_file);
        let sq_msg = shell_single_quote(msg_file);
        let mut args = Vec::new();
        if !timeout_cmd.is_empty() {
            args.push(timeout_cmd.to_string());
        }
        args.push("grok".to_string());
        args.push("--no-plan".to_string());
        // Leftover background tool calls wait 600s, then grok exits 1 and the task blocks
        args.push("--no-wait-for-background".to_string());
        args.push("--output-format".to_string());
        args.push("streaming-messages-json".to_string());
        args.push("--permission-mode".to_string());
        args.push(permission_mode(permissions).to_string());
        args.push("--sandbox".to_string());
        args.push(sandbox_profile(permissions).to_string());
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            args.push("--model".to_string());
            args.push(shell_single_quote(model));
        }
        args.extend(permission_args(permissions));
        args.push("--system-prompt-override".to_string());
        args.push(format!("\"$(cat {sq_sys})\""));
        args.push("--prompt-file".to_string());
        args.push(sq_msg);
        args.join(" ")
    }

    fn parse_response(&self, raw: &str) -> Result<ParsedResponse, AgentError> {
        Self::parser().parse_response(raw)
    }

    fn classify_error(&self, exit_code: i32, stdout: &str, stderr: &str) -> AgentError {
        // A phrase in the agent's own work must not hide a run that hit its time limit
        if exit_code == TIMEOUT_EXIT_CODE {
            return Self::parser().classify_error(exit_code, stdout, stderr);
        }
        let extracted = startup_errors(stdout);
        for message in extracted.iter().map(String::as_str).chain([
            safe_head(stdout, RATE_LIMIT_SCAN_HEAD_BYTES),
            safe_tail(stdout, RATE_LIMIT_SCAN_TAIL_BYTES),
            stderr,
        ]) {
            if let Some(err) = classify_grok_message(message) {
                return err;
            }
        }
        let stderr = if extracted.is_empty() {
            stderr.to_string()
        } else {
            format!("{stderr}\n{}", extracted.join("\n"))
        };
        Self::parser().classify_error(exit_code, stdout, &stderr)
    }

    fn router_command(&self, prompt: &str, model: Option<&str>) -> anyhow::Result<Command> {
        // Classification only needs a JSON answer. One leftover tool call
        // spends `--max-turns 1` and grok exits with max turns reached
        let mut cmd = Command::new("grok");
        cmd.arg("--no-plan")
            .arg("--no-subagents")
            .arg("--disable-web-search")
            .arg("--max-turns")
            .arg("1")
            .arg("--output-format")
            .arg("streaming-messages-json")
            .arg("--permission-mode")
            .arg("dontAsk")
            .arg("--disallowed-tools")
            .arg(ROUTER_DISALLOWED_TOOLS);
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            cmd.arg("--model").arg(model);
        }
        cmd.arg("-p").arg(prompt);
        Ok(cmd)
    }
}

/// `streaming-messages-json` result, plus Grok's cost and stop reason
pub fn find_grok_result(ndjson: &str) -> Option<super::AgentResult> {
    let mut result = claude::find_claude_result(ndjson)?;
    let Some((line, _)) = claude::find_ndjson_result_line(ndjson.trim()) else {
        return Some(result);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
        return Some(result);
    };
    if result.cost_usd.is_none() {
        result.cost_usd = val
            .get("total_cost_usd")
            .and_then(serde_json::Value::as_f64);
    }
    if val.get("stop_reason").and_then(|v| v.as_str()) == Some("max_tokens") {
        result.truncated_by_length = true;
    }
    Some(result)
}

fn permission_mode(permissions: &PermissionRules) -> &'static str {
    if permissions.autonomous {
        "bypassPermissions"
    } else if permissions.deny_read_only {
        "dontAsk"
    } else {
        "acceptEdits"
    }
}

fn sandbox_profile(permissions: &PermissionRules) -> &'static str {
    // Grok's own Seatbelt profile cannot start inside the OS sandbox, which already limits it
    if permissions.sandbox == SandboxLevel::Os {
        "off"
    } else if permissions.deny_read_only {
        "read-only"
    } else {
        "off"
    }
}

/// Tools the grok router must not expose. One tool call spends `--max-turns 1`
const ROUTER_DISALLOWED_TOOLS: &str = concat!(
    "read_file,grep,list_dir,search_replace,write,run_terminal_cmd,",
    "web_search,web_fetch,task,todo_write,monitor,search_tool,use_tool,",
    "workflow,enter_plan_mode,exit_plan_mode,ask_user_question,",
    "send_feedback,image_gen,image_edit,image_to_video,reference_to_video"
);

/// Claude tool names that map to a Grok tool id for `--tools` / `--disallowed-tools`
fn grok_tool_id(name: &str) -> Option<&'static str> {
    Some(match name {
        "Read" => "read_file",
        "Grep" => "grep",
        "Glob" => "list_dir",
        "Edit" => "search_replace",
        "Write" => "write",
        "Bash" => "run_terminal_cmd",
        "WebFetch" => "web_fetch",
        "WebSearch" => "web_search",
        "Task" => "task",
        "TodoWrite" => "todo_write",
        _ => return None,
    })
}

fn permission_args(permissions: &PermissionRules) -> Vec<String> {
    if !permissions.allowed_tools.is_empty() {
        return allow_args(permissions);
    }
    deny_args(&permissions.disallowed_tools)
}

fn allow_args(permissions: &PermissionRules) -> Vec<String> {
    let mut tools = Vec::new();
    let mut allows = Vec::new();
    for item in &permissions.allowed_tools {
        if let Some(id) = grok_tool_id(item) {
            if !tools.contains(&id) {
                tools.push(id);
            }
            if (item == "Edit" || item == "Write") && !permissions.allowed_edit_paths.is_empty() {
                for path in &permissions.allowed_edit_paths {
                    allows.push(format!("{item}({}/**)", path.display()));
                }
            }
        } else if item.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
            // CLI command names become shell allow rules. PascalCase leftovers
            // such as Skill are Claude-only tools, not shell commands
            allows.push(format!("Bash({item} *)"));
        }
    }
    // An allowlist does not express the rm / git-push bans. Keep those denies.
    let mut args = Vec::new();
    if !tools.is_empty() {
        args.push("--tools".to_string());
        args.push(shell_single_quote(&tools.join(",")));
    }
    for rule in allows {
        args.push("--allow".to_string());
        args.push(shell_single_quote(&rule));
    }
    args.extend(deny_args(&permissions.disallowed_tools));
    args
}

fn deny_args(rules: &[String]) -> Vec<String> {
    let mut remove = Vec::new();
    let mut denies = Vec::new();
    for rule in rules {
        match rule.as_str() {
            "Read" | "Grep" | "Glob" | "Edit" | "Write" | "Bash" => {
                if let Some(id) = grok_tool_id(rule)
                    && !remove.contains(&id)
                {
                    remove.push(id);
                }
            }
            _ => denies.push(rule.as_str()),
        }
    }
    let mut args = Vec::new();
    if !remove.is_empty() {
        args.push("--disallowed-tools".to_string());
        args.push(shell_single_quote(&remove.join(",")));
    }
    for rule in denies {
        args.push("--deny".to_string());
        args.push(shell_single_quote(rule));
    }
    args
}

/// `type:error` messages. These are startup failures, not assistant prose.
fn startup_errors(stdout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if val.get("type").and_then(|t| t.as_str()) != Some("error") {
            continue;
        }
        if let Some(message) = val.get("message").and_then(|m| m.as_str())
            && !message.is_empty()
        {
            out.push(message.to_string());
        }
    }
    out
}

const GROK_AUTH_PHRASES: [&str; 6] = [
    "not logged in",
    "please log in",
    "grok login",
    "xai_api_key",
    "authentication failed",
    "could not refresh",
];

/// Grok phrases the shared classifier does not already name. The error holds the matching line
fn classify_grok_message(text: &str) -> Option<AgentError> {
    for line in text.lines() {
        let lower = line.to_lowercase();
        let message = line.trim().to_string();
        if GROK_AUTH_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(AgentError::Auth { message });
        }
        if lower.contains("permission required") {
            return Some(AgentError::PermissionDenied { message });
        }
        if lower.contains("the wait for background work ran out") {
            return Some(AgentError::Timeout {
                elapsed: Duration::from_secs(GROK_BACKGROUND_WAIT_SECS),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::engine::runner::parse_session_output;
    use crate::engine::runner::session::SessionOutput;

    fn runner() -> GrokRunner {
        GrokRunner
    }

    fn perms(autonomous: bool, disallowed: &[&str], allowed: &[&str]) -> PermissionRules {
        PermissionRules {
            autonomous,
            sandbox: SandboxLevel::WorkspaceWrite,
            disallowed_tools: disallowed.iter().map(|s| (*s).to_string()).collect(),
            allowed_tools: allowed.iter().map(|s| (*s).to_string()).collect(),
            allowed_edit_paths: vec![],
            deny_read_only: false,
            extra_writable_dirs: vec![],
        }
    }

    #[test]
    fn grok_s_own_sandbox_is_off_inside_the_os_sandbox() {
        let chat = PermissionRules {
            deny_read_only: true,
            ..PermissionRules::default()
        };
        assert_eq!(sandbox_profile(&chat), "read-only");
        let sandboxed_chat = PermissionRules {
            sandbox: SandboxLevel::Os,
            ..chat
        };
        assert_eq!(sandbox_profile(&sandboxed_chat), "off");
    }

    #[test]
    fn build_command_autonomous_denies_rm_and_passes_files() {
        let cmd = runner().build_command(
            Some("fast"),
            "timeout 1800",
            "/tmp/sys.txt",
            "/tmp/msg.txt",
            &perms(true, &["Bash(rm *)", "Bash(git push*)"], &[]),
        );
        assert!(cmd.starts_with("timeout 1800 grok "), "{cmd}");
        assert!(cmd.contains("--model 'fast'"), "{cmd}");
        assert!(
            cmd.contains("--output-format streaming-messages-json"),
            "{cmd}"
        );
        assert!(cmd.contains("--permission-mode bypassPermissions"), "{cmd}");
        assert!(cmd.contains("--sandbox off"), "{cmd}");
        assert!(cmd.contains("--no-plan"), "{cmd}");
        assert!(cmd.contains("--no-wait-for-background"), "{cmd}");
        assert!(cmd.contains("--deny 'Bash(rm *)'"), "{cmd}");
        assert!(cmd.contains("--deny 'Bash(git push*)'"), "{cmd}");
        assert!(cmd.contains("--prompt-file '/tmp/msg.txt'"), "{cmd}");
        assert!(
            cmd.contains("--system-prompt-override \"$(cat '/tmp/sys.txt')\""),
            "{cmd}"
        );
        assert!(!cmd.contains("< "), "{cmd}");
    }

    #[test]
    fn build_command_omits_empty_model() {
        let cmd = runner().build_command(
            Some(""),
            "",
            "/tmp/sys.txt",
            "/tmp/msg.txt",
            &perms(true, &[], &[]),
        );
        assert!(!cmd.contains("--model"), "{cmd}");
    }

    #[test]
    fn build_command_supervised_accepts_edits() {
        let cmd = runner().build_command(
            None,
            "",
            "/tmp/sys.txt",
            "/tmp/msg.txt",
            &perms(false, &[], &[]),
        );
        assert!(cmd.contains("--permission-mode acceptEdits"), "{cmd}");
    }

    #[test]
    fn build_command_read_only_removes_read_tools() {
        let rules = PermissionRules::deny_read_only();
        let cmd = runner().build_command(None, "", "/tmp/sys.txt", "/tmp/msg.txt", &rules);
        assert!(cmd.contains("--sandbox read-only"), "{cmd}");
        assert!(cmd.contains("--permission-mode bypassPermissions"), "{cmd}");
        assert!(cmd.contains("read_file"), "{cmd}");
        assert!(cmd.contains("grep"), "{cmd}");
        assert!(cmd.contains("list_dir"), "{cmd}");
        assert!(cmd.contains("--deny 'Bash(cat *)'"), "{cmd}");
    }

    #[test]
    fn build_command_allowlist_keeps_destructive_denies() {
        let mut rules = perms(true, &["Bash(rm *)"], &["Edit", "Write", "Bash", "git"]);
        rules.allowed_edit_paths = vec![PathBuf::from("/work/tree")];
        let cmd = runner().build_command(None, "", "/tmp/sys.txt", "/tmp/msg.txt", &rules);
        assert!(
            cmd.contains("--tools 'search_replace,write,run_terminal_cmd'"),
            "{cmd}"
        );
        assert!(cmd.contains("--allow 'Edit(/work/tree/**)'"), "{cmd}");
        assert!(cmd.contains("--allow 'Write(/work/tree/**)'"), "{cmd}");
        assert!(cmd.contains("--allow 'Bash(git *)'"), "{cmd}");
        assert!(cmd.contains("--deny 'Bash(rm *)'"), "{cmd}");
    }

    #[test]
    fn parse_response_reads_messages_result() {
        let raw = concat!(
            r#"{"type":"system","subtype":"init","model":"test"}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"status\":\"done\",\"summary\":\"shipped\",\"accomplished\":[\"a\"],\"remaining\":[],\"files\":[]}","usage":{"input_tokens":8,"output_tokens":3},"total_cost_usd":0.02,"duration_ms":40,"stop_reason":"end_turn"}"#,
            "\n",
        );
        let parsed = runner().parse_response(raw).expect("parse");
        assert_eq!(parsed.response.status, "done");
        assert_eq!(parsed.response.summary, "shipped");
        assert_eq!(parsed.input_tokens, Some(8));
        assert_eq!(parsed.output_tokens, Some(3));
    }

    #[test]
    fn find_result_reads_cost_and_max_tokens() {
        let raw = r#"{"type":"result","subtype":"success","is_error":false,"result":"partial","usage":{"input_tokens":1,"output_tokens":2},"total_cost_usd":1.5,"stop_reason":"max_tokens"}"#;
        let result = find_grok_result(raw).expect("result");
        assert_eq!(result.result_text, "partial");
        assert_eq!(result.cost_usd, Some(1.5));
        assert!(result.truncated_by_length);
        assert_eq!(result.input_tokens, Some(1));
    }

    #[test]
    fn classify_error_rate_limit_from_error_event() {
        let stdout = r#"{"type":"error","message":"429 Too Many Requests"}"#;
        let err = runner().classify_error(1, stdout, "");
        assert!(matches!(err, AgentError::RateLimit { .. }), "{err}");
    }

    #[test]
    fn classify_error_model_unavailable() {
        let stdout = r#"{"type":"error","message":"The model `missing` is not supported"}"#;
        let err = runner().classify_error(1, stdout, "");
        match err {
            AgentError::ModelUnavailable { model, .. } => assert_eq!(model, "missing"),
            other => panic!("expected model unavailable, got {other}"),
        }
    }

    #[test]
    fn classify_error_login_is_auth() {
        let stdout = r#"{"type":"error","message":"Not logged in. Run grok login."}"#;
        let err = runner().classify_error(1, stdout, "");
        assert!(matches!(err, AgentError::Auth { .. }), "{err}");
    }

    #[test]
    fn classify_error_time_limit_ignores_auth_and_credit_phrases_in_tool_output() {
        let stdout = [
            r#"{"type":"system","subtype":"init","session_id":"s1"}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"grok login is ~/.grok/auth.json plus XAI_API_KEY. payment required, out of credits"}]}}"#,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"stop_reason":"cancelled","errors":["cancelled"]}"#,
        ]
        .join("\n");
        let err = runner().classify_error(124, &stdout, "");
        assert!(matches!(err, AgentError::Timeout { .. }), "{err}");
    }

    #[test]
    fn classify_error_prefers_the_error_event_over_a_login_phrase_in_tool_output() {
        let filler = "x".repeat(4000);
        let stdout = [
            r#"{"type":"system","subtype":"init","session_id":"s1"}"#.to_string(),
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","content":"{filler} run grok login first {filler}"}}]}}}}"#
            ),
            r#"{"type":"error","message":"rate limit reached, try again later"}"#.to_string(),
        ]
        .join("\n");
        let err = runner().classify_error(1, &stdout, "");
        assert!(matches!(err, AgentError::RateLimit { .. }), "{err}");
    }

    #[test]
    fn classify_error_login_message_is_the_matching_line() {
        let stdout = [
            r#"{"type":"system","subtype":"init","session_id":"s1"}"#,
            r#"{"type":"error","message":"Not logged in"}"#,
        ]
        .join("\n");
        match runner().classify_error(1, &stdout, "") {
            AgentError::Auth { message } => assert_eq!(message, "Not logged in"),
            other => panic!("expected auth, got {other}"),
        }
    }

    #[test]
    fn classify_error_permission_required() {
        let stdout =
            r#"{"type":"error","message":"permission required: Edit calc.py was not run"}"#;
        let err = runner().classify_error(1, stdout, "");
        assert!(matches!(err, AgentError::PermissionDenied { .. }), "{err}");
    }

    #[test]
    fn router_command_disallows_leftover_tools() {
        let cmd = runner()
            .router_command("classify this task", None)
            .expect("router command");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let disallowed = args
            .windows(2)
            .find(|pair| pair[0] == "--disallowed-tools")
            .map(|pair| pair[1].as_str())
            .expect("disallowed-tools flag");
        for tool in ["search_tool", "use_tool", "todo_write", "workflow"] {
            assert!(
                disallowed.split(',').any(|name| name == tool),
                "{tool} missing from {disallowed}"
            );
        }
    }

    #[test]
    fn classify_error_background_wait_expiry_is_timeout() {
        let stdout = r#"{"type":"error","message":"the wait for background work ran out after 600 s and exit stopped 1 background task. Pass --background-wait-timeout <secs> to wait longer, or --no-wait-for-background to exit as soon as the prompt's turn ends"}"#;
        let err = runner().classify_error(1, stdout, "");
        assert!(matches!(err, AgentError::Timeout { .. }), "{err}");
    }

    #[test]
    fn parse_session_output_background_wait_envelope_is_timeout() {
        let ndjson = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":12,"errors":["the wait for background work ran out after 600 s and exit stopped 1 background task. Pass --background-wait-timeout <secs> to wait longer, or --no-wait-for-background to exit as soon as the prompt's turn ends"],"costUSD":2.01,"usage":{"input_tokens":100,"output_tokens":50}}"#;
        let session = SessionOutput {
            exit_code: 1,
            raw_stdout: ndjson.to_string(),
            raw_stderr: String::new(),
            elapsed_secs: Some(1313),
            sandbox_error: None,
        };
        let err = parse_session_output("489522", "grok", &runner(), &session)
            .expect_err("background-wait expiry should be an error");
        match err {
            AgentError::Timeout { elapsed } => {
                assert_eq!(elapsed, Duration::from_secs(1313));
            }
            other => panic!("expected Timeout, got {other}"),
        }
    }
}
