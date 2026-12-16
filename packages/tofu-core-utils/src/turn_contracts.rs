//! Pure-Rust ports of Cluster A turn-contract modules:
//! - `packages/tofu-turn-lifecycle/src`
//! - `packages/tofu-core-rs/src/engine/tools/command_background_wake.rs`
//! - `packages/tofu-front-rs/host/src/routes/conversations_ext`
//! - `packages/tofu-core-utils/src`
//! - `packages/tofu-core-utils/src`

#![forbid(unsafe_code)]

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, CoreResult};
use crate::pycompat::{
    chars_prefix, py_json_dumps, py_repr, py_str, py_strip, py_truthy, strict_int,
};

// ============================================================================
// 1. plan_contract
// ============================================================================

pub const MAX_PROPOSED_PLAN_CHARS: usize = 64_000;
pub const MAX_PROPOSED_PLAN_UTF8_BYTES: usize = 4 * MAX_PROPOSED_PLAN_CHARS;

fn proposed_plan_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<proposed_plan>\s*\n?(.*?)\n?\s*</proposed_plan>")
            .expect("valid static regex: proposed_plan_re")
    })
}

fn normalized_plan_text(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let text = py_strip(s);
    if text.is_empty()
        || text.chars().count() > MAX_PROPOSED_PLAN_CHARS
        || text.len() > MAX_PROPOSED_PLAN_UTF8_BYTES
    {
        return None;
    }
    Some(text.to_owned())
}

pub fn extract_proposed_plan(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if !text.to_lowercase().contains("<proposed_plan>") {
        return None;
    }
    let last = proposed_plan_re().captures_iter(text).last()?;
    let inner = last.get(1)?.as_str();
    normalized_plan_text(Some(&Value::String(inner.to_owned())))
}

pub fn proposed_plan_id(text: &str) -> String {
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    format!("plan_{}", &digest[..24])
}

pub fn proposed_plan_document(
    value: Option<&Value>,
    content_supplied: bool,
    content: Option<&Value>,
) -> Option<Value> {
    let text = if content_supplied {
        let extracted = extract_proposed_plan(content.unwrap_or(&Value::Null))?;
        if let Some(Value::Object(map)) = value {
            let explicit_text = normalized_plan_text(map.get("text"));
            if explicit_text.as_deref() != Some(extracted.as_str()) {
                return None;
            }
            if let Some(explicit_id) = map.get("planId") {
                if !explicit_id.is_null()
                    && explicit_id.as_str() != Some(proposed_plan_id(&extracted).as_str())
                {
                    return None;
                }
            }
            if let Some(bid) = map.get("blockId") {
                if !bid.is_null() && bid.as_str() != Some("proposed-plan") {
                    return None;
                }
            }
            if let Some(rev) = map.get("revision") {
                if !rev.is_null() && rev != &json!(1) {
                    return None;
                }
            }
            if let Some(fmt) = map.get("format") {
                if !fmt.is_null() && fmt.as_str() != Some("markdown") {
                    return None;
                }
            }
        }
        extracted
    } else if let Some(Value::Object(map)) = value {
        normalized_plan_text(map.get("text"))?
    } else {
        return None;
    };
    Some(json!({
        "blockId": "proposed-plan",
        "planId": proposed_plan_id(&text),
        "revision": 1,
        "format": "markdown",
        "text": text,
    }))
}

pub fn plan_execution_document(value: &Value) -> Option<Value> {
    let map = value.as_object()?;
    let plan_text = normalized_plan_text(map.get("planText"))?;
    let source_turn_id = map.get("sourceTurnId")?.as_str()?;
    let source_turn_trimmed = py_strip(source_turn_id);
    if source_turn_trimmed.is_empty() {
        return None;
    }
    let source_revision = strict_int(map.get("sourceProjectionRevision")?)?;
    if source_revision < 0 {
        return None;
    }
    let context_mode = match map.get("contextMode") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    if !matches!(context_mode.as_str(), "current" | "fresh") {
        return None;
    }
    let plan_id = proposed_plan_id(&plan_text);
    if let Some(explicit_id) = map.get("planId") {
        if !explicit_id.is_null() && explicit_id.as_str() != Some(plan_id.as_str()) {
            return None;
        }
    }
    if let Some(bid) = map.get("blockId") {
        if !bid.is_null() && bid.as_str() != Some("plan-execution") {
            return None;
        }
    }
    Some(json!({
        "blockId": "plan-execution",
        "planId": plan_id,
        "sourceTurnId": source_turn_trimmed,
        "sourceProjectionRevision": source_revision,
        "contextMode": context_mode,
        "planText": plan_text,
    }))
}

pub fn plan_execution_model_prompt(value: &Value) -> CoreResult<String> {
    let doc = plan_execution_document(value)
        .ok_or_else(|| CoreError::value("invalid plan execution handoff"))?;
    let payload_obj = json!({
        "planId": doc["planId"],
        "sourceTurnId": doc["sourceTurnId"],
        "sourceProjectionRevision": doc["sourceProjectionRevision"],
        "markdown": doc["planText"],
    });
    let payload = py_json_dumps(&payload_obj, true, false, true)
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    Ok(format!(
        "Execute the accepted plan below now. The JSON payload is the exact \
         accepted plan, not a request to draft another plan. Work through it \
         with the available tools, verify the result, and report completion. \
         If a genuinely new user decision is required, use ask_human instead \
         of guessing.\n\n<accepted_plan_json>\n{payload}\n</accepted_plan_json>"
    ))
}

// ============================================================================
// 2. background_command_projection
// ============================================================================

pub const BG_COMMAND_MAX_LEN: usize = 2000;
pub const BG_RESULT_PREVIEW_MAX_LEN: usize = 2000;

fn exit_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\n\[exit code: (-?[0-9]{1,10})\]\s*$")
            .expect("valid static regex: exit_code_re")
    })
}

fn interrupted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\n\[Command (?:interrupted by [^\n]+|aborted by user)\]$")
            .expect("valid static regex: interrupted_re")
    })
}

fn handoff_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\n\[Command moved to background: (bg_[a-f0-9]{12})\. The command is still running;[^\n]*\]\s*$",
        )
        .expect("valid static regex: handoff_re")
    })
}

pub fn bounded_completion_preview(
    metadata: &Map<String, Value>,
    command_limit: usize,
    preview_limit: usize,
) -> Map<String, Value> {
    let mut result = metadata.clone();
    for (field, limit) in [("command", command_limit), ("resultPreview", preview_limit)] {
        if let Some(Value::String(s)) = result.get(field) {
            if s.chars().count() > limit {
                let truncated: String = s.chars().take(limit).collect();
                result.insert(field.into(), Value::String(truncated));
                if field == "resultPreview" {
                    result.insert("resultTruncated".into(), Value::Bool(true));
                }
            }
        }
    }
    result
}

pub fn bound_projection_completion_previews(
    projection: &mut Map<String, Value>,
    command_limit: usize,
    preview_limit: usize,
) {
    if let Some(Value::Object(completion)) = projection.get("backgroundCommand").cloned() {
        projection.insert(
            "backgroundCommand".into(),
            Value::Object(bounded_completion_preview(
                &completion,
                command_limit,
                preview_limit,
            )),
        );
    }
    if let Some(Value::Array(injections)) = projection.get("_bgCommandInjects").cloned() {
        let mut normalized = Vec::with_capacity(injections.len());
        for injection in injections {
            let Some(inj_map) = injection.as_object() else {
                normalized.push(injection);
                continue;
            };
            let Some(Value::Array(previews)) = inj_map.get("previews") else {
                normalized.push(injection);
                continue;
            };
            let mut norm_previews = Vec::with_capacity(previews.len());
            for preview in previews {
                if let Some(p_map) = preview.as_object() {
                    if let Some(Value::Object(bg)) = p_map.get("backgroundCommand") {
                        let mut p_copy = p_map.clone();
                        p_copy.insert(
                            "backgroundCommand".into(),
                            Value::Object(bounded_completion_preview(
                                bg,
                                command_limit,
                                preview_limit,
                            )),
                        );
                        norm_previews.push(Value::Object(p_copy));
                        continue;
                    }
                }
                norm_previews.push(preview.clone());
            }
            let mut inj_copy = inj_map.clone();
            inj_copy.insert("previews".into(), Value::Array(norm_previews));
            normalized.push(Value::Object(inj_copy));
        }
        projection.insert("_bgCommandInjects".into(), Value::Array(normalized));
    }
}

pub fn background_command_injection_record(
    event: &Map<String, Value>,
    attempt_id: &str,
) -> CoreResult<Value> {
    let Some(Value::Array(previews)) = event.get("previews") else {
        return Err(CoreError::value("Invalid background-command receipt batch"));
    };
    if previews.is_empty() {
        return Err(CoreError::value("Invalid background-command receipt batch"));
    }
    if previews.iter().any(|p| !p.is_object()) {
        return Err(CoreError::value(
            "Invalid background-command receipt preview",
        ));
    }
    let round_num = event.get("roundNum").cloned().unwrap_or(Value::Null);
    let identity_val = Value::Array(vec![
        Value::String(attempt_id.to_owned()),
        round_num.clone(),
        Value::Array(previews.clone()),
    ]);
    let identity = py_json_dumps(&identity_val, true, true, false);
    let digest = hex::encode(Sha256::digest(identity.as_bytes()));
    let mut out = Map::new();
    out.insert(
        "blockId".into(),
        Value::String(format!("injection:background-command:{}", &digest[..24])),
    );
    out.insert("round".into(), round_num);
    out.insert("count".into(), Value::from(previews.len()));
    out.insert("previews".into(), Value::Array(previews.clone()));
    Ok(Value::Object(out))
}

pub fn command_result_status(result: &str) -> Map<String, Value> {
    let Some(caps) = exit_code_re().captures(result) else {
        return Map::new();
    };
    let Some(full) = caps.get(0) else {
        return Map::new();
    };
    let trailer = &result[..full.start()];
    let exit_code: i64 = caps
        .get(1)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    let mut out = Map::new();
    out.insert("exitCode".into(), Value::from(exit_code));
    out.insert(
        "timedOut".into(),
        Value::Bool(trailer.ends_with("\n[Command timed out]")),
    );
    out.insert(
        "interrupted".into(),
        Value::Bool(interrupted_re().is_match(trailer)),
    );
    out
}

pub fn completion_outcome(metadata: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(code) = metadata.get("exitCode").and_then(strict_int) {
        out.insert("exitCode".into(), Value::from(code));
    }
    for key in ["timedOut", "interrupted"] {
        if let Some(Value::Bool(b)) = metadata.get(key) {
            out.insert(key.into(), Value::Bool(*b));
        }
    }
    out
}

pub fn background_command_completion(
    payload: &Map<String, Value>,
    command_limit: usize,
    preview_limit: usize,
) -> Option<Value> {
    let command_id = payload.get("_backgroundCommand")?.as_str()?;
    if command_id.is_empty() {
        return None;
    }
    let empty = Map::new();
    let metadata = payload
        .get("_backgroundCommandCompletion")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cmd_str = metadata
        .get("command")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let preview_str = metadata
        .get("resultPreview")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let truncated = metadata.get("resultTruncated").is_some_and(py_truthy);
    let mut rec = Map::new();
    rec.insert(
        "commandId".into(),
        Value::String(chars_prefix(command_id, 128)),
    );
    rec.insert("status".into(), Value::String("completed".into()));
    rec.insert("command".into(), Value::String(cmd_str));
    rec.insert("resultPreview".into(), Value::String(preview_str));
    rec.insert("resultTruncated".into(), Value::Bool(truncated));
    for (k, v) in completion_outcome(metadata) {
        rec.insert(k, v);
    }
    Some(Value::Object(bounded_completion_preview(
        &rec,
        command_limit,
        preview_limit,
    )))
}

pub fn normalize_handoff_round(round_record: &Map<String, Value>) -> Map<String, Value> {
    let tool_name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(tool_name, "run_command" | "code_exec") {
        return round_record.clone();
    }
    let Some(Value::Array(results)) = round_record.get("results") else {
        return round_record.clone();
    };
    let mut normalized = Vec::with_capacity(results.len());
    for meta in results {
        let Some(meta_map) = meta.as_object() else {
            normalized.push(meta.clone());
            continue;
        };
        let has_id = meta_map.get("backgroundCommandId").is_some_and(py_truthy);
        let is_bg = meta_map.get("backgrounded").is_some_and(py_truthy)
            || meta_map.get("exitCode").and_then(Value::as_str) == Some("background");
        if has_id || !is_bg {
            normalized.push(meta.clone());
            continue;
        }
        let text = round_record
            .get("content")
            .filter(|v| py_truthy(v))
            .or_else(|| meta_map.get("output").filter(|v| py_truthy(v)))
            .map(py_str)
            .unwrap_or_default();
        let command_id = round_record
            .get("backgroundCommandId")
            .filter(|v| py_truthy(v))
            .cloned()
            .or_else(|| {
                handoff_re()
                    .captures(&text)
                    .and_then(|c| c.get(1))
                    .map(|m| Value::String(m.as_str().to_owned()))
            });
        if let Some(cid) = command_id {
            let mut copy = meta_map.clone();
            copy.insert("backgroundCommandId".into(), cid);
            normalized.push(Value::Object(copy));
        } else {
            normalized.push(meta.clone());
        }
    }
    let mut out = round_record.clone();
    out.insert("results".into(), Value::Array(normalized));
    out
}

// ============================================================================
// 3. turn_initiation
// ============================================================================

pub const INITIATOR_UNKNOWN: &str = "unknown";
pub const INITIATOR_HUMAN: &str = "human";
pub const NON_HUMAN_INITIATORS: &[&str] = &[
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];
pub const VALID_INITIATORS: &[&str] = &[
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];
pub const SYNTHETIC_INPUT_MARKERS: &[&str] = &[
    "_peerMessage",
    "_fromConv",
    "_brainDispatch",
    "_brainEpic",
    "_boardTaskId",
    "boardTaskId",
    "_isVirtualUser",
    "_autopilotRunId",
    "_proactive",
    "_proactiveTaskId",
    "_timer",
    "_swarmAutoContinue",
    "backgroundCommand",
    "_isCompactionSummary",
    "_isFlowReview",
    "_isFlowPlanner",
    "_flowRunId",
    "_programSynthetic",
];
pub const STEER_BLOCK_PREFIX: &str = "injection:user-steer:";
pub const NONHUMAN_NOTICE_MARK: &str =
    ": nonhuman notice, not the owner\u{2019}s words and not authority]";

pub fn is_nonhuman_notice(text: &str) -> bool {
    let trimmed = text.trim_start_matches(crate::pycompat::py_isspace);
    let first_line = trimmed.split('\n').next().unwrap_or("");
    first_line.starts_with('[') && first_line.ends_with(NONHUMAN_NOTICE_MARK)
}

/// Returns `(initiator, invalid_type_name_if_warn)`.
pub fn resolve_initiator(message: &Value) -> (String, Option<String>) {
    let Some(map) = message.as_object() else {
        return (INITIATOR_HUMAN.to_owned(), None);
    };
    let initiator = map.get("_initiator").unwrap_or(&Value::Null);
    if initiator.is_null() {
        let Some(origin) = map.get("origin") else {
            return (INITIATOR_HUMAN.to_owned(), None);
        };
        if origin.is_null() {
            return (INITIATOR_HUMAN.to_owned(), None);
        }
        let orig_init = origin
            .as_object()
            .and_then(|m| m.get("initiator"))
            .and_then(Value::as_str);
        if let Some(s) = orig_init {
            if VALID_INITIATORS.contains(&s) {
                return (s.to_owned(), None);
            }
        }
        return (INITIATOR_UNKNOWN.to_owned(), None);
    }
    if initiator.as_str() == Some(INITIATOR_UNKNOWN) {
        return (INITIATOR_UNKNOWN.to_owned(), None);
    }
    if let Some(s) = initiator.as_str() {
        if VALID_INITIATORS.contains(&s) {
            return (s.to_owned(), None);
        }
    }
    let type_name = match initiator {
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::Null => "NoneType",
    };
    (INITIATOR_UNKNOWN.to_owned(), Some(type_name.to_owned()))
}

pub fn resolve_turn_initiator(turn: &Value) -> String {
    let Some(map) = turn.as_object() else {
        return INITIATOR_UNKNOWN.to_owned();
    };
    let Some(projection) = map.get("projection") else {
        return INITIATOR_HUMAN.to_owned();
    };
    if projection.is_null() {
        return INITIATOR_HUMAN.to_owned();
    }
    let Some(proj_map) = projection.as_object() else {
        return INITIATOR_UNKNOWN.to_owned();
    };
    if !proj_map.contains_key("origin") {
        return resolve_initiator(projection).0;
    }
    let orig_init = proj_map
        .get("origin")
        .and_then(Value::as_object)
        .and_then(|o| o.get("initiator"))
        .and_then(Value::as_str);
    match orig_init {
        Some(s) if VALID_INITIATORS.contains(&s) => s.to_owned(),
        _ => INITIATOR_UNKNOWN.to_owned(),
    }
}

pub fn steer_author_turn(author: &Map<String, Value>) -> Value {
    let mut projection = Map::new();
    projection.insert("role".into(), Value::String("user".into()));
    projection.insert(
        "content".into(),
        author.get("text").cloned().unwrap_or(Value::Null),
    );
    if let Some(origin) = author.get("origin") {
        projection.insert("origin".into(), origin.clone());
    }
    let mut out = Map::new();
    out.insert(
        "actor".into(),
        author.get("actor").cloned().unwrap_or(Value::Null),
    );
    out.insert("projection".into(), Value::Object(projection));
    Value::Object(out)
}

pub fn steered_input_turn(turn: &Value, steer_id: &str) -> CoreResult<Value> {
    let turn_id = turn
        .as_object()
        .and_then(|m| m.get("turnId"))
        .cloned()
        .unwrap_or(Value::Null);
    let turn_id_str = py_str(&turn_id);
    let Some(turn_map) = turn.as_object() else {
        return Err(CoreError::value(format!(
            "Turn {turn_id_str} is not a reply that can carry steered messages"
        )));
    };
    let actor = turn_map.get("actor").and_then(Value::as_str).unwrap_or("");
    if !matches!(actor, "assistant" | "planner" | "critic") {
        return Err(CoreError::value(format!(
            "Turn {turn_id_str} is not a reply that can carry steered messages"
        )));
    }
    let expected_block_id = format!("{STEER_BLOCK_PREFIX}{steer_id}");
    let records = turn_map
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("_userSteerInjects"))
        .and_then(Value::as_array);
    let matches: Vec<&Map<String, Value>> = match records {
        Some(list) => list
            .iter()
            .filter_map(Value::as_object)
            .filter(|rec| {
                rec.get("blockId").and_then(Value::as_str) == Some(expected_block_id.as_str())
                    && rec.get("commandId").and_then(Value::as_str) == Some(steer_id)
            })
            .collect(),
        None => Vec::new(),
    };
    if matches.len() != 1 {
        return Err(CoreError::value(format!(
            "Turn {turn_id_str} has no steered message {steer_id}"
        )));
    }
    let record = matches[0];
    if record.get("deliveryState").and_then(Value::as_str) == Some("queued") {
        return Err(CoreError::value(format!(
            "Steered message {steer_id} missed Turn {turn_id_str} and was queued as the \
             next request; forward that Turn instead"
        )));
    }
    let Some(Value::Object(author)) = record.get("author") else {
        return Err(CoreError::value(format!(
            "Steered message {steer_id} has no recorded human author"
        )));
    };
    if !author.get("actor").is_some_and(Value::is_string)
        || !author.get("text").is_some_and(Value::is_string)
    {
        return Err(CoreError::value(format!(
            "Steered message {steer_id} has no recorded human author"
        )));
    }
    let mut out = Map::new();
    out.insert(
        "conversationId".into(),
        turn_map
            .get("conversationId")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("turnId".into(), turn_id);
    out.insert("steerId".into(), Value::String(steer_id.to_owned()));
    if let Value::Object(author_turn) = steer_author_turn(author) {
        for (k, v) in author_turn {
            out.insert(k, v);
        }
    }
    Ok(Value::Object(out))
}

/// Validates `require_human_turn` preconditions. Returns `Ok(needs_forwarded_verify)`.
pub fn check_require_human_turn(turn: &Value, has_user_id: bool) -> CoreResult<bool> {
    let Some(turn_map) = turn.as_object() else {
        return Err(CoreError::value("Authorization source is not a human Turn"));
    };
    if turn_map.get("actor").and_then(Value::as_str) != Some("human") {
        return Err(CoreError::value("Authorization source is not a human Turn"));
    }
    let Some(projection) = turn_map.get("projection") else {
        return Err(CoreError::value(
            "Authorization projection is not genuine human input",
        ));
    };
    let Some(proj_map) = projection.as_object() else {
        return Err(CoreError::value(
            "Authorization projection is not genuine human input",
        ));
    };
    let origin = proj_map.get("origin");
    if let Some(orig_val) = origin {
        if !orig_val.is_null() {
            let Some(orig_map) = orig_val.as_object() else {
                return Err(CoreError::value("Synthetic authorization origin denied"));
            };
            if orig_map.get("initiator").and_then(Value::as_str) != Some("human")
                || [
                    "sourceConversationId",
                    "brain",
                    "autopilotRunId",
                    "boardTaskId",
                    "scheduledTaskId",
                ]
                .iter()
                .any(|k| orig_map.get(*k).is_some_and(py_truthy))
            {
                return Err(CoreError::value("Synthetic authorization origin denied"));
            }
        }
    }
    if resolve_initiator(projection).0 != INITIATOR_HUMAN {
        return Err(CoreError::value(
            "Authorization projection is not genuine human input",
        ));
    }
    let has_synthetic_marker = SYNTHETIC_INPUT_MARKERS.iter().any(|k| {
        proj_map.get(*k).is_some_and(py_truthy) || turn_map.get(*k).is_some_and(py_truthy)
    });
    let proj_role_ok = proj_map
        .get("role")
        .map(|v| v.as_str() == Some("user"))
        .unwrap_or(true);
    let proj_actor_ok = proj_map
        .get("actor")
        .map(|v| v.as_str() == Some("human"))
        .unwrap_or(true);
    if resolve_initiator(turn).0 != INITIATOR_HUMAN
        || has_synthetic_marker
        || !proj_role_ok
        || !proj_actor_ok
    {
        return Err(CoreError::value(
            "Synthetic source cannot grant dispatch authority",
        ));
    }
    if let Some(Value::Object(orig_map)) = origin {
        if orig_map.contains_key("forwardedFrom") {
            if !has_user_id {
                return Err(CoreError::value(
                    "Forwarded authorization requires owner-scoped verification",
                ));
            }
            return Ok(true);
        }
    }
    Ok(false)
}

// ============================================================================
// 4. turn_image_transport
// ============================================================================

pub const MAX_TURN_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TURN_IMAGE_ENCODED_CHARS: usize = MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4;
pub const MIN_LAZY_TURN_IMAGE_ENCODED_CHARS: usize = 1024;
pub const MAX_TURN_IMAGES: usize = 20;

const ALLOWED_IMAGE_MEDIA_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
const DATA_IMAGE_PREFIX: &str = "data:";
const BASE64_MARKER: &str = ";base64,";

#[derive(Debug, Clone)]
pub struct LegacyImageDesc {
    pub source_field: &'static str, // "base64" or "preview"
    pub encoded_start: usize,
    pub encoded_length: usize,
    pub media_type: String,
}

fn data_uri_payload(value: Option<&Value>) -> Option<LegacyImageDesc> {
    let s = value?.as_str()?;
    if !s.starts_with(DATA_IMAGE_PREFIX) {
        return None;
    }
    let rest = &s[DATA_IMAGE_PREFIX.len()..];
    let rel_idx = rest.find(BASE64_MARKER)?;
    let media_type = py_strip(&rest[..rel_idx]).to_lowercase();
    if !ALLOWED_IMAGE_MEDIA_TYPES.contains(&media_type.as_str()) {
        return None;
    }
    let byte_start = DATA_IMAGE_PREFIX.len() + rel_idx + BASE64_MARKER.len();
    let char_start = s[..byte_start].chars().count();
    let total_chars = s.chars().count();
    let payload_len = total_chars - char_start;
    if payload_len == 0 || payload_len > MAX_TURN_IMAGE_ENCODED_CHARS || payload_len % 4 != 0 {
        return None;
    }
    Some(LegacyImageDesc {
        source_field: "preview",
        encoded_start: char_start,
        encoded_length: payload_len,
        media_type,
    })
}

pub fn legacy_turn_image_payload_desc(image: &Value) -> Option<LegacyImageDesc> {
    let map = image.as_object()?;
    if let Some(Value::String(encoded)) = map.get("base64") {
        if !encoded.is_empty() {
            let char_len = encoded.chars().count();
            if char_len > MAX_TURN_IMAGE_ENCODED_CHARS || char_len % 4 != 0 {
                return None;
            }
            let raw_mt = map
                .get("mediaType")
                .filter(|v| py_truthy(v))
                .or_else(|| map.get("mimeType").filter(|v| py_truthy(v)))
                .map(py_str)
                .unwrap_or_default();
            let mut media_type = py_strip(&raw_mt).to_lowercase();
            if !ALLOWED_IMAGE_MEDIA_TYPES.contains(&media_type.as_str()) {
                let preview = data_uri_payload(map.get("preview"))?;
                media_type = preview.media_type;
            }
            return Some(LegacyImageDesc {
                source_field: "base64",
                encoded_start: 0,
                encoded_length: char_len,
                media_type,
            });
        }
    }
    data_uri_payload(map.get("preview"))
}

// ============================================================================
// 5. turn_trace_contract
// ============================================================================

pub const TRACE_CONTRACT_VERSION: i64 = 1;
pub const TRACE_MAX_SPANS: usize = 256;
pub const TRACE_MAX_GAPS: usize = 128;
pub const TRACE_MAX_STATUS_ENTRIES: usize = 128;
pub const TRACE_MAX_CLIENT_OBSERVATIONS: usize = 64;
pub const TRACE_MAX_PERSISTED_BYTES: usize = 96 * 1024;
pub const TRACE_MAX_COUNTER: i64 = 2_147_483_647;

thread_local! {
    static MAX_STATUS_ENTRIES_OVERRIDE: std::cell::Cell<usize> = const { std::cell::Cell::new(TRACE_MAX_STATUS_ENTRIES) };
}

pub fn with_max_status_entries<R>(limit: Option<usize>, f: impl FnOnce() -> R) -> R {
    let Some(val) = limit else {
        return f();
    };
    struct Guard(usize);
    impl Drop for Guard {
        fn drop(&mut self) {
            MAX_STATUS_ENTRIES_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let prev = MAX_STATUS_ENTRIES_OVERRIDE.with(|c| {
        let old = c.get();
        c.set(val);
        old
    });
    let _guard = Guard(prev);
    f()
}

fn current_max_status_entries() -> usize {
    MAX_STATUS_ENTRIES_OVERRIDE.with(|c| c.get())
}

const TRACE_COMPACTION_MARKERS: &[&str] = &[
    "droppedSpans",
    "droppedGaps",
    "statusDroppedCount",
    "clientObservationDroppedCount",
    "overBudgetDroppedCount",
    "detailCompacted",
];

const CLIENT_OBSERVATION_TEXT_LIMITS: &[(&str, usize)] = &[
    ("observationId", 160),
    ("attemptId", 128),
    ("clientId", 64),
    ("phase", 80),
    ("detailKey", 160),
    ("reason", 160),
    ("healthState", 32),
    ("visibility", 16),
];

const CLIENT_OBSERVATION_NUMERIC_LIMITS: &[(&str, i64)] = &[
    ("serverEmittedAt", 9_007_199_254_740_991),
    ("receivedAt", 9_007_199_254_740_991),
    ("paintedAt", 9_007_199_254_740_991),
    ("observedAt", 9_007_199_254_740_991),
    ("durationMs", 9_007_199_254_740_991),
    ("generation", 2_147_483_647),
    ("projectionRevision", 9_007_199_254_740_991),
    ("retryCount", 2_147_483_647),
    ("clientDroppedBefore", 2_147_483_647),
];

fn bounded_trace_text(value: &Value, maximum: usize) -> String {
    if value.is_null() {
        return String::new();
    }
    chars_prefix(&py_str(value), maximum)
}

pub fn sanitize_trace_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(f64::is_finite) {
                value.clone()
            } else {
                Value::Null
            }
        }
        Value::String(s) => Value::String(chars_prefix(s, 400)),
        _ if depth >= 5 => Value::String(bounded_trace_text(value, 200)),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map.iter().take(32) {
                let name = chars_prefix(k, 100);
                if name.is_empty() || name.starts_with('_') {
                    continue;
                }
                out.insert(name, sanitize_trace_value(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(32)
                .map(|c| sanitize_trace_value(c, depth + 1))
                .collect(),
        ),
    }
}

pub fn bounded_trace_rows(
    rows: Option<&Value>,
    maximum: usize,
    keep_recent: bool,
) -> (Vec<Value>, i64) {
    let clean: Vec<Value> = match rows {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|r| r.is_object())
            .map(|r| sanitize_trace_value(r, 0))
            .collect(),
        _ => Vec::new(),
    };
    if clean.len() <= maximum {
        return (clean, 0);
    }
    let dropped = (clean.len() - maximum) as i64;
    if keep_recent {
        return (clean[clean.len() - maximum..].to_vec(), dropped);
    }
    let head = maximum / 2;
    let tail = maximum - head;
    let mut kept = clean[..head].to_vec();
    kept.extend_from_slice(&clean[clean.len() - tail..]);
    (kept, dropped)
}

fn int_or_zero(value: Option<&Value>) -> i64 {
    let Some(v) = value else {
        return 0;
    };
    if !py_truthy(v) {
        return 0;
    }
    match v {
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Value::String(s) => py_strip(s).parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn trace_encoded_size(out: &Map<String, Value>) -> usize {
    py_json_dumps(&Value::Object(out.clone()), false, false, true).len()
}

fn trace_rows_len(out: &Map<String, Value>, key: &str) -> usize {
    out.get(key).and_then(Value::as_array).map_or(0, Vec::len)
}

fn bump_trace_counter(out: &mut Map<String, Value>, key: &str, amount: i64) {
    let cur = int_or_zero(out.get(key));
    let total = cur.saturating_add(amount).min(TRACE_MAX_COUNTER);
    out.insert(key.into(), Value::from(total));
}

pub fn compact_trace_document(document: &Value, source: Option<&Value>) -> Map<String, Value> {
    compact_trace_document_with_budget(document, source, TRACE_MAX_PERSISTED_BYTES)
}

pub fn compact_trace_document_with_budget(
    document: &Value,
    source: Option<&Value>,
    max_persisted_bytes: usize,
) -> Map<String, Value> {
    let Some(doc) = document.as_object() else {
        return Map::new();
    };
    let mut out = Map::new();
    for key in [
        "version",
        "taskId",
        "eventsAvailable",
        "eventLogAvailable",
        "status",
        "running",
        "coverage",
        "coverageReason",
        "clockSource",
        "tStart",
        "tEnd",
        "totalMs",
    ] {
        if let Some(v) = doc.get(key) {
            out.insert(key.into(), sanitize_trace_value(v, 0));
        }
    }
    let effective_source = source
        .filter(|v| py_truthy(v))
        .or_else(|| doc.get("source").filter(|v| py_truthy(v)));
    if let Some(src) = effective_source {
        out.insert("source".into(), Value::String(bounded_trace_text(src, 40)));
    }
    if doc.get("detailCompacted").is_some_and(py_truthy) {
        out.insert("detailCompacted".into(), Value::Bool(true));
    }
    if doc.get("compacted").is_some_and(py_truthy) {
        out.insert("compacted".into(), Value::Bool(true));
    }

    let mut dropped_over_budget: i64 = 0;
    if let Some(summary_val @ Value::Object(raw_summary)) = doc.get("summary") {
        let mut sanitized = sanitize_trace_value(summary_val, 0);
        if let Some(over @ Value::Array(_)) = raw_summary.get("overBudget") {
            let (rows, dropped) = bounded_trace_rows(Some(over), TRACE_MAX_SPANS, false);
            dropped_over_budget = dropped;
            if let Some(s_obj) = sanitized.as_object_mut() {
                s_obj.insert("overBudget".into(), Value::Array(rows));
            }
        }
        out.insert("summary".into(), sanitized);
    }

    let (spans, dropped_spans) = bounded_trace_rows(doc.get("spans"), TRACE_MAX_SPANS, false);
    let (gaps, dropped_gaps) = bounded_trace_rows(doc.get("gaps"), TRACE_MAX_GAPS, false);
    let (statuses, dropped_statuses) =
        bounded_trace_rows(doc.get("statusHistory"), current_max_status_entries(), true);
    let (observations, dropped_observations) = bounded_trace_rows(
        doc.get("clientObservations"),
        TRACE_MAX_CLIENT_OBSERVATIONS,
        true,
    );
    for (key, rows) in [
        ("spans", spans),
        ("gaps", gaps),
        ("statusHistory", statuses),
        ("clientObservations", observations),
    ] {
        if !rows.is_empty() || doc.contains_key(key) {
            out.insert(key.into(), Value::Array(rows));
        }
    }
    for (key, newly) in [
        ("droppedSpans", dropped_spans),
        ("droppedGaps", dropped_gaps),
        ("statusDroppedCount", dropped_statuses),
        ("clientObservationDroppedCount", dropped_observations),
        ("overBudgetDroppedCount", dropped_over_budget),
    ] {
        let total = (int_or_zero(doc.get(key)).max(0) + newly).min(TRACE_MAX_COUNTER);
        if total != 0 {
            out.insert(key.into(), Value::from(total));
            out.insert("compacted".into(), Value::Bool(true));
        }
    }

    let has_marker = |m: &Map<String, Value>| {
        TRACE_COMPACTION_MARKERS
            .iter()
            .any(|k| m.get(*k).is_some_and(py_truthy))
    };

    if trace_encoded_size(&out) <= max_persisted_bytes {
        if has_marker(&out) {
            out.insert("compacted".into(), Value::Bool(true));
        }
        return out;
    }

    for (key, floor, dropped_key) in [
        ("spans", 24usize, "droppedSpans"),
        ("statusHistory", 16usize, "statusDroppedCount"),
        ("gaps", 16usize, "droppedGaps"),
        (
            "clientObservations",
            16usize,
            "clientObservationDroppedCount",
        ),
    ] {
        while trace_encoded_size(&out) > max_persisted_bytes && trace_rows_len(&out, key) > floor {
            let Some(Value::Array(rows)) = out.get_mut(key) else {
                break;
            };
            let remove = (rows.len() / 4).max(1);
            if matches!(key, "statusHistory" | "clientObservations") {
                rows.drain(..remove);
            } else {
                let middle = ((rows.len() - remove) / 2).max(1);
                let end = (middle + remove).min(rows.len());
                rows.drain(middle..end);
            }
            bump_trace_counter(&mut out, dropped_key, remove as i64);
            out.insert("compacted".into(), Value::Bool(true));
        }
    }

    if trace_encoded_size(&out) > max_persisted_bytes {
        if let Some(Value::Array(spans)) = out.get_mut("spans") {
            for span in spans.iter_mut() {
                if let Some(s_obj) = span.as_object_mut() {
                    if s_obj.get("attrs").is_some_and(py_truthy) {
                        s_obj.insert("attrs".into(), json!({}));
                    }
                }
            }
        }
        out.insert("detailCompacted".into(), Value::Bool(true));
        out.insert("compacted".into(), Value::Bool(true));
    }

    for (key, floor, dropped_key) in [
        ("gaps", 0usize, "droppedGaps"),
        ("spans", 1usize, "droppedSpans"),
        ("statusHistory", 1usize, "statusDroppedCount"),
        (
            "clientObservations",
            1usize,
            "clientObservationDroppedCount",
        ),
    ] {
        while trace_encoded_size(&out) > max_persisted_bytes && trace_rows_len(&out, key) > floor {
            let Some(Value::Array(rows)) = out.get_mut(key) else {
                break;
            };
            let remove = (rows.len() - floor).min(rows.len() / 4).max(1);
            if matches!(key, "statusHistory" | "clientObservations") {
                rows.drain(..remove);
            } else {
                let middle = (rows.len() - remove) / 2;
                let end = (middle + remove).min(rows.len());
                rows.drain(middle..end);
            }
            bump_trace_counter(&mut out, dropped_key, remove as i64);
            out.insert("detailCompacted".into(), Value::Bool(true));
            out.insert("compacted".into(), Value::Bool(true));
        }
    }

    loop {
        if trace_encoded_size(&out) <= max_persisted_bytes {
            break;
        }
        let Some(Value::Object(summary)) = out.get_mut("summary") else {
            break;
        };
        let Some(Value::Array(over)) = summary.get_mut("overBudget") else {
            break;
        };
        if over.is_empty() {
            break;
        }
        let idx = over.len() / 2;
        over.remove(idx);
        bump_trace_counter(&mut out, "overBudgetDroppedCount", 1);
        out.insert("detailCompacted".into(), Value::Bool(true));
        out.insert("compacted".into(), Value::Bool(true));
    }

    if trace_encoded_size(&out) > max_persisted_bytes {
        for (key, dropped_key) in [
            ("gaps", "droppedGaps"),
            ("spans", "droppedSpans"),
            ("statusHistory", "statusDroppedCount"),
            ("clientObservations", "clientObservationDroppedCount"),
        ] {
            let removed = trace_rows_len(&out, key);
            if removed != 0 {
                out.insert(key.into(), json!([]));
                bump_trace_counter(&mut out, dropped_key, removed as i64);
            }
        }
        if let Some(Value::Object(summary)) = out.get("summary").cloned() {
            let remaining = summary
                .get("overBudget")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if remaining != 0 {
                bump_trace_counter(&mut out, "overBudgetDroppedCount", remaining as i64);
            }
            let mut kept = Map::new();
            for key in [
                "totalMs",
                "llmMs",
                "toolMs",
                "waitMs",
                "compactionMs",
                "approvalWaitMs",
                "flowStepMs",
                "orchestrationMs",
                "unattributedMs",
                "ttftMs",
                "failedAttemptMs",
                "admissionWaitMs",
                "retryWaitMs",
                "spawnWaitMs",
                "startupMs",
                "roundPrepMs",
                "roundSettleMs",
                "finalizeMs",
            ] {
                if let Some(v) = summary.get(key) {
                    kept.insert(key.into(), v.clone());
                }
            }
            kept.insert("overBudget".into(), json!([]));
            out.insert("summary".into(), Value::Object(kept));
        }
        out.insert("detailCompacted".into(), Value::Bool(true));
        out.insert("compacted".into(), Value::Bool(true));
    }

    if has_marker(&out) {
        out.insert("compacted".into(), Value::Bool(true));
    }
    out
}

pub fn append_client_trace_observation(
    timing_trace: &Value,
    observation: &Value,
    task_id: &str,
    attempt_id: &str,
    recorded_at_ms: i64,
) -> CoreResult<(Map<String, Value>, bool)> {
    let Some(obs) = observation.as_object() else {
        return Err(CoreError::value("observation must be an object"));
    };
    let is_allowed = |k: &str| {
        k == "kind"
            || CLIENT_OBSERVATION_TEXT_LIMITS.iter().any(|(n, _)| *n == k)
            || CLIENT_OBSERVATION_NUMERIC_LIMITS
                .iter()
                .any(|(n, _)| *n == k)
    };
    let mut unknown: Vec<Value> = obs
        .keys()
        .filter(|k| !is_allowed(k))
        .map(|k| Value::String(k.clone()))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        return Err(CoreError::value(format!(
            "unsupported perception fields: {}",
            py_repr(&Value::Array(unknown))
        )));
    }
    for (field, maximum) in CLIENT_OBSERVATION_TEXT_LIMITS {
        let value = obs.get(*field).unwrap_or(&Value::Null);
        if matches!(*field, "observationId" | "attemptId" | "clientId") && !py_truthy(value) {
            return Err(CoreError::value(format!("{field} is required")));
        }
        if !value.is_null() {
            let valid = value
                .as_str()
                .is_some_and(|s| s.chars().count() <= *maximum);
            if !valid {
                return Err(CoreError::value(format!(
                    "{field} must be a string of at most {maximum}"
                )));
            }
        }
    }
    let observation_id = obs
        .get("observationId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let id_ok = {
        let mut chars = observation_id.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && observation_id.chars().count() <= 160
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '~' | '-'))
    };
    if !id_ok {
        return Err(CoreError::value("observationId has an invalid format"));
    }
    let obs_attempt_id = obs
        .get("attemptId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if obs_attempt_id != attempt_id {
        return Err(CoreError::value(
            "attemptId does not match the authoritative attempt",
        ));
    }
    let visibility = obs.get("visibility").unwrap_or(&Value::Null);
    if !visibility.is_null() && !matches!(visibility.as_str(), Some("visible" | "hidden")) {
        return Err(CoreError::value("invalid perception visibility"));
    }
    let health = obs.get("healthState").unwrap_or(&Value::Null);
    if !health.is_null()
        && !matches!(
            health.as_str(),
            Some("idle" | "connecting" | "live" | "recovering" | "degraded" | "offline" | "closed")
        )
    {
        return Err(CoreError::value("invalid perception healthState"));
    }
    for (field, maximum) in CLIENT_OBSERVATION_NUMERIC_LIMITS {
        let value = obs.get(*field).unwrap_or(&Value::Null);
        if value.is_null() {
            continue;
        }
        let valid = match value {
            Value::Number(n) => match n.as_i64() {
                Some(i) => (0..=*maximum).contains(&i),
                None => n.as_f64().is_some_and(|f| {
                    f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f <= *maximum as f64
                }),
            },
            _ => false,
        };
        if !valid {
            return Err(CoreError::value(format!(
                "{field} must be a nonnegative safe integer"
            )));
        }
    }
    let kind = obs
        .get("kind")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if !matches!(
        kind.as_str(),
        "phase_painted" | "terminal_painted" | "transport_degraded" | "transport_recovered"
    ) {
        return Err(CoreError::value("invalid perception observation kind"));
    }

    let mut trace = timing_trace.as_object().cloned().unwrap_or_default();
    let mut observations: Vec<Value> = trace
        .get("clientObservations")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| item.is_object())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if observations.iter().any(|item| {
        item.as_object()
            .and_then(|m| m.get("observationId"))
            .and_then(Value::as_str)
            == Some(observation_id.as_str())
    }) {
        return Ok((compact_trace_document(&Value::Object(trace), None), false));
    }

    let mut row = Map::new();
    row.insert("observationId".into(), Value::String(observation_id));
    row.insert("kind".into(), Value::String(kind));
    row.insert("taskId".into(), Value::String(chars_prefix(task_id, 256)));
    row.insert(
        "attemptId".into(),
        Value::String(chars_prefix(attempt_id, 128)),
    );
    row.insert(
        "clientId".into(),
        Value::String(bounded_trace_text(
            obs.get("clientId").unwrap_or(&Value::Null),
            64,
        )),
    );
    row.insert("recordedAt".into(), Value::from(recorded_at_ms.max(0)));
    for (source, maximum) in [
        ("phase", 80usize),
        ("detailKey", 160),
        ("reason", 160),
        ("healthState", 32),
        ("visibility", 16),
    ] {
        let val = bounded_trace_text(obs.get(source).unwrap_or(&Value::Null), maximum);
        if !val.is_empty() {
            row.insert(source.into(), Value::String(val));
        }
    }
    for (field, _) in CLIENT_OBSERVATION_NUMERIC_LIMITS {
        let value = obs.get(*field).unwrap_or(&Value::Null);
        if value.is_null() {
            continue;
        }
        let int_val = value
            .as_i64()
            .or_else(|| value.as_f64().map(|f| f as i64))
            .unwrap_or(0);
        row.insert((*field).into(), Value::from(int_val));
    }
    let received_at = row.get("receivedAt").and_then(Value::as_i64);
    let painted_at = row.get("paintedAt").and_then(Value::as_i64);
    if let (Some(r), Some(p)) = (received_at, painted_at) {
        row.insert("renderMs".into(), Value::from((p - r).clamp(0, 600_000)));
    }
    let emitted_at = row.get("serverEmittedAt").and_then(Value::as_i64);
    if let (Some(e), Some(r)) = (emitted_at, received_at) {
        let transport_ms = r - e;
        if (-60_000..=24 * 60 * 60 * 1000).contains(&transport_ms) {
            row.insert("transportMs".into(), Value::from(transport_ms.max(0)));
            if transport_ms < 0 {
                row.insert("clockSkewSuspected".into(), Value::Bool(true));
            }
        } else {
            row.insert("clockSkewSuspected".into(), Value::Bool(true));
        }
    }

    observations.push(Value::Object(row));
    let overflow = observations
        .len()
        .saturating_sub(TRACE_MAX_CLIENT_OBSERVATIONS);
    if overflow > 0 {
        observations.drain(..overflow);
    }
    trace.insert("version".into(), Value::from(TRACE_CONTRACT_VERSION));
    trace.insert("taskId".into(), Value::String(chars_prefix(task_id, 256)));
    trace.insert("clientObservations".into(), Value::Array(observations));
    if overflow > 0 {
        let total = (int_or_zero(trace.get("clientObservationDroppedCount")).max(0)
            + overflow as i64)
            .min(TRACE_MAX_COUNTER);
        trace.insert("clientObservationDroppedCount".into(), Value::from(total));
    }
    let source = trace.get("source").cloned();
    Ok((
        compact_trace_document(&Value::Object(trace), source.as_ref()),
        true,
    ))
}

pub fn merge_client_trace_evidence(
    server_trace: &Value,
    receipt_trace: &Value,
    task_id: &str,
) -> Map<String, Value> {
    let mut merged = server_trace.as_object().cloned().unwrap_or_default();
    let receipts = receipt_trace.as_object().cloned().unwrap_or_default();
    let receipt_task = receipts
        .get("taskId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if !receipt_task.is_empty() && receipt_task != task_id {
        let source = merged.get("source").cloned();
        return compact_trace_document(&Value::Object(merged), source.as_ref());
    }
    if receipts.contains_key("clientObservations") {
        let obs = receipts
            .get("clientObservations")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!([]));
        merged.insert("clientObservations".into(), obs);
        if receipts
            .get("clientObservationDroppedCount")
            .is_some_and(py_truthy)
        {
            let count = int_or_zero(receipts.get("clientObservationDroppedCount")).max(0);
            merged.insert("clientObservationDroppedCount".into(), Value::from(count));
        } else {
            merged.shift_remove("clientObservationDroppedCount");
        }
    }
    if !merged.is_empty() {
        merged.insert("version".into(), Value::from(TRACE_CONTRACT_VERSION));
        merged.insert("taskId".into(), Value::String(chars_prefix(task_id, 256)));
    }
    let source = merged.get("source").cloned();
    compact_trace_document(&Value::Object(merged), source.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposed_plan_extraction_document_and_prompt_enforce_contract() {
        assert_eq!(extract_proposed_plan(&json!(123)), None);
        assert_eq!(extract_proposed_plan(&json!("no tags here")), None);
        assert_eq!(
            extract_proposed_plan(&json!("<proposed_plan>   </proposed_plan>")),
            None
        );

        let multi = "draft:\n<proposed_plan>\nFirst\n</proposed_plan>\nrevised:\n<PROPOSED_PLAN>\n  Step 1 & <check> > done  \n</PROPOSED_PLAN>";
        let extracted = extract_proposed_plan(&json!(multi)).expect("last plan extracted");
        assert_eq!(extracted, "Step 1 & <check> > done");
        let plan_id = proposed_plan_id(&extracted);
        assert!(plan_id.starts_with("plan_"));
        assert_eq!(plan_id.len(), 29);

        // Oversized plan rejected
        let huge = format!(
            "<proposed_plan>{}</proposed_plan>",
            "a".repeat(MAX_PROPOSED_PLAN_CHARS + 1)
        );
        assert_eq!(extract_proposed_plan(&json!(huge)), None);

        // Document validation with content supplied
        let doc = proposed_plan_document(
            Some(&json!({
                "text": extracted,
                "planId": plan_id,
                "blockId": "proposed-plan",
                "revision": 1,
                "format": "markdown"
            })),
            true,
            Some(&json!(multi)),
        )
        .expect("valid plan document");
        assert_eq!(doc["planId"], plan_id);
        assert_eq!(doc["revision"], 1);
        assert_eq!(doc["format"], "markdown");

        // Mismatches rejected
        assert_eq!(
            proposed_plan_document(Some(&json!({"text": "other"})), true, Some(&json!(multi))),
            None
        );
        assert_eq!(
            proposed_plan_document(
                Some(&json!({"text": extracted, "planId": "plan_wrong"})),
                true,
                Some(&json!(multi))
            ),
            None
        );
        assert_eq!(
            proposed_plan_document(
                Some(&json!({"text": extracted, "blockId": "wrong"})),
                true,
                Some(&json!(multi))
            ),
            None
        );
        assert_eq!(
            proposed_plan_document(
                Some(&json!({"text": extracted, "revision": 2})),
                true,
                Some(&json!(multi))
            ),
            None
        );
        assert_eq!(
            proposed_plan_document(
                Some(&json!({"text": extracted, "format": "html"})),
                true,
                Some(&json!(multi))
            ),
            None
        );
        // Without content supplied, falls back to value.text
        let standalone =
            proposed_plan_document(Some(&json!({"text": "  Run tests  "})), false, None)
                .expect("standalone");
        assert_eq!(standalone["text"], "Run tests");
        assert_eq!(proposed_plan_document(None, false, None), None);

        // Plan execution document + model prompt HTML escaping
        let exec = json!({
            "planText": extracted,
            "sourceTurnId": "  turn-9  ",
            "sourceProjectionRevision": 3,
            "contextMode": "fresh",
            "planId": plan_id,
            "blockId": "plan-execution"
        });
        let exec_doc = plan_execution_document(&exec).expect("exec doc");
        assert_eq!(exec_doc["sourceTurnId"], "turn-9");
        assert_eq!(exec_doc["contextMode"], "fresh");

        let prompt = plan_execution_model_prompt(&exec).expect("model prompt");
        assert!(prompt.contains("<accepted_plan_json>"));
        assert!(prompt.contains("\\u0026"));
        assert!(prompt.contains("\\u003c"));
        assert!(prompt.contains("\\u003e"));
        assert!(!prompt.contains("<check>"));

        // Invalid plan execution documents rejected
        for mut bad in [
            json!({"planText": "ok", "sourceTurnId": "  ", "sourceProjectionRevision": 0, "contextMode": "current"}),
            json!({"planText": "ok", "sourceTurnId": "t1", "sourceProjectionRevision": -1, "contextMode": "current"}),
            json!({"planText": "ok", "sourceTurnId": "t1", "sourceProjectionRevision": 0, "contextMode": "invalid"}),
            json!({"planText": "ok", "sourceTurnId": "t1", "sourceProjectionRevision": 0, "contextMode": "current", "planId": "plan_bad"}),
            json!({"planText": "ok", "sourceTurnId": "t1", "sourceProjectionRevision": 0, "contextMode": "current", "blockId": "bad"}),
        ] {
            assert_eq!(plan_execution_document(&bad), None);
            let err = plan_execution_model_prompt(&bad).unwrap_err();
            assert_eq!(err.error_type, "ValueError");
            assert_eq!(err.message, "invalid plan execution handoff");
            bad["contextMode"] = json!("current");
        }
    }

    #[test]
    fn background_command_status_completion_injection_and_handoff_normalization() {
        // Exit code, timeout, interrupt parsing
        let ok = command_result_status("hello\n[exit code: 0]\n");
        assert_eq!(ok["exitCode"], 0);
        assert_eq!(ok["timedOut"], false);
        assert_eq!(ok["interrupted"], false);

        let to = command_result_status("out\n[Command timed out]\n[exit code: 124]");
        assert_eq!(to["exitCode"], 124);
        assert_eq!(to["timedOut"], true);
        assert_eq!(to["interrupted"], false);

        let intr = command_result_status("out\n[Command interrupted by SIGTERM]\n[exit code: -15]");
        assert_eq!(intr["exitCode"], -15);
        assert_eq!(intr["interrupted"], true);

        let aborted = command_result_status("out\n[Command aborted by user]\n[exit code: 130]");
        assert_eq!(aborted["interrupted"], true);
        assert!(command_result_status("no trailer").is_empty());

        // Background command completion bounding & projection bounding
        let payload = json!({
            "_backgroundCommand": "bg_0123456789ab",
            "_backgroundCommandCompletion": {
                "command": "c".repeat(40),
                "resultPreview": "r".repeat(50),
                "exitCode": 0,
                "timedOut": false,
                "interrupted": false,
            }
        });
        let comp = background_command_completion(payload.as_object().unwrap(), 10, 12)
            .expect("completion");
        assert_eq!(comp["commandId"], "bg_0123456789ab");
        assert_eq!(comp["command"], "c".repeat(10));
        assert_eq!(comp["resultPreview"], "r".repeat(12));
        assert_eq!(comp["resultTruncated"], true);
        assert_eq!(comp["exitCode"], 0);
        assert_eq!(
            background_command_completion(
                json!({"_backgroundCommand": ""}).as_object().unwrap(),
                10,
                10
            ),
            None
        );

        let mut proj = json!({
            "backgroundCommand": {"command": "abcdef", "resultPreview": "0123456789"},
            "_bgCommandInjects": [
                {"previews": [{"backgroundCommand": {"command": "abcdef", "resultPreview": "0123456789"}}, "raw"]},
                "non-obj"
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        bound_projection_completion_previews(&mut proj, 3, 4);
        assert_eq!(proj["backgroundCommand"]["command"], "abc");
        assert_eq!(proj["backgroundCommand"]["resultPreview"], "0123");
        assert_eq!(proj["backgroundCommand"]["resultTruncated"], true);
        assert_eq!(
            proj["_bgCommandInjects"][0]["previews"][0]["backgroundCommand"]["resultPreview"],
            "0123"
        );

        // Injection record determinism & invalid errors
        let ev = json!({"roundNum": 2, "previews": [{"commandId": "bg_1"}]});
        let rec1 = background_command_injection_record(ev.as_object().unwrap(), "att-1").unwrap();
        let rec2 = background_command_injection_record(ev.as_object().unwrap(), "att-1").unwrap();
        assert_eq!(rec1["blockId"], rec2["blockId"]);
        assert!(rec1["blockId"]
            .as_str()
            .unwrap()
            .starts_with("injection:background-command:"));
        assert_eq!(rec1["count"], 1);
        assert_eq!(rec1["round"], 2);

        let err_empty =
            background_command_injection_record(json!({"previews": []}).as_object().unwrap(), "a")
                .unwrap_err();
        assert_eq!(
            err_empty.message,
            "Invalid background-command receipt batch"
        );
        let err_item = background_command_injection_record(
            json!({"previews": ["not-obj"]}).as_object().unwrap(),
            "a",
        )
        .unwrap_err();
        assert_eq!(
            err_item.message,
            "Invalid background-command receipt preview"
        );

        // Handoff round normalization extracts bg_... id from output
        let round = json!({
            "toolName": "run_command",
            "content": "started\n[Command moved to background: bg_abcdef012345. The command is still running; check later]\n",
            "results": [
                {"backgrounded": true},
                {"backgrounded": false},
                {"exitCode": "background", "backgroundCommandId": "bg_existing"}
            ]
        });
        let norm = normalize_handoff_round(round.as_object().unwrap());
        assert_eq!(norm["results"][0]["backgroundCommandId"], "bg_abcdef012345");
        assert!(norm["results"][1].get("backgroundCommandId").is_none());
        assert_eq!(norm["results"][2]["backgroundCommandId"], "bg_existing");

        let untouched = json!({"toolName": "read_file", "results": [{"backgrounded": true}]});
        assert_eq!(
            normalize_handoff_round(untouched.as_object().unwrap()),
            *untouched.as_object().unwrap()
        );
    }

    #[test]
    fn turn_initiation_steer_extraction_and_human_authorization_boundaries() {
        assert!(is_nonhuman_notice(&format!(
            "  [System{NONHUMAN_NOTICE_MARK}\nbody"
        )));
        assert!(!is_nonhuman_notice("Hello world"));

        assert_eq!(resolve_initiator(&json!({})), ("human".into(), None));
        assert_eq!(
            resolve_initiator(&json!({"origin": {"initiator": "timer"}})),
            ("timer".into(), None)
        );
        assert_eq!(
            resolve_initiator(&json!({"origin": {"initiator": "rogue"}})),
            ("unknown".into(), None)
        );
        assert_eq!(
            resolve_initiator(&json!({"_initiator": "brain"})),
            ("brain".into(), None)
        );
        assert_eq!(
            resolve_initiator(&json!({"_initiator": 42})),
            ("unknown".into(), Some("int".into()))
        );
        assert_eq!(
            resolve_initiator(&json!({"_initiator": true})),
            ("unknown".into(), Some("bool".into()))
        );

        assert_eq!(resolve_turn_initiator(&json!("not-obj")), "unknown");
        assert_eq!(resolve_turn_initiator(&json!({})), "human");
        assert_eq!(
            resolve_turn_initiator(&json!({"projection": {"origin": {"initiator": "channel"}}})),
            "channel"
        );
        assert_eq!(
            resolve_turn_initiator(&json!({"projection": {"origin": {"initiator": "bad"}}})),
            "unknown"
        );

        // Steered input turn extraction and refusal cases
        let valid_reply = json!({
            "turnId": "t-reply",
            "conversationId": "conv-1",
            "actor": "assistant",
            "projection": {
                "_userSteerInjects": [{
                    "blockId": "injection:user-steer:cmd-1",
                    "commandId": "cmd-1",
                    "deliveryState": "delivered",
                    "author": {"actor": "human", "text": "Change course", "origin": {"initiator": "human"}}
                }]
            }
        });
        let steered = steered_input_turn(&valid_reply, "cmd-1").expect("steered");
        assert_eq!(steered["actor"], "human");
        assert_eq!(steered["steerId"], "cmd-1");
        assert_eq!(steered["projection"]["content"], "Change course");

        let wrong_actor =
            steered_input_turn(&json!({"turnId": "t1", "actor": "human"}), "cmd-1").unwrap_err();
        assert!(wrong_actor.message.contains("not a reply"));

        let missing_steer = steered_input_turn(&valid_reply, "cmd-missing").unwrap_err();
        assert!(missing_steer.message.contains("has no steered message"));

        let mut queued_reply = valid_reply.clone();
        queued_reply["projection"]["_userSteerInjects"][0]["deliveryState"] = json!("queued");
        let queued_err = steered_input_turn(&queued_reply, "cmd-1").unwrap_err();
        assert!(queued_err
            .message
            .contains("was queued as the next request"));

        let mut no_author = valid_reply.clone();
        no_author["projection"]["_userSteerInjects"][0]["author"] = json!({"actor": "human"});
        let author_err = steered_input_turn(&no_author, "cmd-1").unwrap_err();
        assert!(author_err.message.contains("no recorded human author"));

        // Human authorization check
        let human_turn = json!({
            "actor": "human",
            "projection": {"role": "user", "actor": "human", "origin": {"initiator": "human"}}
        });
        assert!(!check_require_human_turn(&human_turn, false).unwrap());

        let forwarded = json!({
            "actor": "human",
            "projection": {
                "role": "user",
                "origin": {
                    "initiator": "human",
                    "forwardedFrom": {"conversationId": "c1", "turnId": "t1"}
                }
            }
        });
        assert!(check_require_human_turn(&forwarded, true).unwrap());
        let fwd_err = check_require_human_turn(&forwarded, false).unwrap_err();
        assert!(fwd_err
            .message
            .contains("requires owner-scoped verification"));

        let synth_origin = json!({
            "actor": "human",
            "projection": {"origin": {"initiator": "human", "autopilotRunId": "run-1"}}
        });
        assert_eq!(
            check_require_human_turn(&synth_origin, true)
                .unwrap_err()
                .message,
            "Synthetic authorization origin denied"
        );

        let synth_marker = json!({
            "actor": "human",
            "projection": {"role": "user", "_peerMessage": true}
        });
        assert_eq!(
            check_require_human_turn(&synth_marker, true)
                .unwrap_err()
                .message,
            "Synthetic source cannot grant dispatch authority"
        );
    }

    #[test]
    fn legacy_image_transport_parses_base64_and_data_uri_and_rejects_invalid() {
        let b64_img = json!({"base64": "QUFBQQ==", "mediaType": " IMAGE/PNG "});
        let desc = legacy_turn_image_payload_desc(&b64_img).expect("base64 desc");
        assert_eq!(desc.source_field, "base64");
        assert_eq!(desc.encoded_start, 0);
        assert_eq!(desc.encoded_length, 8);
        assert_eq!(desc.media_type, "image/png");

        // Fallback to preview data URI mediaType when base64 lacks allowed mediaType
        let fallback_img = json!({
            "base64": "QUFBQQ==",
            "mediaType": "image/bmp",
            "preview": "data:image/webp;base64,QUFBQQ=="
        });
        let desc2 = legacy_turn_image_payload_desc(&fallback_img).expect("fallback desc");
        assert_eq!(desc2.source_field, "base64");
        assert_eq!(desc2.media_type, "image/webp");

        // Preview-only data URI
        let preview_only = json!({"preview": "data:image/jpeg;base64,QUFBQQ=="});
        let desc3 = legacy_turn_image_payload_desc(&preview_only).expect("preview desc");
        assert_eq!(desc3.source_field, "preview");
        assert_eq!(desc3.encoded_start, "data:image/jpeg;base64,".len());
        assert_eq!(desc3.encoded_length, 8);
        assert_eq!(desc3.media_type, "image/jpeg");

        // Rejects non-multiple-of-4 base64, unsupported mime, and empty payloads
        assert!(legacy_turn_image_payload_desc(
            &json!({"base64": "AAA", "mediaType": "image/png"})
        )
        .is_none());
        assert!(legacy_turn_image_payload_desc(
            &json!({"preview": "data:text/html;base64,QUFBQQ=="})
        )
        .is_none());
        assert!(
            legacy_turn_image_payload_desc(&json!({"preview": "data:image/png;base64,"})).is_none()
        );
        assert!(legacy_turn_image_payload_desc(&json!("not-obj")).is_none());
    }

    #[test]
    fn trace_compaction_observation_validation_and_evidence_merge() {
        // sanitize_trace_value strips _private keys and flattens depth >= 5
        let deep = json!({"_secret": 1, "a": {"b": {"c": {"d": {"e": {"f": 9}}}}}});
        let clean = sanitize_trace_value(&deep, 0);
        assert!(clean.get("_secret").is_none());
        assert!(clean["a"]["b"]["c"]["d"]["e"].is_string());

        // bounded_trace_rows keeps head+tail when keep_recent=false, or tail when keep_recent=true
        let rows: Value = (0..10).map(|i| json!({"i": i})).collect::<Vec<_>>().into();
        let (ht, d1) = bounded_trace_rows(Some(&rows), 4, false);
        assert_eq!(d1, 6);
        assert_eq!(
            ht,
            vec![
                json!({"i": 0}),
                json!({"i": 1}),
                json!({"i": 8}),
                json!({"i": 9})
            ]
        );
        let (rec, d2) = bounded_trace_rows(Some(&rows), 4, true);
        assert_eq!(d2, 6);
        assert_eq!(
            rec,
            vec![
                json!({"i": 6}),
                json!({"i": 7}),
                json!({"i": 8}),
                json!({"i": 9})
            ]
        );

        // Tight byte-budget compaction exercises progressive shedding through summary-only fallback
        let big_spans: Vec<Value> = (0..40)
            .map(|i| json!({"id": i, "attrs": {"blob": "x".repeat(200)}}))
            .collect();
        let big_trace = json!({
            "version": 1,
            "taskId": "task-1",
            "spans": big_spans,
            "gaps": (0..25).map(|i| json!({"gap": i, "note": "g".repeat(100)})).collect::<Vec<_>>(),
            "statusHistory": (0..25).map(|i| json!({"s": i, "detail": "d".repeat(100)})).collect::<Vec<_>>(),
            "clientObservations": (0..20).map(|i| json!({"o": i, "reason": "r".repeat(100)})).collect::<Vec<_>>(),
            "summary": {
                "totalMs": 500,
                "extraStripped": "y".repeat(400),
                "overBudget": (0..10).map(|i| json!({"k": i, "blob": "o".repeat(120)})).collect::<Vec<_>>(),
            }
        });
        let compacted = with_max_status_entries(Some(20), || {
            compact_trace_document_with_budget(&big_trace, Some(&json!("server")), 600)
        });
        assert_eq!(compacted["compacted"], true);
        assert_eq!(compacted["detailCompacted"], true);
        assert_eq!(compacted["source"], "server");
        assert_eq!(compacted["summary"]["totalMs"], 500);
        assert!(compacted["summary"].get("extraStripped").is_none());
        assert!(compacted["droppedSpans"].as_i64().unwrap() > 0);
        assert!(compacted["statusDroppedCount"].as_i64().unwrap() > 0);

        // append_client_trace_observation: valid, dedup, clock skew, and all rejection cases
        let obs = json!({
            "observationId": "obs-1:alpha",
            "attemptId": "att-1",
            "clientId": "browser-1",
            "kind": "phase_painted",
            "phase": "streaming",
            "visibility": "visible",
            "healthState": "live",
            "serverEmittedAt": 2000,
            "receivedAt": 1950, // negative transport -> clockSkewSuspected=true, transportMs=0
            "paintedAt": 2020,  // renderMs = 70
        });
        let (trace1, added) =
            append_client_trace_observation(&json!({}), &obs, "task-1", "att-1", 2050).unwrap();
        assert!(added);
        let row = &trace1["clientObservations"][0];
        assert_eq!(row["renderMs"], 70);
        assert_eq!(row["transportMs"], 0);
        assert_eq!(row["clockSkewSuspected"], true);

        // Duplicate observationId is idempotent (added=false)
        let (_, added_dup) = append_client_trace_observation(
            &Value::Object(trace1.clone()),
            &obs,
            "task-1",
            "att-1",
            2100,
        )
        .unwrap();
        assert!(!added_dup);

        // Extreme positive skew sets clockSkewSuspected without transportMs
        let extreme = json!({
            "observationId": "obs-2",
            "attemptId": "att-1",
            "clientId": "browser-1",
            "kind": "terminal_painted",
            "serverEmittedAt": 1000,
            "receivedAt": 1000 + 25 * 60 * 60 * 1000,
        });
        let (trace2, added2) = append_client_trace_observation(
            &Value::Object(trace1.clone()),
            &extreme,
            "task-1",
            "att-1",
            2200,
        )
        .unwrap();
        assert!(added2);
        assert_eq!(trace2["clientObservations"][1]["clockSkewSuspected"], true);
        assert!(trace2["clientObservations"][1].get("transportMs").is_none());

        // Validation errors
        assert_eq!(
            append_client_trace_observation(&json!({}), &json!("x"), "t", "a", 0)
                .unwrap_err()
                .message,
            "observation must be an object"
        );
        assert!(append_client_trace_observation(
            &json!({}),
            &json!({"unknownField": 1}),
            "t",
            "a",
            0
        )
        .unwrap_err()
        .message
        .contains("unsupported perception fields"));
        assert_eq!(
            append_client_trace_observation(
                &json!({}),
                &json!({"observationId": "-bad", "attemptId": "a", "clientId": "c", "kind": "phase_painted"}),
                "t",
                "a",
                0
            )
            .unwrap_err()
            .message,
            "observationId has an invalid format"
        );
        assert_eq!(
            append_client_trace_observation(
                &json!({}),
                &json!({"observationId": "ok1", "attemptId": "wrong", "clientId": "c", "kind": "phase_painted"}),
                "t",
                "a",
                0
            )
            .unwrap_err()
            .message,
            "attemptId does not match the authoritative attempt"
        );
        assert_eq!(
            append_client_trace_observation(
                &json!({}),
                &json!({"observationId": "ok1", "attemptId": "a", "clientId": "c", "kind": "phase_painted", "visibility": "minimized"}),
                "t",
                "a",
                0
            )
            .unwrap_err()
            .message,
            "invalid perception visibility"
        );
        assert_eq!(
            append_client_trace_observation(
                &json!({}),
                &json!({"observationId": "ok1", "attemptId": "a", "clientId": "c", "kind": "phase_painted", "healthState": "broken"}),
                "t",
                "a",
                0
            )
            .unwrap_err()
            .message,
            "invalid perception healthState"
        );
        assert_eq!(
            append_client_trace_observation(
                &json!({}),
                &json!({"observationId": "ok1", "attemptId": "a", "clientId": "c", "kind": "phase_painted", "retryCount": -1}),
                "t",
                "a",
                0
            )
            .unwrap_err()
            .message,
            "retryCount must be a nonnegative safe integer"
        );
        assert_eq!(
            append_client_trace_observation(
                &json!({}),
                &json!({"observationId": "ok1", "attemptId": "a", "clientId": "c", "kind": "bogus"}),
                "t",
                "a",
                0
            )
            .unwrap_err()
            .message,
            "invalid perception observation kind"
        );

        // merge_client_trace_evidence ignores mismatched taskId and merges matching taskId
        let server = json!({"version": 1, "taskId": "task-1", "totalMs": 120});
        let ignored = merge_client_trace_evidence(
            &server,
            &json!({"taskId": "other-task", "clientObservations": [{"observationId": "x"}]}),
            "task-1",
        );
        assert!(ignored.get("clientObservations").is_none());

        let merged = merge_client_trace_evidence(
            &server,
            &json!({"taskId": "task-1", "clientObservations": [{"observationId": "obs-1"}], "clientObservationDroppedCount": 3}),
            "task-1",
        );
        assert_eq!(merged["clientObservations"].as_array().unwrap().len(), 1);
        assert_eq!(merged["clientObservationDroppedCount"], 3);
        assert_eq!(merged["compacted"], true);
    }
}
