//! Structured, LLM-readable diagnostics for failed tool calls.
//!
//! Tool failures already live in the Turn transcript (`tool_complete` /
//! `tool_effect`). This module adds one compact `tofu-engine serve:` stderr
//! line per failed call so `server-console.log`, the diagnostics endpoint and
//! `tofu inspect-conversation <id>` can locate the failure by full
//! conversation/task/attempt/turn/tool-call ids without loading storage.
//!
//! Contract: `docs/LOGGING.md` ("Adding a diagnostic"): whole ids as `key=value`
//! fields, stable `event=` name, no raw command text or bodies, credential
//! shapes redacted with `tofu_browser::network_evidence::redact_text`, and the
//! error excerpt bounded to 512 characters.

use std::path::Path;

use tofu_browser::network_evidence::redact_text;

pub(crate) const TOOL_FAILURE_ERROR_MAX_CHARS: usize = 512;

pub(crate) struct ToolFailureLog {
    pub owner: u64,
    pub conversation_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub turn_id: String,
    pub tool_round: u32,
    pub llm_round: u32,
    pub tool: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub program_call_id: Option<String>,
    pub operation_id: Option<String>,
    pub status: String,
    pub effect_state: Option<String>,
    pub workspace: Option<String>,
    pub duration_ms: Option<f64>,
    pub error: String,
}

impl ToolFailureLog {
    /// Stable single-line `key=value` record. Free-form values (`error`,
    /// workspace paths with spaces) are JSON-quoted so a reader can split the
    /// line on the next ` key=` boundary.
    pub fn log_line(&self) -> String {
        let mut fields = vec![
            "event=tool.failed".to_owned(),
            format!("owner={}", self.owner),
            format!("conversation_id={}", log_value(&self.conversation_id)),
            format!("task_id={}", log_value(&self.task_id)),
            format!("attempt_id={}", log_value(&self.attempt_id)),
            format!("turn_id={}", log_value(&self.turn_id)),
            format!("round={}", self.tool_round),
            format!("llm_round={}", self.llm_round),
            format!("tool={}", log_value(&self.tool)),
            format!("call_id={}", log_value(&self.call_id)),
        ];
        if let Some(parent) = self.parent_call_id.as_deref() {
            fields.push(format!("parent_call_id={}", log_value(parent)));
        }
        if let Some(program) = self.program_call_id.as_deref() {
            fields.push(format!("program_call_id={}", log_value(program)));
        }
        if let Some(operation) = self.operation_id.as_deref() {
            fields.push(format!("operation_id={}", log_value(operation)));
        }
        fields.push(format!("status={}", log_value(&self.status)));
        if let Some(state) = self.effect_state.as_deref() {
            fields.push(format!("effect_state={}", log_value(state)));
        }
        if let Some(workspace) = self.workspace.as_deref() {
            fields.push(format!("workspace={}", log_value(workspace)));
        }
        if let Some(duration_ms) = self.duration_ms {
            fields.push(format!("duration_ms={:.1}", duration_ms.max(0.0)));
        }
        let (excerpt, total_chars, truncated) = bounded_error_excerpt(&self.tool, &self.error);
        fields.push(format!("error_chars={total_chars}"));
        if truncated {
            fields.push("error_truncated=yes".to_owned());
        }
        fields.push(format!(
            "error={}",
            serde_json::to_string(&excerpt).unwrap_or_else(|_| "\"\"".to_owned())
        ));
        fields.join(" ")
    }
}

pub(crate) fn emit_tool_failure(log: &ToolFailureLog) {
    eprintln!("tofu-engine serve: {}", log.log_line());
}

/// Record the root cause before the first model round when the attempt's tool
/// workspace is absent (for example a settled Worker worktree that was pruned
/// before a later Turn referenced it).
pub(crate) fn emit_workspace_unavailable(
    owner: u64,
    conversation_id: &str,
    task_id: &str,
    attempt_id: &str,
    turn_id: &str,
    workspace: &Path,
    reason: &str,
) {
    eprintln!(
        "tofu-engine serve: {}",
        workspace_unavailable_log_line(
            owner,
            conversation_id,
            task_id,
            attempt_id,
            turn_id,
            workspace,
            reason,
        )
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn workspace_unavailable_log_line(
    owner: u64,
    conversation_id: &str,
    task_id: &str,
    attempt_id: &str,
    turn_id: &str,
    workspace: &Path,
    reason: &str,
) -> String {
    format!(
        "event=workspace.unavailable owner={owner} conversation_id={} task_id={} attempt_id={} turn_id={} workspace={} reason={}",
        log_value(conversation_id),
        log_value(task_id),
        log_value(attempt_id),
        log_value(turn_id),
        log_value(workspace.to_string_lossy().as_ref()),
        log_value(reason),
    )
}

/// Redact credential shapes, collapse control characters/whitespace onto one
/// line, and bound the excerpt to [`TOOL_FAILURE_ERROR_MAX_CHARS`]. A failed
/// foreground command carries stdout/stderr in its tool result; log only its
/// status markers rather than the output body.
pub(crate) fn bounded_error_excerpt(tool: &str, raw: &str) -> (String, usize, bool) {
    let raw = if tool == "run_command" {
        command_status_summary(raw)
    } else {
        raw.to_owned()
    };
    let redacted = redact_text(&raw);
    let one_line = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let total_chars = one_line.chars().count();
    if total_chars > TOOL_FAILURE_ERROR_MAX_CHARS {
        (
            one_line
                .chars()
                .take(TOOL_FAILURE_ERROR_MAX_CHARS)
                .collect(),
            total_chars,
            true,
        )
    } else {
        (one_line, total_chars, false)
    }
}

fn command_status_summary(raw: &str) -> String {
    let markers: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("[Command ")
                || line.starts_with("[Terminated by signal ")
                || line.starts_with("[exit code:")
                || line.starts_with("[exit status ")
        })
        .collect();
    if markers.is_empty() {
        "command failed (output omitted)".to_owned()
    } else {
        markers.join(" ")
    }
}

/// Render one `key=value` token value. Safe ASCII tokens stay unquoted;
/// anything that could break line/token parsing is JSON-quoted.
pub(crate) fn log_value(value: &str) -> String {
    let safe = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/' | b'@' | b'+')
        });
    if safe {
        value.to_owned()
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_failure_line_carries_full_ids_and_bounded_redacted_error() {
        let long = format!(
            "Error: workspace root unavailable (/repo/data/worktrees/asgn-x): No such file or directory (os error 2)\nBearer abcdefgh1234\n{}",
            "x".repeat(700)
        );
        let line = ToolFailureLog {
            owner: 7,
            conversation_id: "worker-79b7e53a60db254f".into(),
            task_id: "conversation-attempt:472acbd3-702a-440c-99ec-8c230b7715bc".into(),
            attempt_id: "472acbd3-702a-440c-99ec-8c230b7715bc".into(),
            turn_id: "2087d487-e81f-431c-970c-bd482177b88c".into(),
            tool_round: 3,
            llm_round: 2,
            tool: "repo_map".into(),
            call_id: "call_42".into(),
            parent_call_id: Some("call_exec".into()),
            program_call_id: Some("prog_1".into()),
            operation_id: Some("op_1".into()),
            status: "error".into(),
            effect_state: Some("returned".into()),
            workspace: Some("/repo/data/worktrees/asgn-x".into()),
            duration_ms: Some(12.34),
            error: long,
        }
        .log_line();
        for expected in [
            "event=tool.failed",
            "owner=7",
            "conversation_id=worker-79b7e53a60db254f",
            "attempt_id=472acbd3-702a-440c-99ec-8c230b7715bc",
            "turn_id=2087d487-e81f-431c-970c-bd482177b88c",
            "tool=repo_map",
            "call_id=call_42",
            "parent_call_id=call_exec",
            "program_call_id=prog_1",
            "operation_id=op_1",
            "status=error",
            "effect_state=returned",
            "workspace=/repo/data/worktrees/asgn-x",
            "duration_ms=12.3",
            "error_truncated=yes",
        ] {
            assert!(line.contains(expected), "missing `{expected}` in {line}");
        }
        assert!(
            line.contains("workspace root unavailable (/repo/data/worktrees/asgn-x)"),
            "{line}"
        );
        assert!(!line.contains("abcdefgh1234"), "credential leaked: {line}");
        assert!(line.contains("Bearer [redacted]"), "{line}");
        assert!(
            !line.contains('\n'),
            "log line must stay single-line: {line}"
        );
        assert!(line.contains("error_chars="), "{line}");
    }

    #[test]
    fn workspace_unavailable_line_names_full_ids_and_quotes_paths_with_spaces() {
        let line = workspace_unavailable_log_line(
            1,
            "worker-79b7e53a60db254f",
            "conversation-attempt:472acbd3",
            "472acbd3",
            "2087d487",
            Path::new("/repo/data/worktrees/asgn with space"),
            "No such file or directory (os error 2)",
        );
        for expected in [
            "event=workspace.unavailable",
            "owner=1",
            "conversation_id=worker-79b7e53a60db254f",
            "task_id=conversation-attempt:472acbd3",
            "attempt_id=472acbd3",
            "turn_id=2087d487",
            "workspace=\"/repo/data/worktrees/asgn with space\"",
            "reason=\"No such file or directory (os error 2)\"",
        ] {
            assert!(line.contains(expected), "missing `{expected}` in {line}");
        }
    }

    #[test]
    fn run_command_failure_logs_status_markers_not_command_output() {
        let raw = "TOPSECRET_OUTPUT_LINE\nanother body line\n[Command timed out]\n[exit code: 124]";
        let (excerpt, total_chars, truncated) = bounded_error_excerpt("run_command", raw);
        assert!(!excerpt.contains("TOPSECRET_OUTPUT_LINE"), "{excerpt}");
        assert!(!excerpt.contains("another body line"), "{excerpt}");
        assert!(excerpt.contains("[Command timed out]"), "{excerpt}");
        assert!(excerpt.contains("[exit code: 124]"), "{excerpt}");
        assert_eq!(total_chars, excerpt.chars().count());
        assert!(!truncated);
    }

    #[test]
    fn log_value_quotes_unsafe_paths_and_empty_ids() {
        assert_eq!(log_value("worker-1"), "worker-1");
        assert_eq!(log_value(""), "\"\"");
        assert_eq!(
            log_value("/tmp/with space/worktree"),
            "\"/tmp/with space/worktree\""
        );
    }
}
