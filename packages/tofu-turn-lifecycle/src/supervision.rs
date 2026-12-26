//! Shared conversation supervision, job status, and title projection helpers.
//!
//! Single canonical source shared by `tofu-core-rs` (engine supervision &
//! coordination tools) and `tofu-front-host` (supervision/attention HTTP routes).

use serde_json::{json, Value};

/// Extract a structured error object from a Turn row or its projection, or
/// synthesize a minimal `{code, detail}` object when `status` is `error`/`failed`.
pub fn extract_turn_error(turn: &Value) -> Option<Value> {
    let status = turn
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(err) = turn
        .pointer("/settlement/error")
        .filter(|v| !v.is_null())
        .or_else(|| turn.get("error").filter(|v| !v.is_null()))
        .or_else(|| turn.pointer("/projection/error").filter(|v| !v.is_null()))
    {
        if err.is_object() {
            return Some(err.clone());
        }
        if let Some(text) = err.as_str().filter(|s| !s.is_empty()) {
            return Some(json!({"code": "turn_error", "detail": text}));
        }
    }
    if matches!(status, "error" | "failed") {
        let detail = tofu_contracts::conversation_supervision::extract_turn_settlement_cause(turn)
            .or_else(|| {
                turn.get("settlementCause")
                    .or_else(|| turn.get("errorMessage"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("turn failed");
        return Some(json!({"code": "turn_failed", "detail": detail}));
    }
    None
}

/// Extract a bounded summary of the most recent assistant reply (or its last tool round).
pub fn extract_last_assistant_summary(turns: &[Value], max_chars: usize) -> Option<String> {
    for turn in turns.iter().rev() {
        let role = turn
            .pointer("/projection/role")
            .or_else(|| turn.get("role"))
            .or_else(|| turn.get("actor"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
        if role != "assistant" && kind != "reply" {
            continue;
        }
        if let Some(content) = turn
            .pointer("/projection/content")
            .or_else(|| turn.get("content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let truncated = tofu_bytes_util::truncate_chars_str(content, max_chars);
            return Some(if truncated.len() < content.len() {
                format!("{truncated}...")
            } else {
                truncated.to_owned()
            });
        }
        if let Some(rounds) = turn
            .pointer("/projection/toolRounds")
            .and_then(Value::as_array)
        {
            if let Some(last_round) = rounds.last() {
                let tool = last_round["toolName"].as_str().unwrap_or("tool");
                let status = last_round["status"].as_str().unwrap_or("running");
                return Some(format!("[{tool}: {status}]"));
            }
        }
    }
    None
}

/// Extract non-empty `taskId` / `task_id` from a worker job document.
pub fn job_task_id(job: &Value) -> Option<&str> {
    job.get("taskId")
        .or_else(|| job.get("task_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// Extract non-empty `attemptId` / `attempt_id` from a worker job document
/// (falling back to stripping `"conversation-attempt:"` from `taskId`).
pub fn job_attempt_id(job: &Value) -> Option<String> {
    job.get("attemptId")
        .or_else(|| job.get("attempt_id"))
        .or_else(|| job.pointer("/payload/attemptId"))
        .or_else(|| job.pointer("/payload/attempt_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            job_task_id(job)
                .and_then(|t| t.strip_prefix("conversation-attempt:"))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

/// True when a `running` / `claimed` worker job's lease has expired before `now_ms`.
pub fn is_job_expired(job: &Value, now_ms: u64) -> bool {
    let status = job
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status != "running" && status != "claimed" {
        return false;
    }
    job.get("leaseExpiresAtMs")
        .or_else(|| job.get("lease_expires_at_ms"))
        .and_then(Value::as_u64)
        .is_some_and(|exp| exp > 0 && exp < now_ms)
}

/// Extract a trimmed non-empty conversation title from `metadata.title` or `title`.
pub fn conversation_title_from_doc(doc: &Value) -> Option<String> {
    let obj = doc.as_object()?;
    let title = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("title"))
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(title.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervision_helpers_extract_turn_job_and_title_fields() {
        let turn_err = json!({"status": "error", "settlementCause": "upstream_timeout"});
        assert_eq!(
            extract_turn_error(&turn_err),
            Some(json!({"code": "turn_failed", "detail": "upstream_timeout"}))
        );

        let turns = vec![
            json!({"kind": "reply", "projection": {"role": "assistant", "content": "你好世界"}}),
        ];
        assert_eq!(
            extract_last_assistant_summary(&turns, 2).as_deref(),
            Some("你好...")
        );

        let job = json!({"taskId": "conversation-attempt:att-1", "status": "running", "leaseExpiresAtMs": 500});
        assert_eq!(job_attempt_id(&job).as_deref(), Some("att-1"));
        assert!(is_job_expired(&job, 1000));
        assert!(!is_job_expired(&job, 400));

        let doc = json!({"metadata": {"title": "  My Conv  "}});
        assert_eq!(
            conversation_title_from_doc(&doc).as_deref(),
            Some("My Conv")
        );
    }
}
