//! Pure-Rust Turn lifecycle command builders, validators, error classifiers,
//! lane paging state machine, event recording planners, abort/recovery planners,
//! and projection filters (Phase 5 deep retirement of `lib/turn_lifecycle.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::RpcError;
use crate::projection;

const ACTORS: &[&str] = &["human", "assistant", "planner", "critic", "virtual_user"];
const INPUT_ACTORS: &[&str] = &["human", "virtual_user", "critic"];
const ATTEMPT_OPERATIONS: &[&str] = &[
    "continue",
    "checkpoint_resume",
    "regenerate",
    "answer_guidance",
];
const LIVE_ATTEMPT_STATUSES: &[&str] = &["pending", "running"];
const TERMINAL_EVENTS: &[&str] = &["done", "error", "aborted"];
const DEBUG_EVIDENCE_EVENTS: &[&str] = &["messages_snapshot", "tool_compacted"];
const LIGHT_PROJECTION_KEYS: &[&str] = &[
    "content",
    "thinking",
    "segments",
    "model",
    "usage",
    "translation",
    "_translateDone",
    "_translateSkippedReason",
];
const DELTA_MAX_SKEW_MS: i64 = 300_000;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Recursively sort all JSON object keys so `serde_json::to_string` matches
/// Python `orjson.dumps(v, option=orjson.OPT_SORT_KEYS)` byte-for-byte.
pub fn canonical_sorted_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, canonical_sorted_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_sorted_value).collect()),
        other => other.clone(),
    }
}

pub fn canonical_sorted_json(val: &Value) -> String {
    let sorted = canonical_sorted_value(val);
    serde_json::to_string(&sorted).unwrap_or_else(|_| "null".to_owned())
}

fn non_bool_i64(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        return None;
    }
    v.as_i64()
}

fn non_bool_nonneg_i64(v: &Value) -> Option<i64> {
    non_bool_i64(v).filter(|&n| n >= 0)
}

fn req_str<'a>(p: &'a Value, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_bool(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn obj_or_empty(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    }
}

pub fn delete_receipt_command_id(kind: &str, identities: &[String]) -> String {
    let joined = identities.join("\0");
    format!("{kind}:{}", sha256_hex(joined.as_bytes()))
}

pub fn prepare_create_turn_pair(p: &Value) -> Result<Value, RpcError> {
    let command_id = req_str(p, "command_id");
    if command_id.is_empty() {
        return Err(RpcError::bad_request(
            "commandId is required",
            Some("commandId".to_owned()),
        ));
    }
    let output_actor = req_str(p, "output_actor");
    if !ACTORS.contains(&output_actor) || output_actor == "human" {
        return Err(RpcError::bad_request(
            "invalid output actor",
            Some("actor".to_owned()),
        ));
    }
    let input_actor = req_str(p, "input_actor");
    if !INPUT_ACTORS.contains(&input_actor) {
        return Err(RpcError::bad_request(
            "invalid input actor",
            Some("inputActor".to_owned()),
        ));
    }
    let lane_raw = req_str(p, "lane_id");
    let lane_id = if lane_raw.is_empty() { "main" } else { lane_raw };
    let kind_raw = req_str(p, "kind");
    let kind = if kind_raw.is_empty() { "reply" } else { kind_raw };
    let input_kind_raw = req_str(p, "input_kind");
    let input_kind = if input_kind_raw.is_empty() {
        "input"
    } else {
        input_kind_raw
    };
    let in_pres = req_str(p, "input_presentation_id");
    let input_presentation_id = if in_pres.is_empty() {
        format!("{command_id}:input")
    } else {
        in_pres.to_owned()
    };
    let out_pres = req_str(p, "output_presentation_id");
    let output_presentation_id = if out_pres.is_empty() {
        format!("{command_id}:output")
    } else {
        out_pres.to_owned()
    };
    let parent_turn_id = p.get("parent_turn_id").cloned().unwrap_or(Value::Null);
    let has_parent = match &parent_turn_id {
        Value::String(s) => !s.is_empty(),
        Value::Null => false,
        _ => true,
    };

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(req_str(p, "conversation_id").to_owned()),
    );
    payload.insert(
        "user_id".to_owned(),
        p.get("user_id").cloned().unwrap_or(Value::Null),
    );
    payload.insert(
        "command_id".to_owned(),
        Value::String(command_id.to_owned()),
    );
    payload.insert(
        "input_projection".to_owned(),
        p.get("input_projection").cloned().unwrap_or(Value::Null),
    );
    payload.insert("config".to_owned(), obj_or_empty(p.get("config")));
    payload.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    payload.insert("parent_turn_id".to_owned(), parent_turn_id);
    payload.insert("kind".to_owned(), Value::String(kind.to_owned()));
    payload.insert(
        "output_actor".to_owned(),
        Value::String(output_actor.to_owned()),
    );
    payload.insert(
        "run_id".to_owned(),
        Value::String(req_str(p, "run_id").to_owned()),
    );
    payload.insert(
        "input_actor".to_owned(),
        Value::String(input_actor.to_owned()),
    );
    payload.insert(
        "input_kind".to_owned(),
        Value::String(input_kind.to_owned()),
    );
    payload.insert(
        "require_parent_is_lane_tail".to_owned(),
        Value::Bool(opt_bool(p, "require_parent_is_lane_tail", false)),
    );
    payload.insert(
        "require_parent_not_stopped".to_owned(),
        Value::Bool(opt_bool(p, "require_parent_not_stopped", false)),
    );
    payload.insert(
        "require_lane_idle".to_owned(),
        Value::Bool(opt_bool(p, "require_lane_idle", false)),
    );
    payload.insert(
        "reject_if_human_queued".to_owned(),
        Value::Bool(opt_bool(p, "reject_if_human_queued", false)),
    );
    payload.insert(
        "conversation_defaults".to_owned(),
        obj_or_empty(p.get("conversation_defaults")),
    );
    payload.insert(
        "dispatch_mode".to_owned(),
        Value::String(req_str(p, "dispatch_mode").to_owned()),
    );
    payload.insert(
        "input_presentation_id".to_owned(),
        Value::String(input_presentation_id),
    );
    payload.insert(
        "output_presentation_id".to_owned(),
        Value::String(output_presentation_id),
    );
    payload.insert(
        "queue_binding".to_owned(),
        obj_or_empty(p.get("queue_binding")),
    );

    if let Some(rev) = p.get("expected_conversation_revision") {
        if !rev.is_null() {
            let n = non_bool_nonneg_i64(rev)
                .ok_or_else(|| RpcError::value("Invalid expected conversation revision"))?;
            payload.insert("expected_conversation_revision".to_owned(), json!(n));
        }
    }
    if let Some(prev) = p.get("expected_parent_projection_revision") {
        if !prev.is_null() {
            let n = non_bool_nonneg_i64(prev).filter(|_| has_parent).ok_or_else(|| {
                RpcError::value("Invalid parent projection revision")
            })?;
            payload.insert("expected_parent_projection_revision".to_owned(), json!(n));
        }
    }
    Ok(Value::Object(payload))
}

pub fn classify_lifecycle_storage_error(
    op: &str,
    code: &str,
    is_command_reuse: bool,
) -> Value {
    let (action, conflict_code): (&str, Option<&str>) = match op {
        "create_turn_pair" => match code {
            "database_not_found" => ("not_found", None),
            "turn_in_progress" => ("lane_busy", Some("lane_busy")),
            "turn_parent_invalid" => ("conflict", Some("invalid_parent_turn")),
            "turn_lane_advanced" => ("lane_advanced", Some("lane_advanced")),
            "turn_superseded_by_human" => ("conflict", Some("superseded_by_human")),
            "database_conflict" => ("conflict", Some("database_conflict")),
            _ => ("reraise", None),
        },
        "activate_queued" => match code {
            "database_not_found" => ("not_found", None),
            "turn_in_progress" => ("conflict", Some("lane_busy")),
            "database_conflict" => ("conflict", Some("database_conflict")),
            _ => ("reraise", None),
        },
        "commit_steer" => {
            if code == "database_not_found" {
                ("not_found", None)
            } else if is_command_reuse {
                ("conflict", Some("command_reused"))
            } else if code == "database_conflict" || code == "turn_in_progress" {
                ("conflict", Some("steer_window_closed"))
            } else {
                ("reraise", None)
            }
        }
        "create_attempt" => match code {
            "turn_later_turns_unacknowledged" => {
                ("later_turns_refused", Some("later_turns_unacknowledged"))
            }
            "turn_later_turns_changed" => ("later_turns_refused", Some("later_turns_changed")),
            "database_not_found" => ("not_found", None),
            "turn_projection_stale" => ("stale_projection_hydrate", Some("stale_projection")),
            "database_conflict" => ("conflict", Some("database_conflict")),
            _ => ("reraise", None),
        },
        "update_projection" => match code {
            "database_not_found" => ("not_found", None),
            "turn_projection_stale" => ("conflict", Some("stale_projection")),
            "turn_in_progress" => ("conflict", Some("turn_in_progress")),
            "database_conflict" => ("conflict", Some("database_conflict")),
            _ => ("reraise", None),
        },
        "record_perception" => match code {
            "database_not_found" => ("not_found", None),
            "database_conflict" | "turn_projection_stale" => ("conflict", Some(code)),
            _ => ("reraise", None),
        },
        // cancel_queued, append_settled, branch_create, branch_delete, delete_turns, guidance_answer
        _ => match code {
            "database_not_found" => ("not_found", None),
            "database_conflict" => ("conflict", Some("database_conflict")),
            _ => ("reraise", None),
        },
    };
    json!({
        "action": action,
        "conflict_code": conflict_code,
    })
}

pub fn prepare_create_attempt(p: &Value) -> Result<Value, RpcError> {
    let command_id = req_str(p, "command_id");
    if command_id.is_empty() {
        return Err(RpcError::bad_request(
            "commandId is required",
            Some("commandId".to_owned()),
        ));
    }
    let operation = req_str(p, "operation");
    if !ATTEMPT_OPERATIONS.contains(&operation) {
        return Err(RpcError::bad_request(
            "operation must be continue, checkpoint_resume, regenerate, or answer_guidance",
            Some("operation".to_owned()),
        ));
    }
    let mut payload = Map::new();
    for key in [
        "conversation_id",
        "user_id",
        "turn_id",
        "command_id",
        "operation",
        "expected_projection_revision",
        "config",
        "resume_anchor",
        "input_update",
        "expected_input_projection_revision",
        "target_actor",
        "target_kind",
        "dispatch_mode",
    ] {
        payload.insert(
            key.to_owned(),
            p.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    if let Some(discard) = p.get("discard_later_turn_ids") {
        if !discard.is_null() {
            payload.insert("discard_later_turn_ids".to_owned(), discard.clone());
        }
    }
    Ok(Value::Object(payload))
}

pub fn prepare_append_settled(p: &Value) -> Value {
    let status = req_str(p, "status");
    let lane_raw = req_str(p, "lane_id");
    let lane_id = if lane_raw.is_empty() { "main" } else { lane_raw };
    let settlement = match p.get("settlement") {
        Some(v) if !v.is_null() && !(v.as_object().is_some_and(Map::is_empty)) => v.clone(),
        _ => json!({
            "outcome": status,
            "cause": "ingested",
            "resumeOptions": [],
        }),
    };
    let mut payload = Map::new();
    for key in [
        "conversation_id",
        "user_id",
        "command_id",
        "actor",
        "projection",
        "kind",
        "status",
        "run_id",
    ] {
        payload.insert(
            key.to_owned(),
            p.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    payload.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    payload.insert(
        "conversation_defaults".to_owned(),
        obj_or_empty(p.get("conversation_defaults")),
    );
    payload.insert("settlement".to_owned(), settlement);
    if let Some(created) = p.get("created_at").and_then(Value::as_i64) {
        payload.insert("created_at".to_owned(), json!(created));
    }
    Value::Object(payload)
}

pub fn prepare_commit_steer(p: &Value) -> Value {
    let conv_id = req_str(p, "conversation_id");
    let cmd_id = req_str(p, "command_id");
    let mut payload = Map::new();
    for key in ["conversation_id", "attempt_id", "command_id", "text", "user_id"] {
        payload.insert(key.to_owned(), p.get(key).cloned().unwrap_or(Value::Null));
    }
    if let Some(images) = p.get("images") {
        if images.as_array().is_some_and(|a| !a.is_empty()) {
            payload.insert("images".to_owned(), images.clone());
        }
    }
    if let Some(author) = p.get("author") {
        if !author.is_null() {
            payload.insert("author".to_owned(), author.clone());
        }
    }
    json!({
        "payload": Value::Object(payload),
        "command_id": format!("turn-steer-commit:{conv_id}:{cmd_id}"),
    })
}

pub fn prepare_update_projection(p: &Value) -> Value {
    let turn_id = req_str(p, "turn_id");
    let exp_rev = p
        .get("expected_projection_revision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut payload = Map::new();
    for key in [
        "conversation_id",
        "user_id",
        "turn_id",
        "projection",
        "expected_projection_revision",
    ] {
        payload.insert(key.to_owned(), p.get(key).cloned().unwrap_or(Value::Null));
    }
    payload.insert(
        "preserve_activity".to_owned(),
        Value::Bool(opt_bool(p, "preserve_activity", false)),
    );
    let mut command_id = format!("turn-projection:{turn_id}:{exp_rev}");
    if let Some(ret) = p.get("background_retirement") {
        if !ret.is_null() {
            payload.insert("background_command_retirement".to_owned(), ret.clone());
            let canonical = canonical_sorted_json(ret);
            let hex = sha256_hex(canonical.as_bytes());
            command_id.push_str(":retire:");
            command_id.push_str(&hex[..16]);
        }
    }
    json!({
        "payload": Value::Object(payload),
        "command_id": command_id,
    })
}

pub fn prepare_turn_perception(p: &Value) -> Result<Value, RpcError> {
    let obs = p
        .get("observation")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let obs_id = obs
        .get("observationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if obs_id.is_empty() {
        return Err(RpcError::bad_request(
            "observationId is required",
            Some("observationId".to_owned()),
        ));
    }
    let user_id = p.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let attempt_id = req_str(p, "attempt_id");
    let receipt_identity = sha256_hex(format!("{user_id}\0{attempt_id}\0{obs_id}").as_bytes());
    Ok(json!({
        "payload": {
            "conversation_id": req_str(p, "conversation_id"),
            "user_id": user_id,
            "turn_id": req_str(p, "turn_id"),
            "attempt_id": attempt_id,
            "observation": Value::Object(obs),
        },
        "command_id": format!("turn-perception:{user_id}:{receipt_identity}"),
    }))
}

pub fn prepare_delete_turns(p: &Value) -> Result<Value, RpcError> {
    let conv_id = req_str(p, "conversation_id");
    let mut wanted_set: BTreeSet<String> = BTreeSet::new();
    if let Some(arr) = p.get("turn_ids").and_then(Value::as_array) {
        for item in arr {
            let s = match item {
                Value::String(s) if !s.is_empty() => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            wanted_set.insert(s);
        }
    }
    if wanted_set.is_empty() {
        return Err(RpcError::bad_request(
            "turnIds required",
            Some("turnIds".to_owned()),
        ));
    }
    let wanted: Vec<String> = wanted_set.into_iter().collect();
    let mut idents = Vec::with_capacity(wanted.len() + 1);
    idents.push(conv_id.to_owned());
    idents.extend(wanted.iter().cloned());
    let command_id = delete_receipt_command_id("turn-delete", &idents);
    Ok(json!({
        "payload": {
            "conversation_id": conv_id,
            "user_id": p.get("user_id").cloned().unwrap_or(Value::Null),
            "turn_ids": wanted,
        },
        "command_id": command_id,
    }))
}

pub fn prepare_read_events(p: &Value) -> Value {
    let raw_limit = p.get("limit").and_then(Value::as_i64).unwrap_or(1000);
    let limit = raw_limit.clamp(1, 5000);
    let mode = if req_str(p, "projection_mode") == "patch" {
        "patch"
    } else {
        "full"
    };
    let after = p.get("after").and_then(Value::as_i64).unwrap_or(0);
    json!({
        "attempt_id": req_str(p, "attempt_id"),
        "after": after,
        "user_id": p.get("user_id").cloned().unwrap_or(Value::Null),
        "limit": limit,
        "projection_mode": mode,
    })
}

pub fn prepare_list_dispatchable(p: &Value) -> Result<Value, RpcError> {
    let cutoff = p
        .get("created_before_ms")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let limit = p.get("limit").and_then(Value::as_i64).unwrap_or(8);
    if cutoff < 0 {
        return Err(RpcError::value("created_before_ms must be non-negative"));
    }
    if !(1..=32).contains(&limit) {
        return Err(RpcError::value(
            "dispatchable attempt limit must be between 1 and 32",
        ));
    }
    Ok(json!({
        "created_before_ms": cutoff,
        "limit": limit,
    }))
}

pub fn validate_turn_read(p: &Value) -> Result<Value, RpcError> {
    let inc = p
        .get("include_projection")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::type_err("Invalid Turn projection flag"))?;
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(req_str(p, "conversation_id").to_owned()),
    );
    payload.insert(
        "turn_id".to_owned(),
        Value::String(req_str(p, "turn_id").to_owned()),
    );
    payload.insert(
        "user_id".to_owned(),
        p.get("user_id").cloned().unwrap_or(Value::Null),
    );
    if !inc {
        payload.insert("include_projection".to_owned(), Value::Bool(false));
    }
    if let Some(preview) = p.get("content_preview_chars") {
        if !preview.is_null() {
            let n = non_bool_i64(preview)
                .filter(|&v| !inc && v >= 1)
                .ok_or_else(|| {
                    RpcError::type_err(
                        "A content preview is a positive count on a metadata read",
                    )
                })?;
            payload.insert("content_preview_chars".to_owned(), json!(n));
        }
    }
    Ok(Value::Object(payload))
}

pub fn validate_attempt_read(p: &Value) -> Result<Value, RpcError> {
    let inc = p
        .get("include_execution_config")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::type_err("Invalid execution config flag"))?;
    let mut payload = Map::new();
    payload.insert(
        "attempt_id".to_owned(),
        Value::String(req_str(p, "attempt_id").to_owned()),
    );
    payload.insert(
        "user_id".to_owned(),
        p.get("user_id").cloned().unwrap_or(Value::Null),
    );
    if inc {
        payload.insert("include_execution_config".to_owned(), Value::Bool(true));
    }
    Ok(Value::Object(payload))
}

pub fn validate_turn_metadata_row(p: &Value) -> Result<Value, RpcError> {
    let row = match p.get("row") {
        Some(Value::Object(m)) if !m.contains_key("projection") => m.clone(),
        _ => {
            return Err(RpcError::storage_protocol(
                "Turn metadata read returned an invalid result",
            ));
        }
    };
    let preview_limit = p.get("content_preview_chars").and_then(Value::as_u64);
    let mut row_out = row;
    let mut preview_val: Value = Value::Null;
    let mut has_preview = false;
    if let Some(limit) = preview_limit {
        if !row_out.contains_key("contentPreview") {
            return Ok(json!({
                "needs_fallback": true,
                "row": Value::Object(row_out),
            }));
        }
        has_preview = true;
        preview_val = row_out.remove("contentPreview").unwrap_or(Value::Null);
        let valid_preview = match &preview_val {
            Value::Null => true,
            Value::String(s) => (s.chars().count() as u64) <= limit,
            _ => false,
        };
        if !valid_preview {
            return Err(RpcError::storage_protocol(
                "Turn content preview read returned an invalid result",
            ));
        }
    }
    let expected_turn = req_str(p, "turn_id");
    let expected_conv = req_str(p, "conversation_id");
    let row_turn = row_out.get("turnId").and_then(Value::as_str).unwrap_or("");
    let row_conv = row_out
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let identity_ok = row_turn == expected_turn && row_conv == expected_conv;
    Ok(json!({
        "needs_fallback": false,
        "row": Value::Object(row_out),
        "has_preview": has_preview,
        "preview": preview_val,
        "identity_ok": identity_ok,
    }))
}

pub fn plan_lane_page(p: &Value) -> Result<Value, RpcError> {
    let page = match p.get("page") {
        Some(Value::Object(m)) => m,
        _ => return Ok(json!({ "action": "done" })),
    };
    let sync_seq = p.get("sync_sequence").and_then(Value::as_i64).unwrap_or(0);
    let before_ordinal = p.get("before_ordinal").and_then(Value::as_i64);
    if page.get("stale").and_then(Value::as_bool).unwrap_or(false) {
        let head = page
            .get("syncSequence")
            .and_then(non_bool_i64)
            .filter(|&h| h != sync_seq)
            .ok_or_else(|| RpcError::storage_protocol("Turn page stale head is malformed"))?;
        return Ok(json!({ "action": "retry_stale", "sync_sequence": head }));
    }
    let turns = page
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut attempts_by_id: HashMap<String, Value> = HashMap::new();
    if let Some(arr) = page.get("attempts").and_then(Value::as_array) {
        for att in arr {
            if let Some(aid) = att.get("attemptId").and_then(Value::as_str) {
                attempts_by_id.insert(aid.to_owned(), att.clone());
            }
        }
    }
    let mut pairs: Vec<Value> = Vec::with_capacity(turns.len());
    for row in turns.iter().rev() {
        let att = row
            .get("currentAttemptId")
            .and_then(Value::as_str)
            .and_then(|aid| attempts_by_id.get(aid))
            .cloned()
            .unwrap_or(Value::Null);
        pairs.push(json!([row, att]));
    }
    let has_more = page
        .get("hasMore")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let next_before = if has_more {
        let nb = page
            .get("nextBeforeOrdinal")
            .and_then(non_bool_i64)
            .filter(|&nb| !turns.is_empty() && before_ordinal.is_none_or(|b| nb < b))
            .ok_or_else(|| RpcError::storage_protocol("Turn page cursor did not advance"))?;
        Some(nb)
    } else {
        None
    };
    Ok(json!({
        "action": "emit",
        "pairs": pairs,
        "has_more": has_more,
        "next_before_ordinal": next_before,
    }))
}

pub fn extract_branch_lane_ids(projection_val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(branches) = projection_val
        .as_object()
        .and_then(|o| o.get("_branchLanes"))
        .and_then(Value::as_array)
    {
        for b in branches {
            if let Some(lid) = b
                .as_object()
                .and_then(|o| o.get("laneId"))
                .and_then(Value::as_str)
            {
                if !lid.is_empty() && seen.insert(lid.to_owned()) {
                    out.push(lid.to_owned());
                }
            }
        }
    }
    out
}

pub fn is_busy_lane_row(row: &Value, attempt: &Value) -> bool {
    let row_live = row
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| LIVE_ATTEMPT_STATUSES.contains(&s));
    let att_live = attempt
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| LIVE_ATTEMPT_STATUSES.contains(&s));
    let queue_bound = match attempt.get("queueBinding") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    row_live && att_live && !queue_bound
}

pub fn filter_light_projection(proj: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = proj.as_object() {
        for &key in LIGHT_PROJECTION_KEYS {
            if let Some(v) = map.get(key) {
                out.insert(key.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn check_list_turns_delta_eligible(p: &Value) -> Value {
    let raw_limit = p.get("limit").and_then(Value::as_i64).unwrap_or(500);
    let limit = if raw_limit == 0 {
        500
    } else {
        raw_limit.clamp(1, 2000)
    };
    let has_lane = p.get("lane_id").is_some_and(|v| !v.is_null());
    let has_after = p.get("after_ordinal").is_some_and(|v| !v.is_null());
    let since_ms = p.get("since_ms").and_then(Value::as_i64);
    let now_entry = p.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let use_delta = !has_lane
        && !has_after
        && since_ms.is_some_and(|s| s > 0 && s <= now_entry + DELTA_MAX_SKEW_MS);
    json!({
        "limit": limit,
        "use_delta": use_delta,
    })
}

pub fn plan_commit_round_file_changes(p: &Value) -> Value {
    let task_id = req_str(p, "task_id");
    let truncated = opt_bool(p, "truncated", false);
    let files = p
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if files.is_empty() {
        return json!({ "noop": true });
    }
    let mut proj = match p.get("projection") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    if let Some(Value::Object(existing)) = proj.get("fileChanges") {
        let same_task = existing
            .get("taskId")
            .and_then(Value::as_str)
            .unwrap_or("")
            == task_id;
        let same_files = existing.get("files").and_then(Value::as_array) == Some(&files);
        let trunc_ok = !truncated
            || existing
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if same_task && same_files && trunc_ok {
            return json!({ "noop": true });
        }
    }
    proj.insert("modifiedFileList".to_owned(), Value::Array(files));
    if truncated {
        proj.insert("modifiedFilesTruncated".to_owned(), Value::Bool(true));
    }
    if let Some(mc) = p.get("modified_count").and_then(non_bool_nonneg_i64) {
        proj.insert("modifiedFiles".to_owned(), json!(mc));
    }
    let proj_val = Value::Object(proj);
    match projection::file_changes_block(task_id, &proj_val) {
        None => json!({ "noop": true }),
        Some(block) => {
            let mut out = proj_val.as_object().cloned().unwrap_or_default();
            out.insert("fileChanges".to_owned(), block);
            json!({ "noop": false, "projection": Value::Object(out) })
        }
    }
}

pub fn plan_abort_attempt(p: &Value) -> Value {
    let row = p.get("row").and_then(Value::as_object);
    let attempt_id = req_str(p, "attempt_id");
    let Some(row) = row else {
        return json!({ "mode": "not_found" });
    };
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    let task_id = row.get("taskId").and_then(Value::as_str).unwrap_or("");
    let conv_id = row
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !LIVE_ATTEMPT_STATUSES.contains(&status) {
        let settled = row
            .get("settledAt")
            .filter(|v| !v.is_null() && v.as_f64().is_some_and(|n| n > 0.0))
            .or_else(|| row.get("createdAt"));
        let ended_at = settled
            .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
            .filter(|&n| n > 0.0)
            .map_or(0.0, |n| n / 1000.0);
        return json!({
            "mode": "already_terminal",
            "conversation_id": conv_id,
            "ended_at": ended_at,
            "response": {
                "attemptId": attempt_id,
                "status": status,
                "alreadyTerminal": true,
            },
        });
    }
    if let Some(qid) = row
        .get("queueBinding")
        .and_then(Value::as_object)
        .and_then(|q| q.get("queueId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return json!({
            "mode": "queue_cancel",
            "conversation_id": conv_id,
            "queue_id": qid,
        });
    }
    let durable_worker = task_id == format!("conversation-attempt:{attempt_id}");
    json!({
        "mode": "live",
        "conversation_id": conv_id,
        "task_id": task_id,
        "durable_worker": durable_worker,
    })
}

pub fn build_synthetic_abort_task(p: &Value) -> Value {
    let proj = p
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let abort_reason = req_str(p, "abort_reason");
    let abort_detail = req_str(p, "abort_detail");
    let mut task = Map::new();
    task.insert(
        "_attemptId".to_owned(),
        Value::String(req_str(p, "attempt_id").to_owned()),
    );
    task.insert(
        "_userId".to_owned(),
        p.get("user_id").cloned().unwrap_or(Value::Null),
    );
    task.insert("id".to_owned(), Value::String(String::new()));
    task.insert("status".to_owned(), Value::String("aborted".to_owned()));
    task.insert("aborted".to_owned(), Value::Bool(true));
    task.insert(
        "content".to_owned(),
        proj.get("content")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    task.insert(
        "thinking".to_owned(),
        proj.get("thinking")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    task.insert(
        "toolRounds".to_owned(),
        proj.get("toolRounds")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    task.insert(
        "segments".to_owned(),
        proj.get("segments")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    task.insert(
        "model".to_owned(),
        proj.get("model")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    if !abort_reason.is_empty() {
        task.insert(
            "_abort_reason".to_owned(),
            Value::String(abort_reason.to_owned()),
        );
        if !abort_detail.is_empty() {
            task.insert(
                "_abortReasonDetail".to_owned(),
                Value::String(abort_detail.to_owned()),
            );
        }
    }
    Value::Object(task)
}

pub fn classify_record_event_error(p: &Value) -> Value {
    let code = req_str(p, "code");
    let message = req_str(p, "message");
    let message_attr = req_str(p, "message_attr");
    let terminal = opt_bool(p, "terminal", false);
    let event_kind = req_str(p, "event_kind");
    let has_event_in_payload = opt_bool(p, "has_event_in_payload", false);
    let has_refused_snapshot = opt_bool(p, "has_refused_snapshot", false);
    let allow_rebase = opt_bool(p, "allow_rebase", true);
    let has_task_event = opt_bool(p, "has_task_event", false);
    let slim = opt_bool(p, "slim", false);
    let background_receipt = opt_bool(p, "background_receipt", false);
    let effect_intent = opt_bool(p, "effect_intent", false);
    let is_batch_item = opt_bool(p, "is_batch_item", false);
    let is_barrier = opt_bool(p, "is_barrier", false);

    let frame_overflow = projection::is_frame_overflow_error(code, message);
    let settleable_budget = projection::is_settleable_budget_refusal(code, message_attr);
    let loggable =
        projection::refused_frame_is_loggable(code, message_attr, has_task_event, is_barrier);

    let reason_src = if message_attr.is_empty() {
        code
    } else {
        message_attr
    };
    let short_reason: String = reason_src
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();

    let can_shed_debug = !terminal
        && DEBUG_EVIDENCE_EVENTS.contains(&event_kind)
        && code == "database_protocol_error"
        && !frame_overflow
        && (has_event_in_payload || has_refused_snapshot);

    let action = if can_shed_debug {
        "shed_debug"
    } else if code == "turn_projection_stale" {
        if allow_rebase {
            "rebase"
        } else {
            "raise_rebase"
        }
    } else if code == "database_integrity" {
        "integrity_abort"
    } else if loggable {
        "log_refused"
    } else if (frame_overflow || (terminal && settleable_budget))
        && has_task_event
        && !slim
        && !background_receipt
        && !effect_intent
        && !is_batch_item
    {
        "slim_retry"
    } else {
        "reraise"
    };

    json!({
        "action": action,
        "short_reason": short_reason,
        "frame_overflow": frame_overflow,
        "settleable_budget": settleable_budget,
        "loggable": loggable,
    })
}

pub fn plan_post_record_event(p: &Value) -> Result<Value, RpcError> {
    let applied = opt_bool(p, "applied", false);
    let preceding_len = p.get("preceding_len").and_then(Value::as_i64).unwrap_or(0);
    let batch_count = p.get("batch_count").and_then(non_bool_i64);
    if applied && preceding_len > 0 && batch_count != Some(preceding_len + 1) {
        return Err(RpcError::storage_protocol(
            "Storage did not confirm the complete progress event batch",
        ));
    }
    let terminal = opt_bool(p, "terminal", false);
    let slim = opt_bool(p, "slim", false);
    let is_progress = opt_bool(p, "is_progress", false);
    let has_task_event = opt_bool(p, "has_task_event", false);
    let result_has_task_event = opt_bool(p, "result_has_task_event", false);
    let applied_revision = p.get("projection_revision").and_then(non_bool_nonneg_i64);

    let state_action = if applied && !terminal {
        if applied_revision.is_some() {
            "remember"
        } else {
            "clear"
        }
    } else if applied {
        "clear"
    } else {
        "check_stale"
    };
    let outcome = if applied && has_task_event && result_has_task_event {
        Value::String("carried".to_owned())
    } else {
        Value::Bool(applied)
    };
    Ok(json!({
        "state_action": state_action,
        "applied_revision": applied_revision,
        "stamp_delta": applied && is_progress,
        "stamp_structural": applied && !slim && !terminal,
        "clear_oversize": applied && (terminal || !slim),
        "clear_throttles": terminal,
        "outcome": outcome,
    }))
}

pub fn build_background_command_ack(receipt: &Value) -> Value {
    let block_id = receipt
        .get("blockId")
        .cloned()
        .unwrap_or(Value::Null);
    let mut deliveries = Vec::new();
    if let Some(previews) = receipt.get("previews").and_then(Value::as_array) {
        for prev in previews {
            if let Some(obj) = prev.as_object() {
                if let Some(qid) = obj.get("queueId") {
                    deliveries.push(json!({
                        "queue_id": qid,
                        "command_id": obj.get("commandId").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    json!({
        "block_id": block_id,
        "deliveries": deliveries,
    })
}

pub fn validate_batch_entries(p: &Value) -> Result<Value, RpcError> {
    let entries = p
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut previous: i64 = -1;
    for entry in &entries {
        if entry
            .get("is_barrier")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let kind = entry
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("projection");
            return Err(RpcError::value(format!(
                "{kind} events keep their own Turn transaction"
            )));
        }
        if let Some(seqs) = entry.get("sequences").and_then(Value::as_array) {
            for seq_val in seqs {
                let seq = non_bool_i64(seq_val).ok_or_else(|| {
                    RpcError::value("Batched task event sequences must strictly ascend")
                })?;
                if seq <= previous {
                    return Err(RpcError::value(
                        "Batched task event sequences must strictly ascend",
                    ));
                }
                previous = seq;
            }
        }
    }
    Ok(Value::Bool(true))
}

pub fn classify_context_read_error(code: &str, message: &str) -> bool {
    matches!(code, "unknown_operation" | "operation_not_implemented")
        || (code == "database_internal" && message == "unknown_operation")
}

pub fn prepare_raw_context_messages(rows: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut proj = row
            .get("projection")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let actor = row.get("actor").and_then(Value::as_str).unwrap_or("");
        let role = if INPUT_ACTORS.contains(&actor) {
            "user"
        } else {
            "assistant"
        };
        proj.insert("role".to_owned(), Value::String(role.to_owned()));
        if let Some(tid) = row.get("turnId") {
            proj.insert("_turnId".to_owned(), tid.clone());
        }
        proj.insert(
            "_turnKind".to_owned(),
            row.get("kind").cloned().unwrap_or(Value::Null),
        );
        proj.insert(
            "_turnStatus".to_owned(),
            row.get("status").cloned().unwrap_or(Value::Null),
        );
        out.push(Value::Object(proj));
    }
    out
}

pub fn plan_recover_step(p: &Value) -> Result<Value, RpcError> {
    let result = p.get("result").unwrap_or(&Value::Null);
    let prev_remaining = p.get("previous_remaining").and_then(Value::as_i64);
    if let Some(obj) = result.as_object() {
        let progress = obj.get("recovered").and_then(Value::as_i64).unwrap_or(0);
        let remaining = obj.get("remaining").and_then(Value::as_i64).unwrap_or(0);
        if remaining <= 0 {
            return Ok(json!({
                "done": true,
                "recovered_delta": progress,
                "next_remaining": 0,
            }));
        }
        if progress <= 0 || prev_remaining.is_some_and(|pr| remaining >= pr) {
            return Err(RpcError::storage_conflict(
                "database_busy",
                "Turn recovery made no durable progress; retry the remaining attempts",
            ));
        }
        Ok(json!({
            "done": false,
            "recovered_delta": progress,
            "next_remaining": remaining,
        }))
    } else {
        let delta = result.as_i64().unwrap_or(0);
        Ok(json!({
            "done": true,
            "recovered_delta": delta,
            "next_remaining": 0,
        }))
    }
}

pub fn validate_cleanup_count(result: &Value) -> Result<i64, RpcError> {
    let count_val = match result {
        Value::Object(m) => m.get("deletedAttempts").unwrap_or(&Value::Null),
        other => other,
    };
    non_bool_nonneg_i64(count_val)
        .ok_or_else(|| RpcError::storage_protocol("Invalid Attempt cleanup count"))
}

pub fn compute_retry_backoff(p: &Value) -> Value {
    let kind = req_str(p, "kind");
    let retry_after_ms = p
        .get("retry_after_ms")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .max(0.0);
    if kind == "claim" {
        let attempt_no = p.get("attempt_no").and_then(Value::as_u64).unwrap_or(0);
        let exp = 0.05 * (2f64.powi(attempt_no as i32));
        let delay = (retry_after_ms / 1000.0).max(exp).min(0.5);
        json!({ "delay": delay, "warn": true })
    } else {
        let failures = p.get("failures").and_then(Value::as_u64).unwrap_or(1);
        let shift = failures.saturating_sub(1).min(7) as i32;
        let exp = 0.25 * (2f64.powi(shift));
        let delay = (retry_after_ms / 1000.0).max(exp).min(30.0);
        let warn = failures > 0 && (failures & (failures - 1)) == 0;
        json!({ "delay": delay, "warn": warn })
    }
}

pub fn is_terminal_event_kind(kind: &str) -> bool {
    TERMINAL_EVENTS.contains(&kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_turn_pair_validates_and_builds() {
        let err = prepare_create_turn_pair(&json!({
            "command_id": "",
            "output_actor": "assistant",
            "input_actor": "human",
        }))
        .unwrap_err();
        assert_eq!(err.kind, "bad_request");
        assert_eq!(err.field.as_deref(), Some("commandId"));

        let err2 = prepare_create_turn_pair(&json!({
            "command_id": "c1",
            "output_actor": "human",
            "input_actor": "human",
        }))
        .unwrap_err();
        assert_eq!(err2.field.as_deref(), Some("actor"));

        let ok = prepare_create_turn_pair(&json!({
            "conversation_id": "conv-1",
            "user_id": 7,
            "command_id": "c1",
            "input_projection": {"content": "hi"},
            "output_actor": "assistant",
            "input_actor": "human",
            "parent_turn_id": "t0",
            "expected_parent_projection_revision": 2,
        }))
        .unwrap();
        assert_eq!(ok["lane_id"], "main");
        assert_eq!(ok["input_presentation_id"], "c1:input");
        assert_eq!(ok["output_presentation_id"], "c1:output");
        assert_eq!(ok["expected_parent_projection_revision"], 2);
    }

    #[test]
    fn update_projection_hashes_canonical_sorted_json() {
        let res = prepare_update_projection(&json!({
            "conversation_id": "c",
            "user_id": 1,
            "turn_id": "t1",
            "projection": {},
            "expected_projection_revision": 3,
            "preserve_activity": true,
            "background_retirement": {"b": 2, "a": 1},
        }));
        let expected_hash = sha256_hex(b"{\"a\":1,\"b\":2}");
        assert_eq!(
            res["command_id"],
            format!("turn-projection:t1:3:retire:{}", &expected_hash[..16])
        );
    }

    #[test]
    fn classify_storage_errors_exact() {
        let r = classify_lifecycle_storage_error("commit_steer", "database_conflict", true);
        assert_eq!(r["conflict_code"], "command_reused");
        let r2 = classify_lifecycle_storage_error("create_attempt", "turn_later_turns_changed", false);
        assert_eq!(r2["action"], "later_turns_refused");
        assert_eq!(r2["conflict_code"], "later_turns_changed");
    }

    #[test]
    fn plan_lane_page_handles_stale_and_cursor() {
        let stale = plan_lane_page(&json!({
            "page": {"stale": true, "syncSequence": 5},
            "sync_sequence": 2,
        }))
        .unwrap();
        assert_eq!(stale["action"], "retry_stale");
        assert_eq!(stale["sync_sequence"], 5);

        let bad_cursor = plan_lane_page(&json!({
            "page": {"turns": [{"turnId": "t1"}], "attempts": [], "hasMore": true, "nextBeforeOrdinal": 10},
            "sync_sequence": 0,
            "before_ordinal": 10,
        }))
        .unwrap_err();
        assert_eq!(bad_cursor.kind, "storage_protocol");
    }

    #[test]
    fn plan_abort_and_batch_and_recover() {
        let ab = plan_abort_attempt(&json!({
            "attempt_id": "a1",
            "row": {"status": "completed", "settledAt": 2500, "conversationId": "c1"},
        }));
        assert_eq!(ab["mode"], "already_terminal");
        assert_eq!(ab["ended_at"], 2.5);

        let b_err = validate_batch_entries(&json!({
            "entries": [
                {"is_barrier": false, "kind": "delta", "sequences": [1, 2]},
                {"is_barrier": false, "kind": "delta", "sequences": [2]},
            ]
        }))
        .unwrap_err();
        assert_eq!(b_err.kind, "value_error");

        let rec = plan_recover_step(&json!({
            "result": {"recovered": 3, "remaining": 2},
            "previous_remaining": 5,
        }))
        .unwrap();
        assert_eq!(rec["done"], false);
        assert_eq!(rec["next_remaining"], 2);
    }

    #[test]
    fn classify_record_event_error_branches() {
        let shed = classify_record_event_error(&json!({
            "code": "database_protocol_error",
            "message": "bad payload",
            "message_attr": "bad   payload",
            "terminal": false,
            "event_kind": "messages_snapshot",
            "has_event_in_payload": true,
        }));
        assert_eq!(shed["action"], "shed_debug");
        assert_eq!(shed["short_reason"], "bad payload");

        let slim = classify_record_event_error(&json!({
            "code": "storage_payload_too_large",
            "message": "frame exceeds the size limit",
            "message_attr": "frame exceeds the size limit",
            "terminal": false,
            "event_kind": "tool_result",
            "has_task_event": true,
            "slim": false,
        }));
        assert_eq!(slim["action"], "slim_retry");
    }
}
