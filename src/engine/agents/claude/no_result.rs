//! A Claude Code stream that ends with no `type:result` line. For Claude itself that is a run
//! that was killed. Some models behind a wrapper never write the line, and for an agent listed
//! in `workflow.done_without_result` the stream is read as a finished run

use crate::engine::agents::parser::AgentResponse;
use crate::engine::agents::{ParsedResponse, truncate_str};

fn assistant_messages(raw: &str) -> impl Iterator<Item = serde_json::Value> + '_ {
    raw.lines().filter_map(|line| {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let val: serde_json::Value = serde_json::from_str(line).ok()?;
        match val.get("type").and_then(|t| t.as_str()) {
            Some("assistant") => Some(val),
            _ => None,
        }
    })
}

fn message_content(val: &serde_json::Value) -> Option<&[serde_json::Value]> {
    val.get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .map(Vec::as_slice)
}

/// Count Edit and Write tool_use events in NDJSON stream output.
fn count_edit_tools(raw: &str) -> usize {
    let mut count = 0;
    for val in assistant_messages(raw) {
        let Some(content) = message_content(&val) else {
            continue;
        };
        for item in content {
            if item.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name == "Edit" || name == "Write" || name == "NotebookEdit" {
                    count += 1;
                }
            }
        }
    }
    count
}

/// Extract the last assistant text message from NDJSON stream output.
fn extract_last_assistant_text(raw: &str) -> Option<String> {
    let mut last_text = None;
    for val in assistant_messages(raw) {
        let Some(content) = message_content(&val) else {
            continue;
        };
        for item in content {
            if item.get("type").and_then(|v| v.as_str()) == Some("text")
                && let Some(text) = item.get("text").and_then(|v| v.as_str())
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    last_text = Some(trimmed.to_string());
                }
            }
        }
    }
    last_text
}

/// Extract token usage from NDJSON stream by summing assistant message usage fields.
fn extract_stream_usage(raw: &str) -> (Option<u64>, Option<u64>) {
    let mut total_input: u64 = 0;
    let mut total_output: u64 = 0;
    let mut found = false;
    for val in assistant_messages(raw) {
        if let Some(usage) = val.get("message").and_then(|m| m.get("usage")) {
            if let Some(inp) = usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
            {
                total_input = total_input.max(inp); // take max (cumulative reported)
                found = true;
            }
            if let Some(out) = usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
            {
                total_output = total_output.max(out);
                found = true;
            }
        }
    }
    if found {
        (Some(total_input), Some(total_output))
    } else {
        (None, None)
    }
}

/// The last assistant text of the stream, for the review pipeline
pub(super) fn last_assistant_text(raw: &str) -> Option<String> {
    extract_last_assistant_text(raw)
}

/// A response built from the stream. The status is always `done`: the response handler checks
/// the worktree for real changes and routes the task again when there are none
pub(super) fn response_from_stream(raw: &str) -> ParsedResponse {
    let edit_count = count_edit_tools(raw);
    let summary = extract_last_assistant_text(raw).unwrap_or_default();
    let (input_tokens, output_tokens) = extract_stream_usage(raw);

    tracing::info!(
        edit_count,
        summary_len = summary.len(),
        "built a response from a stream with no result event"
    );

    ParsedResponse {
        response: AgentResponse {
            status: "done".to_string(),
            summary: truncate_str(&summary, 500).to_string(),
            accomplished: vec![],
            remaining: vec![],
            files: vec![],
            error: None,
            input_tokens,
            output_tokens,
            learnings: vec![],
            delegations: vec![],
            screenshots: vec![],
            screenshot_note: None,
        },
        input_tokens,
        output_tokens,
        cost_usd: None,
        duration_ms: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::agents::AgentRunner;
    use crate::engine::agents::claude::ClaudeRunner;

    #[test]
    fn count_edit_tools_finds_edits() {
        let raw = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{}}]}}"#;
        assert_eq!(count_edit_tools(raw), 2);
    }

    #[test]
    fn count_edit_tools_zero_on_read_only() {
        let raw = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{}}]}}"#;
        assert_eq!(count_edit_tools(raw), 0);
    }

    #[test]
    fn extract_last_text_gets_final_message() {
        let raw = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"first message"}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{}}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"final summary"}]}}"#;
        assert_eq!(
            extract_last_assistant_text(raw),
            Some("final summary".to_string())
        );
    }

    #[test]
    fn a_stream_with_no_result_is_done() {
        let runner = ClaudeRunner::new("wrapper").done_without_result(true);
        // No result event, just assistant messages
        let raw = r#"{"type":"system","subtype":"init","model":"claude-opus-4-6"}
{"type":"assistant","message":{"content":[{"type":"text","text":"analyzing code"}],"usage":{"input_tokens":1000,"output_tokens":200}}}"#;
        let result = runner.parse_response(raw);
        assert!(result.is_ok());
        let parsed = result.unwrap();
        assert_eq!(parsed.response.status, "done");
        assert!(parsed.response.summary.contains("analyzing code"));
    }

    #[test]
    fn a_stream_with_a_result_is_parsed_as_usual() {
        let runner = ClaudeRunner::new("wrapper").done_without_result(true);
        let raw = r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"status\":\"done\",\"summary\":\"fixed it\"}","duration_ms":5000}"#;
        let result = runner.parse_response(raw);
        assert!(result.is_ok());
        let parsed = result.unwrap();
        assert_eq!(parsed.response.summary, "fixed it");
    }

    #[test]
    fn count_edit_tools_counts_notebook_edit_and_skips_noise() {
        let raw = r#"
not json
{"type":"user","message":{"content":[{"type":"tool_use","name":"Edit"}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"NotebookEdit"}]}}
"#;
        assert_eq!(count_edit_tools(raw), 1);
    }

    #[test]
    fn extract_last_text_skips_blank_assistant_text() {
        let raw = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"kept"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"   "}]}}"#;
        assert_eq!(extract_last_assistant_text(raw), Some("kept".to_string()));
    }

    #[test]
    fn extract_stream_usage_takes_max_not_sum() {
        let raw = r#"{"type":"assistant","message":{"usage":{"input_tokens":100,"output_tokens":20}}}
{"type":"system","message":{"usage":{"input_tokens":999,"output_tokens":999}}}
{"type":"assistant","message":{"usage":{"input_tokens":250,"output_tokens":15}}}"#;
        assert_eq!(extract_stream_usage(raw), (Some(250), Some(20)));
    }

    #[test]
    fn extract_stream_usage_is_none_without_assistant_usage() {
        let raw = r#"{"type":"system","message":{"usage":{"input_tokens":1,"output_tokens":1}}}
not json"#;
        assert_eq!(extract_stream_usage(raw), (None, None));
    }

    #[test]
    fn the_summary_is_cut_at_500_bytes() {
        let runner = ClaudeRunner::new("wrapper").done_without_result(true);
        let text = "é".repeat(400);
        let raw = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#
        );
        let parsed = runner.parse_response(&raw).unwrap();
        assert_eq!(parsed.response.summary, "é".repeat(250));
    }

    const NO_RESULT: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"looked at the code"}]}}"#;

    #[test]
    fn without_the_setting_a_stream_with_no_result_is_an_error() {
        let runner = ClaudeRunner::new("claude");
        assert!(runner.parse_response(NO_RESULT).is_err());
    }

    #[test]
    fn extract_text_falls_back_to_the_last_assistant_text() {
        let lenient = ClaudeRunner::new("wrapper").done_without_result(true);
        assert_eq!(
            lenient.extract_text(NO_RESULT).unwrap(),
            "looked at the code"
        );
        assert!(lenient.parse_response("  ").is_err());
    }
}
