use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::*;

/// Extract the `answer_guidance` anchor from a turn's `settlement.resumeOptions`.
pub fn answer_guidance_anchor(turn: &Map<String, Value>) -> Option<Value> {
    let options = turn
        .get("settlement")
        .and_then(Value::as_object)?
        .get("resumeOptions")
        .and_then(Value::as_array)?;
    for option in options {
        let Some(opt) = option.as_object() else {
            continue;
        };
        if opt.get("operation").and_then(Value::as_str) != Some("answer_guidance") {
            continue;
        }
        if let Some(anchor) = opt.get("anchor").and_then(Value::as_object) {
            if is_truthy(anchor.get("guidanceId")) {
                return Some(Value::Object(anchor.clone()));
            }
        }
    }
    None
}

/// Build the completed `ask_human` round for `_answer_guidance_executor_config`.
pub fn build_answered_guidance_round(
    gap_round: &Map<String, Value>,
    guidance_id: &str,
    response: &str,
) -> Value {
    let question = gap_round
        .get("guidanceQuestion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_content = format!("Human response: {response}");
    let title: String = {
        let q: String = question.chars().take(2000).collect();
        if q.is_empty() {
            "Human Guidance".to_owned()
        } else {
            q
        }
    };
    let snippet: String = response.chars().take(2000).collect();
    let guidance_type = gap_round
        .get("guidanceType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("free_text");
    let mut completed = gap_round.clone();
    completed.insert("status".to_owned(), Value::String("done".to_owned()));
    completed.insert(
        "toolContent".to_owned(),
        Value::String(tool_content.clone()),
    );
    completed.insert(
        "results".to_owned(),
        json!([{
            "toolName": "ask_human",
            "title": title,
            "snippet": snippet,
            "source": "HumanGuidance",
            "fetched": true,
            "fetchedChars": tool_content.chars().count(),
            "badge": "answered",
            "guidanceId": guidance_id,
            "question": question,
            "responseType": guidance_type,
            "userResponse": response,
        }]),
    );
    Value::Object(completed)
}

/// Carry `modifiedFileList` / `modifiedFiles` / `modifiedFilesTruncated` into resume config.
pub fn resume_checkpoint_file_fields(projection: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(files) = projection.get("modifiedFileList").and_then(Value::as_array) else {
        return out;
    };
    if files.is_empty() {
        return out;
    }
    let carried: Vec<Value> = files
        .iter()
        .filter(|item| match item {
            Value::Object(m) => !m.is_empty(),
            Value::String(s) => !s.is_empty(),
            _ => false,
        })
        .cloned()
        .collect();
    if carried.is_empty() {
        return out;
    }
    let count = match projection.get("modifiedFiles") {
        Some(Value::Number(n)) if !n.is_f64() => n
            .as_i64()
            .filter(|&c| c >= 0)
            .unwrap_or(carried.len() as i64),
        _ => carried.len() as i64,
    };
    out.insert(
        "checkpointModifiedFileList".to_owned(),
        Value::Array(carried),
    );
    if is_truthy(projection.get("modifiedFilesTruncated")) {
        out.insert(
            "checkpointModifiedFilesTruncated".to_owned(),
            Value::Bool(true),
        );
    }
    out.insert("checkpointModifiedFiles".to_owned(), Value::from(count));
    out
}

/// Carry `todoState`, `usage`, `usageComplete`, `apiRounds` into resume config.
pub fn resume_checkpoint_progress_fields(projection: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (src, dst) in [
        ("todoState", "checkpointTodoState"),
        ("usage", "checkpointUsage"),
        ("usageComplete", "checkpointUsageComplete"),
        ("apiRounds", "checkpointApiRounds"),
    ] {
        if let Some(val) = projection.get(src).filter(|v| !v.is_null()) {
            out.insert(dst.to_owned(), val.clone());
        }
    }
    out
}

/// Carry earlier attempts' display notes whose `attemptId` remains in `rounds`.
pub fn resume_checkpoint_note_fields(
    projection: &Map<String, Value>,
    rounds: &[Value],
) -> Map<String, Value> {
    let attempts: HashSet<&str> = rounds
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|r| r.get("attemptId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    let mut notes = Vec::new();
    if let Some(segments) = projection.get("segments").and_then(Value::as_array) {
        for seg in segments {
            let Some(so) = seg.as_object() else {
                continue;
            };
            if so.get("type").and_then(Value::as_str) != Some("system_note") {
                continue;
            }
            let Some(text) = so.get("text").and_then(Value::as_str) else {
                continue;
            };
            if let Some(aid) = so
                .get("attemptId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !attempts.contains(aid) {
                    continue;
                }
            }
            let mut note = Map::new();
            note.insert(
                "kind".to_owned(),
                so.get("noteKind")
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::String("system-intervention".to_owned())),
            );
            note.insert("text".to_owned(), Value::String(text.to_owned()));
            note.insert(
                "llmRound".to_owned(),
                so.get("llmRound").cloned().unwrap_or(Value::Null),
            );
            note.insert(
                "action".to_owned(),
                so.get("action")
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::String("prompt".to_owned())),
            );
            for key in ["reason", "attemptId", "taskId", "blockId"] {
                if let Some(s) = so
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    note.insert(key.to_owned(), Value::String(s.to_owned()));
                }
            }
            notes.push(Value::Object(note));
        }
    }
    let mut out = Map::new();
    if !notes.is_empty() {
        out.insert("checkpointInjectedNotes".to_owned(), Value::Array(notes));
    }
    out
}

/// Merge resume checkpoint file, progress, and note fields together.
pub fn resume_checkpoint_carry_fields(
    projection: &Map<String, Value>,
    rounds: &[Value],
) -> Map<String, Value> {
    let mut out = resume_checkpoint_file_fields(projection);
    out.extend(resume_checkpoint_progress_fields(projection));
    out.extend(resume_checkpoint_note_fields(projection, rounds));
    out
}

/// Extract model switch source from parent turn's `contextSnapshot.snapshot.model`.
pub fn extract_resume_model_switch_from(parent_turn: Option<&Value>, new_model: &str) -> String {
    if new_model.is_empty() {
        return String::new();
    }
    let previous = parent_turn
        .and_then(Value::as_object)
        .and_then(|t| t.get("projection"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("contextSnapshot"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("snapshot"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !previous.is_empty() && previous != new_model {
        previous.to_owned()
    } else {
        String::new()
    }
}

/// Validate `answer_guidance` anchor / accepted replay response.
pub fn validate_answer_guidance_turn(
    answer_turn: &Map<String, Value>,
    accepted_answer: Option<&Value>,
    human_response: &str,
) -> Result<Value, (String, String)> {
    let anchor = answer_guidance_anchor(answer_turn);
    if let Some(acc) = accepted_answer.and_then(Value::as_object) {
        if acc.get("response").and_then(Value::as_str) != Some(human_response) {
            return Err((
                "humanResponse".to_owned(),
                "answer_guidance command already accepted a different response".to_owned(),
            ));
        }
        return Ok(json!({
            "answer": {
                "guidanceId": acc.get("guidanceId").and_then(Value::as_str).unwrap_or(""),
                "toolCallId": acc.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
                "response": human_response,
            },
            "needsChoiceCheck": false,
        }));
    }
    let Some(anc) = anchor.and_then(|v| v.as_object().cloned()) else {
        return Err((
            "operation".to_owned(),
            "answer_guidance is not available for the current settlement".to_owned(),
        ));
    };
    Ok(json!({
        "answer": {
            "guidanceId": anc.get("guidanceId").and_then(Value::as_str).unwrap_or(""),
            "toolCallId": anc.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
            "response": human_response,
        },
        "needsChoiceCheck": true,
    }))
}

/// Validate `answer_guidance` gap round and parse journal resume timestamp floor.
pub fn validate_answer_guidance_gap_round(
    human_answer: &Value,
    gap_round: Option<&Value>,
    blocked_position: Option<usize>,
    blocked_reason: Option<&str>,
) -> Result<Value, String> {
    let Some(ans) = human_answer.as_object() else {
        return Err("answer_guidance requires a human answer".to_owned());
    };
    let response = ans.get("response").and_then(Value::as_str).unwrap_or("");
    let guidance_id = ans.get("guidanceId").and_then(Value::as_str).unwrap_or("");
    if response.is_empty() || guidance_id.is_empty() {
        return Err("answer_guidance requires a human answer".to_owned());
    }
    let Some(gap) = gap_round.and_then(Value::as_object) else {
        return Err("the interrupted question no longer matches this answer".to_owned());
    };
    if blocked_position.is_none()
        || blocked_reason != Some("missing_tool_result")
        || gap.get("toolName").and_then(Value::as_str) != Some("ask_human")
        || gap.get("status").and_then(Value::as_str) != Some("awaiting_human")
        || gap.get("guidanceId").and_then(Value::as_str) != Some(guidance_id)
    {
        return Err("the interrupted question no longer matches this answer".to_owned());
    }
    Ok(json!({"guidanceId": guidance_id, "response": response}))
}

/// Normalize `turn.createdAt` and `config.projectPath(s)` for journal resume file recovery.
pub fn normalize_journal_resume_floor(
    turn: &Map<String, Value>,
    config: &Map<String, Value>,
) -> Value {
    let raw_floor = match turn.get("createdAt") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let floor = if raw_floor > 1e12 {
        raw_floor / 1000.0
    } else {
        raw_floor
    };
    let project_path = config
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !floor.is_finite() || floor <= 0.0 || project_path.is_empty() {
        return json!({"active": false});
    }
    let project_paths = config
        .get("projectPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|v| is_truthy(Some(v)))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
        });
    json!({
        "active": true,
        "floor": floor,
        "conversationId": turn.get("conversationId").and_then(Value::as_str).unwrap_or(""),
        "projectPath": project_path,
        "projectPaths": project_paths,
    })
}
