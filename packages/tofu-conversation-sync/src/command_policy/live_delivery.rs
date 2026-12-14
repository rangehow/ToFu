use serde_json::{json, Map, Value};

use super::*;

pub fn steer_text_with_reply_quotes(text: &str, quotes: Option<&Value>) -> String {
    let Some(arr) = quotes.and_then(Value::as_array) else {
        return text.to_owned();
    };
    let blocks: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|q| !q.trim().is_empty())
        .map(|q| {
            // Match Python str.splitlines() over standard line breaks.
            let lines: Vec<String> = split_python_lines(q)
                .into_iter()
                .map(|line| format!("> {line}"))
                .collect();
            lines.join("\n")
        })
        .collect();
    if blocks.is_empty() {
        return text.to_owned();
    }
    format!("{}\n\n{text}", blocks.join("\n\n"))
}

fn split_python_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push(&s[start..i]);
            i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                2
            } else {
                1
            };
            start = i;
        } else if bytes[i] == b'\n' {
            out.push(&s[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

pub fn turn_holds_steer(turn: Option<&Value>, block_id: &str) -> bool {
    turn.and_then(Value::as_object)
        .and_then(|t| t.get("projection"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("_userSteerInjects"))
        .and_then(Value::as_array)
        .is_some_and(|records| {
            records.iter().any(|r| {
                r.as_object()
                    .and_then(|o| o.get("blockId"))
                    .and_then(Value::as_str)
                    == Some(block_id)
            })
        })
}

/// Prepare steer/queue delivery metadata for `_deliver_while_running`.
pub fn prepare_deliver_while_running(
    data: &Map<String, Value>,
    input_projection: &Value,
    raw_message: &Value,
    conflict_turn: Option<&Value>,
    steer_block_prefix: &str,
) -> Value {
    let inject_mode = data
        .get("injectMode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if inject_mode != "steer" && inject_mode != "queue" {
        return json!({"active": false});
    }
    let user_message = input_projection.as_object();
    let command_id = data.get("commandId").and_then(Value::as_str).unwrap_or("");
    let block_id = format!("{steer_block_prefix}{command_id}");
    let attempt_id = conflict_turn
        .and_then(Value::as_object)
        .and_then(|t| t.get("currentAttemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_text = user_message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| input_projection.as_str().filter(|s| !s.is_empty()))
        .or_else(|| {
            raw_message
                .as_object()
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let steer_text =
        steer_text_with_reply_quotes(base_text, user_message.and_then(|m| m.get("replyQuotes")));
    let already_committed = turn_holds_steer(conflict_turn, &block_id);
    let pre_fallback = if inject_mode != "steer" {
        ""
    } else if steer_text.trim().is_empty() {
        "no_steer_text"
    } else if attempt_id.is_empty() {
        "no_live_attempt"
    } else {
        ""
    };
    json!({
        "active": true,
        "injectMode": inject_mode,
        "commandId": command_id,
        "blockId": block_id,
        "attemptId": attempt_id,
        "steerText": steer_text,
        "alreadyCommitted": already_committed,
        "preFallbackReason": pre_fallback,
    })
}

/// Build the `queue_binding` payload for `_deliver_while_running`.
pub fn build_queue_binding_payload(
    raw_message: &Value,
    input_projection: &Value,
    steer_fallback_reason: &str,
    trusted_goal_objective: bool,
    kind_goal: &str,
    kind_real: &str,
    queue_id: &str,
    now_ms: i64,
) -> Value {
    let user_msg = input_projection.as_object();
    let mut queue_payload = if let Some(rm) = raw_message.as_object() {
        rm.clone()
    } else {
        let mut m = Map::new();
        let txt = user_msg
            .and_then(|u| u.get("content"))
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| {
                if input_projection.is_string() {
                    input_projection.clone()
                } else {
                    Value::String(String::new())
                }
            });
        m.insert("text".to_owned(), txt);
        m
    };
    if let Some(um) = user_msg {
        queue_payload.insert("_user_msg".to_owned(), Value::Object(um.clone()));
    }
    if !steer_fallback_reason.is_empty() {
        queue_payload.insert("_steerFallback".to_owned(), Value::Bool(true));
    }
    let goal_cont =
        trusted_goal_objective && is_truthy(user_msg.and_then(|u| u.get("_goalContinuation")));
    json!({
        "queueId": queue_id,
        "kind": if goal_cont { kind_goal } else { kind_real },
        "priority": 100,
        "createdAt": now_ms,
        "message": Value::Object(queue_payload),
    })
}

/// Shape committed or idempotent-replay steer response payload.
pub fn build_steer_response(
    committed: Option<&Map<String, Value>>,
    command_id: &str,
    block_id: &str,
    conversation_id: &str,
    already_committed: bool,
    fallback_revision: Option<i64>,
) -> Value {
    let mut out = Map::new();
    out.insert("steered".to_owned(), Value::Bool(true));
    if let Some(c) = committed {
        if already_committed {
            out.insert("idempotentReplay".to_owned(), Value::Bool(true));
        }
        let inj = c
            .get("injectionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(command_id);
        out.insert("injectionId".to_owned(), Value::String(inj.to_owned()));
        out.insert(
            "blockId".to_owned(),
            c.get("blockId").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        out.insert(
            "conversationRevision".to_owned(),
            c.get("conversationRevision")
                .cloned()
                .unwrap_or(Value::Null),
        );
        if let Some(turn) = c.get("turn").filter(|v| !v.is_null()) {
            out.insert("latestTurn".to_owned(), turn.clone());
        }
    } else {
        out.insert("idempotentReplay".to_owned(), Value::Bool(true));
        out.insert(
            "injectionId".to_owned(),
            Value::String(command_id.to_owned()),
        );
        out.insert("blockId".to_owned(), Value::String(block_id.to_owned()));
        out.insert(
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        out.insert(
            "conversationRevision".to_owned(),
            fallback_revision.map(Value::from).unwrap_or(Value::Null),
        );
    }
    Value::Object(out)
}

/// Consolidated queued-delivery planner combining `build_queue_binding_payload`
/// and `plan_create_turn_pair_args` for `_deliver_while_running`.
pub fn plan_queued_delivery(p: &Map<String, Value>) -> Result<Value, String> {
    let data = p
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing data".to_owned())?;
    let qb = build_queue_binding_payload(
        p.get("raw_message").unwrap_or(&Value::Null),
        p.get("input_projection").unwrap_or(&Value::Null),
        p.get("steer_fallback_reason")
            .and_then(Value::as_str)
            .unwrap_or(""),
        p.get("trusted_goal_objective")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        p.get("kind_goal").and_then(Value::as_str).unwrap_or(""),
        p.get("kind_real").and_then(Value::as_str).unwrap_or(""),
        p.get("queue_id").and_then(Value::as_str).unwrap_or(""),
        p.get("now_ms").and_then(Value::as_i64).unwrap_or(0),
    );
    Ok(plan_create_turn_pair_args(
        data,
        p.get("command_id").and_then(Value::as_str).unwrap_or(""),
        p.get("output_actor")
            .and_then(Value::as_str)
            .unwrap_or("assistant"),
        p.get("output_kind")
            .and_then(Value::as_str)
            .unwrap_or("reply"),
        false,
        p.get("request_started_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        None,
        None,
        p.get("conversation_defaults").filter(|v| !v.is_null()),
        Some(&qb),
    ))
}
