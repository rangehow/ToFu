//! Single canonical authority for terminal Turn `settlement.resumeOptions` and
//! replayable tool-round prefix calculation.
//!
//! Shared across `tofu-turn-lifecycle` (`build_settlement_payload`), `tofu-db`
//! (crash/restart recovery), and `tofu-core-rs` (`LiveProjection::prepare`) so
//! live settlement, crash recovery, and projection builders never drift.

use serde_json::{json, Value};

/// Summary of the longest replayable prefix of `projection.toolRounds`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReplayPrefix {
    pub replayable_rows: usize,
    pub blocked_position: Option<usize>,
    pub blocked_reason: &'static str,
    pub retained_positions: Vec<usize>,
}

/// Pure inputs to [`build_terminal_resume_options`].
#[derive(Debug, Clone)]
pub struct TerminalResumeSpec<'a> {
    pub status: &'a str,
    pub content_tail: bool,
    pub has_thinking: bool,
    pub is_pause_cause: bool,
    pub usage_unconfirmed: bool,
    pub checkpoint_available: bool,
    /// Historical/restart projections advertise `checkpoint_resume` for a
    /// prose-only tail even when `replayable_rounds_len == 0`. Live failed
    /// settlements with zero replayable tool rounds fall straight through to
    /// `regenerate` because rewinding prose alone leaves an empty Turn and
    /// attended checkpoint rewind requires at least one retained tool round.
    pub allow_prose_only_checkpoint_resume: bool,
    pub replayable_rounds_len: usize,
    pub blocked_position: Option<i64>,
    pub blocked_reason: Option<&'a str>,
    pub gap_round: Option<&'a Value>,
    pub kept_boundary: i64,
    pub retained_positions: Value,
}

/// Returns `true` when `error` represents an unconfirmed token-usage refusal
/// that must stand down from ordinary in-place checkpoint continuation.
pub fn is_usage_unconfirmed_error(error: &Value) -> bool {
    error.is_object()
        && error.get("kind").and_then(Value::as_str) == Some("execution_token_usage_unknown")
        && error.get("source").and_then(Value::as_str) != Some("execution-budget")
}

/// Returns `true` when an attempt `config` carries a finite `executionLimits`
/// cap (`max_tokens`, `max_tool_calls`, or `deadline`).
pub fn has_bounded_execution_limits(config: &Value) -> bool {
    config
        .get("executionLimits")
        .and_then(Value::as_object)
        .is_some_and(|limits| {
            ["max_tokens", "max_tool_calls", "deadline"]
                .iter()
                .any(|key| limits.get(*key).is_some_and(|value| !value.is_null()))
        })
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn value_to_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn recovery_round_is_superseded(round: &Value) -> bool {
    let Some(round) = round.as_object() else {
        return false;
    };
    if round
        .get("_providerAttemptDiscarded")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let Some(first_result) = round
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .and_then(Value::as_object)
    else {
        return false;
    };
    if first_result.get("badge").and_then(Value::as_str) != Some("superseded") {
        return false;
    }
    let fetched_characters = first_result
        .get("fetchedChars")
        .and_then(Value::as_f64)
        .is_some_and(|value| value > 0.0);
    round.get("toolContent").is_none_or(Value::is_null)
        && first_result.get("fetched").and_then(Value::as_bool) != Some(true)
        && !fetched_characters
}

fn recovery_caller_is_valid(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(caller) = value.as_object() else {
        return false;
    };
    let identity = match caller.get("type").and_then(Value::as_str) {
        Some("program") => caller.get("caller_id"),
        Some("multi_agent") => caller.get("agent_name"),
        _ => return false,
    };
    identity
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|identity| !identity.is_empty() && identity.chars().count() <= 512)
}

fn recovery_arguments_are_replayable(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Object(_)) => true,
        // The live sanitizer maps malformed and non-object provider strings
        // to `{}` while preserving their paired error result as the fact.
        Some(Value::String(_)) => true,
        _ => false,
    }
}

/// Inspect `projection.toolRounds` and return the longest protocol-replayable
/// prefix before the first unsettled or malformed tool round.
pub fn recovery_replay_prefix(rounds: &[Value]) -> RecoveryReplayPrefix {
    let mut replayable_rows = 0_usize;
    let mut blocked_position = None;
    let mut blocked_reason = "";
    for (position, value) in rounds.iter().enumerate() {
        let Some(round) = value.as_object() else {
            continue;
        };
        if recovery_round_is_superseded(value) || !round.contains_key("toolCallId") {
            continue;
        }
        let tool_call_id = round.get("toolCallId").and_then(Value::as_str);
        let tool_name = round.get("toolName").and_then(Value::as_str);
        if tool_call_id.is_none_or(|value| value.is_empty() || value.chars().count() > 512) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_call_id";
            break;
        }
        if tool_name.is_none_or(|value| value.is_empty() || value.chars().count() > 512) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_name";
            break;
        }
        if !round.get("toolContent").is_some_and(Value::is_string) {
            blocked_position = Some(position);
            blocked_reason = if round.get("toolContent").is_none_or(Value::is_null) {
                "missing_tool_result"
            } else {
                "invalid_tool_result"
            };
            break;
        }
        if !recovery_caller_is_valid(round.get("caller")) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_caller";
            break;
        }
        if !recovery_arguments_are_replayable(round.get("toolArgs")) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_arguments";
            break;
        }
        replayable_rows += 1;
    }
    let boundary = blocked_position.unwrap_or(rounds.len());
    let retained_positions = (0..boundary)
        .filter(|position| !recovery_round_is_superseded(&rounds[*position]))
        .collect();
    RecoveryReplayPrefix {
        replayable_rows,
        blocked_position,
        blocked_reason,
        retained_positions,
    }
}

/// Build the canonical ordered `settlement.resumeOptions` list for any
/// non-completed terminal Turn (`interrupted`, `truncated`, `failed`).
///
/// Every option rewinds an unfinished prose tail and resends from the last
/// complete message: no provider continues a bare trailing assistant turn.
pub fn build_terminal_resume_options(spec: &TerminalResumeSpec<'_>) -> Vec<Value> {
    let resumable = matches!(spec.status, "interrupted" | "truncated" | "failed")
        && !spec.usage_unconfirmed
        && spec.checkpoint_available;
    let restart_interrupted =
        spec.status == "interrupted" && spec.is_pause_cause && spec.blocked_position.is_none();

    let mut options: Vec<Value> = Vec::new();
    if resumable
        && !spec.content_tail
        && (spec.replayable_rounds_len > 0 || spec.has_thinking || restart_interrupted)
    {
        options.push(json!({
            "operation": "continue",
            "anchor": { "type": "replay_only", "contentChars": 0 },
        }));
    }
    if resumable
        && (spec.replayable_rounds_len > 0
            || (spec.content_tail && spec.allow_prose_only_checkpoint_resume))
    {
        options.push(json!({
            "operation": "checkpoint_resume",
            "anchor": {
                "type": "tool_checkpoint",
                "keptToolRounds": spec.kept_boundary,
                "replayableToolRounds": spec.replayable_rounds_len,
                "retainedToolRoundPositions": spec.retained_positions,
                "content": "",
                "thinking": "",
                "segments": [],
            },
        }));
    }
    if let Some(pos) = spec
        .blocked_position
        .filter(|_| resumable && spec.blocked_reason == Some("missing_tool_result"))
    {
        if let Some(gap) = spec.gap_round.and_then(Value::as_object) {
            if gap.get("toolName").and_then(Value::as_str) == Some("ask_human")
                && gap.get("status").and_then(Value::as_str) == Some("awaiting_human")
            {
                if let Some(gid) = gap
                    .get("guidanceId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let tool_call_id = gap
                        .get("toolCallId")
                        .filter(|v| json_truthy(v))
                        .map(value_to_str)
                        .unwrap_or_default();
                    let question = gap
                        .get("guidanceQuestion")
                        .filter(|v| json_truthy(v))
                        .map(value_to_str)
                        .unwrap_or_default();
                    let response_type = gap
                        .get("guidanceType")
                        .filter(|v| json_truthy(v))
                        .map(value_to_str)
                        .unwrap_or_else(|| "free_text".to_owned());
                    options.push(json!({
                        "operation": "answer_guidance",
                        "anchor": {
                            "type": "human_guidance",
                            "guidanceId": gid,
                            "toolCallId": tool_call_id,
                            "question": question,
                            "responseType": response_type,
                            "roundPosition": pos,
                            "keptToolRounds": spec.kept_boundary,
                            "retainedToolRoundPositions": spec.retained_positions,
                        },
                    }));
                }
            }
        }
    }
    options.push(json!({
        "operation": "regenerate",
        "anchor": { "type": "turn_start" },
    }));
    options
}

/// Convenience entry point for callers that hold raw projection fields
/// (`content`, `thinking`, `toolRounds`).
#[allow(clippy::too_many_arguments)]
pub fn build_terminal_resume_options_from_rounds(
    status: &str,
    content_tail: bool,
    has_thinking: bool,
    rounds: &[Value],
    is_pause_cause: bool,
    usage_unconfirmed: bool,
    checkpoint_available: bool,
    allow_prose_only_checkpoint_resume: bool,
) -> Vec<Value> {
    let prefix = recovery_replay_prefix(rounds);
    let gap_round = prefix.blocked_position.and_then(|pos| rounds.get(pos));
    let kept_boundary = prefix.blocked_position.unwrap_or(rounds.len()) as i64;
    build_terminal_resume_options(&TerminalResumeSpec {
        status,
        content_tail,
        has_thinking,
        is_pause_cause,
        usage_unconfirmed,
        checkpoint_available,
        allow_prose_only_checkpoint_resume,
        replayable_rounds_len: prefix.replayable_rows,
        blocked_position: prefix.blocked_position.map(|pos| pos as i64),
        blocked_reason: (!prefix.blocked_reason.is_empty()).then_some(prefix.blocked_reason),
        gap_round,
        kept_boundary,
        retained_positions: json!(prefix.retained_positions),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done_tool(id: &str, name: &str) -> Value {
        json!({
            "toolCallId": id,
            "toolName": name,
            "toolArgs": "{}",
            "toolContent": "ok",
            "status": "done",
        })
    }

    #[test]
    fn failed_turn_with_completed_tools_and_checkpoint_offers_continue_first() {
        let rounds = vec![done_tool("c1", "read_file"), done_tool("c2", "run_command")];
        let options = build_terminal_resume_options_from_rounds(
            "failed", false, false, &rounds, false, false, true, false,
        );
        let ops: Vec<&str> = options
            .iter()
            .map(|o| o["operation"].as_str().unwrap())
            .collect();
        assert_eq!(ops, vec!["continue", "checkpoint_resume", "regenerate"]);
        assert_eq!(
            options[0]["anchor"],
            json!({"type": "replay_only", "contentChars": 0})
        );
        assert_eq!(options[1]["anchor"]["type"], "tool_checkpoint");
        assert_eq!(options[1]["anchor"]["keptToolRounds"], 2);
        assert_eq!(options[1]["anchor"]["replayableToolRounds"], 2);
        assert_eq!(
            options[1]["anchor"]["retainedToolRoundPositions"],
            json!([0, 1])
        );
    }

    #[test]
    fn failed_turn_with_tools_and_prose_tail_offers_checkpoint_resume_before_regenerate() {
        let rounds = vec![done_tool("c1", "read_file")];
        let options = build_terminal_resume_options_from_rounds(
            "failed", true, false, &rounds, false, false, true, false,
        );
        let ops: Vec<&str> = options
            .iter()
            .map(|o| o["operation"].as_str().unwrap())
            .collect();
        assert_eq!(ops, vec!["checkpoint_resume", "regenerate"]);
    }

    #[test]
    fn failed_turn_without_checkpoint_or_progress_offers_only_regenerate() {
        let rounds = vec![done_tool("c1", "read_file")];
        let no_ckpt = build_terminal_resume_options_from_rounds(
            "failed", false, false, &rounds, false, false, false, false,
        );
        assert_eq!(
            no_ckpt,
            vec![json!({"operation": "regenerate", "anchor": {"type": "turn_start"}})]
        );

        let no_progress = build_terminal_resume_options_from_rounds(
            "failed",
            false,
            false,
            &[],
            false,
            false,
            true,
            false,
        );
        assert_eq!(
            no_progress,
            vec![json!({"operation": "regenerate", "anchor": {"type": "turn_start"}})]
        );

        let prose_only_no_tools = build_terminal_resume_options_from_rounds(
            "failed",
            true,
            false,
            &[],
            false,
            false,
            true,
            false,
        );
        assert_eq!(
            prose_only_no_tools,
            vec![json!({"operation": "regenerate", "anchor": {"type": "turn_start"}})]
        );
    }

    #[test]
    fn usage_unconfirmed_stands_down_to_regenerate_only() {
        let rounds = vec![done_tool("c1", "read_file")];
        let options = build_terminal_resume_options_from_rounds(
            "failed", false, false, &rounds, false, true, true, false,
        );
        assert_eq!(
            options,
            vec![json!({"operation": "regenerate", "anchor": {"type": "turn_start"}})]
        );
    }

    #[test]
    fn has_bounded_execution_limits_distinguishes_capped_from_uncapped_configs() {
        assert!(!has_bounded_execution_limits(&json!({})));
        assert!(!has_bounded_execution_limits(&json!({
            "executionLimits": null
        })));
        assert!(!has_bounded_execution_limits(&json!({
            "executionLimits": {
                "max_tokens": null,
                "max_tool_calls": null,
                "deadline": null,
            }
        })));
        assert!(has_bounded_execution_limits(&json!({
            "executionLimits": { "max_tokens": 1000, "max_tool_calls": null, "deadline": null }
        })));
        assert!(has_bounded_execution_limits(&json!({
            "executionLimits": { "max_tokens": null, "max_tool_calls": 5, "deadline": null }
        })));
        assert!(has_bounded_execution_limits(&json!({
            "executionLimits": { "max_tokens": null, "max_tool_calls": null, "deadline": 123.0 }
        })));
    }
}
