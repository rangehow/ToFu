//! Result compression, synthesis formatting, SubTaskSpec validation, and
//! SwarmEvent serialization / legacy projection.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

pub const MAX_COMPRESSED_RESULT_CHARS: usize = 8000;

/// Format a non-negative integer with thousands commas (Python `{n:,}`).
pub fn format_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Compress a sub-agent's result for master consumption
/// (matches `lib/swarm/result_format.py:compress_result`).
pub fn compress_result(text: Option<&str>, max_chars: usize, _role: &str) -> String {
    let Some(raw) = text else {
        return "(no result)".to_owned();
    };
    if raw.trim().is_empty() {
        return if raw.is_empty() {
            "(no result)".to_owned()
        } else {
            "(no output)".to_owned()
        };
    }

    let char_count = raw.chars().count();
    if char_count <= max_chars {
        return raw.to_owned();
    }

    if let Ok(re) = Regex::new(r"(?m)(```[\s\S]*?```)") {
        let code_blocks: Vec<&str> = re
            .captures_iter(raw)
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect();
        if !code_blocks.is_empty() {
            let preserved_code = code_blocks.join("\n\n");
            let preserved_len = preserved_code.chars().count();
            if (preserved_len as f64) < (max_chars as f64) * 0.8 {
                let remaining = max_chars as isize - preserved_len as isize - 50;
                let before_budget = (remaining / 2).max(100) as usize;
                let first_idx = raw.find(code_blocks[0]).unwrap_or(0);
                let before_code = &raw[..first_idx];
                let before_truncated: String = before_code.chars().take(before_budget).collect();
                let combined = format!(
                    "{}\n\n{}\n\n[… remaining output truncated]",
                    before_truncated.trim_end(),
                    preserved_code
                );
                return combined.chars().take(max_chars + 20).collect();
            }
        }
    }

    let marker = " … ";
    let marker_len = marker.chars().count();
    if max_chars < marker_len + 10 {
        return raw.chars().take(max_chars).collect();
    }
    let available = max_chars - marker_len;
    let head_size = ((available as f64) * 0.75) as usize;
    let tail_size = available - head_size;
    let head: String = raw.chars().take(head_size).collect();
    let tail_skip = char_count.saturating_sub(tail_size);
    let tail: String = raw.chars().skip(tail_skip).collect();
    format!("{head}{marker}{tail}")
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MasterFormatItem {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub retry_count: i64,
    #[serde(default)]
    pub final_answer: String,
    #[serde(default)]
    pub error_message: String,
    #[serde(default)]
    pub rounds_used: i64,
    #[serde(default)]
    pub total_tokens: i64,
}

/// Format multiple sub-agent results into a text block for the master
/// (matches `lib/swarm/result_format.py:format_sub_results_for_master`).
pub fn format_sub_results_for_master(
    results: &[MasterFormatItem],
    max_chars_per_result: usize,
) -> String {
    if results.is_empty() {
        return "(no sub-agent results)".to_owned();
    }
    let mut parts = Vec::with_capacity(results.len());
    for (i, item) in results.iter().enumerate() {
        let status_icon = if item.status == "completed" {
            "[OK]"
        } else {
            "[FAILED]"
        };
        let retried = if item.retry_count > 0 {
            format!(" (retried {}x)", item.retry_count)
        } else {
            String::new()
        };
        let obj_head: String = item.objective.chars().take(80).collect();
        let mut header = format!(
            "## Agent {}: [{}] {}\nStatus: {} {}{}",
            i + 1,
            item.role,
            obj_head,
            status_icon,
            item.status,
            retried
        );
        if item.rounds_used != 0 {
            header.push_str(&format!(" | Rounds: {}", item.rounds_used));
        }
        if item.total_tokens != 0 {
            header.push_str(&format!(" | Tokens: {}", format_commas(item.total_tokens)));
        }

        let body = if item.status == "failed" {
            let err_txt = if item.error_message.is_empty() {
                "(no error message)"
            } else {
                &item.error_message
            };
            let mut b = format!("Error: {err_txt}");
            if !item.final_answer.is_empty() {
                b.push_str(&format!(
                    "\nPartial output: {}",
                    compress_result(Some(&item.final_answer), max_chars_per_result / 2, "")
                ));
            }
            b
        } else {
            compress_result(Some(&item.final_answer), max_chars_per_result, "")
        };
        parts.push(format!("{header}\n\n{body}"));
    }
    parts.join("\n\n---\n\n")
}

const SUBTASK_SPEC_FIELDS: &[&str] = &[
    "role",
    "objective",
    "context",
    "depends_on",
    "id",
    "priority",
    "tools_hint",
    "timeout_seconds",
    "max_retries",
    "model_override",
    "model_tier",
    "execution_limits",
    "tools",
    "output_schema",
    "retained_agent_id",
    "retained_scope",
    "retained_run_id",
    "retained_execution_context",
    "required_for_completion",
];

/// Validate and normalize a `SubTaskSpec.from_dict(d)` input.
pub fn validate_subtask_spec_dict(d: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    if d.contains_key("max_rounds") {
        return Err(
            "max_rounds has been removed; sub-agents run until the model naturally completes"
                .to_owned(),
        );
    }
    if let Some(rfc) = d.get("required_for_completion") {
        if !rfc.is_boolean() {
            return Err("required_for_completion must be boolean".to_owned());
        }
    }
    let mut out = Map::new();
    for &key in SUBTASK_SPEC_FIELDS {
        if let Some(v) = d.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    if !out.contains_key("id") {
        let short_id = Uuid::new_v4().to_string()[..8].to_owned();
        out.insert("id".to_owned(), Value::String(short_id));
    }
    Ok(out)
}

/// Project `SwarmEvent.to_dict()` (omit empty/zero fields except timestamp).
pub fn swarm_event_to_dict(event: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in event {
        if k == "timestamp" {
            out.insert(k.clone(), v.clone());
        } else if k == "metadata" {
            if let Some(m) = v.as_object() {
                if !m.is_empty() {
                    out.insert(k.clone(), v.clone());
                }
            }
        } else if let Some(s) = v.as_str() {
            if !s.is_empty() {
                out.insert(k.clone(), v.clone());
            }
        } else if let Some(n) = v.as_f64() {
            if n != 0.0 {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// Project `SwarmEvent.to_legacy()` payload fields (caller wraps with `build_event` or merges).
pub fn swarm_event_to_legacy_fields(event: &Map<String, Value>) -> Value {
    let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let mapped_type = match ev_type {
        "agent_start" => "swarm_agent_phase".to_owned(),
        "agent_complete" | "agent_failed" => "swarm_agent_complete".to_owned(),
        "agent_retry" => "swarm_agent_phase".to_owned(),
        "progress" => "swarm_agent_progress".to_owned(),
        other => format!("swarm_{other}"),
    };

    let text = event.get("text").and_then(Value::as_str).unwrap_or("");
    let phase = event.get("phase").and_then(Value::as_str).unwrap_or("");
    let status = event.get("status").and_then(Value::as_str).unwrap_or("");
    let agent_id = event.get("agent_id").and_then(Value::as_str).unwrap_or("");
    let role = event.get("role").and_then(Value::as_str).unwrap_or("");
    let total_agents = event
        .get("total_agents")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completed_agents = event
        .get("completed_agents")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let duration_s = event
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let tokens = event.get("tokens").and_then(Value::as_i64).unwrap_or(0);
    let round_num = event.get("round_num").and_then(Value::as_i64).unwrap_or(0);

    let mut fields = Map::new();
    fields.insert("content".to_owned(), Value::String(text.to_owned()));
    match ev_type {
        "agent_start" => {
            fields.insert("phase".to_owned(), Value::String("running".to_owned()));
        }
        "agent_retry" => {
            fields.insert("phase".to_owned(), Value::String("running".to_owned()));
            fields.insert("status".to_owned(), Value::String("retrying".to_owned()));
        }
        "agent_failed" => {
            fields.insert("status".to_owned(), Value::String("error".to_owned()));
        }
        _ => {
            if !phase.is_empty() {
                fields.insert("phase".to_owned(), Value::String(phase.to_owned()));
            }
        }
    }
    if !status.is_empty() && !fields.contains_key("status") {
        fields.insert("status".to_owned(), Value::String(status.to_owned()));
    }
    if !agent_id.is_empty() {
        fields.insert("agentId".to_owned(), Value::String(agent_id.to_owned()));
    }
    if !role.is_empty() {
        fields.insert("role".to_owned(), Value::String(role.to_owned()));
    }
    if total_agents != 0 {
        fields.insert("total_agents".to_owned(), json!(total_agents));
        fields.insert("completed_agents".to_owned(), json!(completed_agents));
    }
    if duration_s != 0.0 {
        let rounded = (duration_s * 100.0).round() / 100.0;
        fields.insert("duration_s".to_owned(), json!(rounded));
    }
    if tokens != 0 {
        fields.insert("tokens".to_owned(), json!(tokens));
    }
    if round_num != 0 {
        fields.insert("roundNum".to_owned(), json!(round_num));
    }
    if let Some(meta) = event.get("metadata").and_then(Value::as_object) {
        for (k, v) in meta {
            fields.insert(k.clone(), v.clone());
        }
    }

    json!({
        "mapped_type": mapped_type,
        "fields": fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compresses_code_blocks_and_head_tail() {
        assert_eq!(compress_result(None, 100, ""), "(no result)");
        assert_eq!(compress_result(Some("   "), 100, ""), "(no output)");
        let long = "a".repeat(500);
        let compressed = compress_result(Some(&long), 100, "");
        assert!(compressed.contains(" … "));
        assert_eq!(compressed.chars().count(), 100);
    }

    #[test]
    fn formats_sub_results_with_commas() {
        let formatted = format_sub_results_for_master(
            &[MasterFormatItem {
                role: "coder".into(),
                objective: "fix bug".into(),
                status: "completed".into(),
                retry_count: 1,
                final_answer: "done".into(),
                error_message: String::new(),
                rounds_used: 3,
                total_tokens: 12345,
            }],
            4000,
        );
        assert!(formatted.contains("Tokens: 12,345"));
        assert!(formatted.contains("(retried 1x)"));
        assert!(formatted.contains("[OK] completed"));
    }
}
