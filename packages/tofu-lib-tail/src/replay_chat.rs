//! Cluster 2: `task_replay`, `conv_config`, `chat`, `proof`, `response_surfaces`.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{TailError, TailResult};
use crate::pycompat::{
    chars_prefix, get_bool, opt_arr, opt_bool, opt_obj, opt_str, py_json_dumps, py_str,
    py_str_repr, py_strip, py_truthy, strict_int,
};

#[derive(Default)]
pub struct State {}

pub const OP_NAMES: &[&str] = &[
    // task_replay (25 ops)
    "task_replay.attempt_evidence_reference",
    "task_replay.project_request_inspector_event",
    "task_replay.usage_transient_keys",
    "task_replay.trim_tool_round_drop_keys",
    "task_replay.string_payload_chars",
    "task_replay.swarm_stub_snapshot",
    "task_replay.elide_string_field",
    "task_replay.elide_results_payloads",
    "task_replay.elide_tool_round",
    "task_replay.project_message_for_window",
    "task_replay.safe_replay_cursor",
    "task_replay.request_contract",
    "task_replay.page_frames_sequences",
    "task_replay.page_payload",
    "task_replay.project_bounded_replay_payload",
    "task_replay.compute_replay_window",
    "task_replay.event_base_cursor",
    "task_replay.task_memory_window",
    "task_replay.public_task_view_plan",
    "task_replay.sse_last_event_id_to_cursor",
    "task_replay.sse_resume_serviceable",
    "task_replay.http_status",
    "task_replay.terminal_event_type",
    "task_replay.contract",
    "task_replay.cursor_schema",
    "task_replay.event_schema",
    "task_replay.response_schema",
    // conv_config (8 ops)
    "conv_config.canonicalise_model_id",
    "conv_config.extract_legacy_thinking_depth",
    "conv_config.parse_active_flow",
    "conv_config.resolve_translate_target",
    "conv_config.target_lang_code",
    "conv_config.resolve_auto_translate",
    "conv_config.resolve_config",
    "conv_config.resolve_settings",
    // chat (10 ops)
    "chat.extract_conv_ref_requests",
    "chat.extract_db_meta",
    "chat.running_checkpoint_verdict",
    "chat.should_translate_source_lang",
    "chat.extract_translate_model",
    "chat.stamp_input_translation",
    "chat.needs_projection_translation",
    "chat.sanitize_video_attachments",
    "chat.build_user_msg",
    "chat.summarize_continue_checkpoint",
    // proof (12 ops)
    "proof.canonical_json",
    "proof.sha256_digest",
    "proof.bundle_id",
    "proof.limit",
    "proof.validate_bundle",
    "proof.validate_owner",
    "proof.file_receipt_fact",
    "proof.round_projection",
    "proof.extract_request_rounds",
    "proof.assemble_bundle",
    "proof.verify_structural",
    "proof.verify_finalize",
    // response_surfaces (9 ops)
    "response_surfaces.validate_semantics",
    "response_surfaces.validate_scope_shape",
    "response_surfaces.build_resource_snapshot",
    "response_surfaces.filter_native_providers",
    "response_surfaces.validate_read_resources_args",
    "response_surfaces.mcp_filter_tools",
    "response_surfaces.mcp_extract_providers",
    "response_surfaces.mcp_select_tool",
    "response_surfaces.mcp_validate_catalog_result",
];

pub fn dispatch(_state: &mut State, op: &str, payload: &Value) -> Option<TailResult<Value>> {
    let result = match op {
        // task_replay
        "task_replay.attempt_evidence_reference" => op_attempt_evidence_reference(payload),
        "task_replay.project_request_inspector_event" => {
            op_project_request_inspector_event(payload)
        }
        "task_replay.usage_transient_keys" => op_usage_transient_keys(payload),
        "task_replay.trim_tool_round_drop_keys" => op_trim_tool_round_drop_keys(payload),
        "task_replay.string_payload_chars" => op_string_payload_chars(payload),
        "task_replay.swarm_stub_snapshot" => op_swarm_stub_snapshot(payload),
        "task_replay.elide_string_field" => op_elide_string_field(payload),
        "task_replay.elide_results_payloads" => op_elide_results_payloads(payload),
        "task_replay.elide_tool_round" => op_elide_tool_round(payload),
        "task_replay.project_message_for_window" => op_project_message_for_window(payload),
        "task_replay.safe_replay_cursor" => op_safe_replay_cursor(payload),
        "task_replay.request_contract" => Ok(task_replay_request_contract_val()),
        "task_replay.page_frames_sequences" => op_page_frames_sequences(payload),
        "task_replay.page_payload" => op_page_payload(payload),
        "task_replay.project_bounded_replay_payload" => op_project_bounded_replay_payload(payload),
        "task_replay.compute_replay_window" => op_compute_replay_window(payload),
        "task_replay.event_base_cursor" => op_event_base_cursor(payload),
        "task_replay.task_memory_window" => op_task_memory_window(payload),
        "task_replay.public_task_view_plan" => op_public_task_view_plan(payload),
        "task_replay.sse_last_event_id_to_cursor" => op_sse_last_event_id_to_cursor(payload),
        "task_replay.sse_resume_serviceable" => op_sse_resume_serviceable(payload),
        "task_replay.http_status" => op_http_status(payload),
        "task_replay.terminal_event_type" => op_terminal_event_type(payload),
        "task_replay.contract" => Ok(task_replay_contract_val()),
        "task_replay.cursor_schema" => Ok(task_replay_cursor_schema_val()),
        "task_replay.event_schema" => op_event_schema(payload),
        "task_replay.response_schema" => op_response_schema(payload),
        // conv_config
        "conv_config.canonicalise_model_id" => op_canonicalise_model_id(payload),
        "conv_config.extract_legacy_thinking_depth" => op_extract_legacy_thinking_depth(payload),
        "conv_config.parse_active_flow" => op_parse_active_flow(payload),
        "conv_config.resolve_translate_target" => op_resolve_translate_target(payload),
        "conv_config.target_lang_code" => op_target_lang_code(payload),
        "conv_config.resolve_auto_translate" => op_resolve_auto_translate(payload),
        "conv_config.resolve_config" => op_resolve_config(payload),
        "conv_config.resolve_settings" => op_resolve_settings(payload),
        // chat
        "chat.extract_conv_ref_requests" => op_extract_conv_ref_requests(payload),
        "chat.extract_db_meta" => op_extract_db_meta(payload),
        "chat.running_checkpoint_verdict" => op_running_checkpoint_verdict(payload),
        "chat.should_translate_source_lang" => op_should_translate_source_lang(payload),
        "chat.extract_translate_model" => op_extract_translate_model(payload),
        "chat.stamp_input_translation" => op_stamp_input_translation(payload),
        "chat.needs_projection_translation" => op_needs_projection_translation(payload),
        "chat.sanitize_video_attachments" => op_sanitize_video_attachments(payload),
        "chat.build_user_msg" => op_build_user_msg(payload),
        "chat.summarize_continue_checkpoint" => op_summarize_continue_checkpoint(payload),
        // proof
        "proof.canonical_json" => op_proof_canonical_json(payload),
        "proof.sha256_digest" => op_proof_sha256_digest(payload),
        "proof.bundle_id" => op_proof_bundle_id(payload),
        "proof.limit" => op_proof_limit(payload),
        "proof.validate_bundle" => op_proof_validate_bundle(payload),
        "proof.validate_owner" => op_proof_validate_owner(payload),
        "proof.file_receipt_fact" => op_proof_file_receipt_fact(payload),
        "proof.round_projection" => op_proof_round_projection(payload),
        "proof.extract_request_rounds" => op_proof_extract_request_rounds(payload),
        "proof.assemble_bundle" => op_proof_assemble_bundle(payload),
        "proof.verify_structural" => op_proof_verify_structural(payload),
        "proof.verify_finalize" => op_proof_verify_finalize(payload),
        // response_surfaces
        "response_surfaces.validate_semantics" => op_rs_validate_semantics(payload),
        "response_surfaces.validate_scope_shape" => op_rs_validate_scope_shape(payload),
        "response_surfaces.build_resource_snapshot" => op_rs_build_resource_snapshot(payload),
        "response_surfaces.filter_native_providers" => op_rs_filter_native_providers(payload),
        "response_surfaces.validate_read_resources_args" => {
            op_rs_validate_read_resources_args(payload)
        }
        "response_surfaces.mcp_filter_tools" => op_rs_mcp_filter_tools(payload),
        "response_surfaces.mcp_extract_providers" => op_rs_mcp_extract_providers(payload),
        "response_surfaces.mcp_select_tool" => op_rs_mcp_select_tool(payload),
        "response_surfaces.mcp_validate_catalog_result" => {
            op_rs_mcp_validate_catalog_result(payload)
        }
        _ => return None,
    };
    Some(result)
}

// ═════════════════════════════════════════════════════════════════════════════
//  Shared Python-compatible value helpers
// ═════════════════════════════════════════════════════════════════════════════

/// Python `int(value)` on a JSON value (truncates finite floats, parses base-10 strings, maps bool).
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                let t = f.trunc();
                if t >= i64::MIN as f64 && t <= i64::MAX as f64 {
                    Some(t as i64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => py_strip(s).parse::<i64>().ok(),
        _ => None,
    }
}

/// Python `max(0, int(value or 0))` catching `(TypeError, ValueError, OverflowError)`.
fn safe_replay_cursor_val(value: Option<&Value>) -> i64 {
    let Some(v) = value else {
        return 0;
    };
    if !py_truthy(v) {
        return 0;
    }
    py_int(v).unwrap_or(0).max(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn sha256_json_digest(value: &Value) -> String {
    let canonical = py_json_dumps(value, true, false, true);
    format!("sha256:{}", sha256_hex(canonical.as_bytes()))
}

// ═════════════════════════════════════════════════════════════════════════════
//  Domain 1: task_replay
// ═════════════════════════════════════════════════════════════════════════════

const DEFAULT_SNAPSHOT_FIELDS: &[&str] = &[
    "type",
    "roundNum",
    "kind",
    "turn",
    "model",
    "params",
    "label",
    "agentId",
    "agentRole",
    "degraded",
    "degradedReason",
    "messageCount",
    "toolsCount",
    "prefixLen",
];

const USAGE_TRANSIENT_KEYS: &[&str] = &["_wire_fp", "_wire_static", "_wire_routing"];
const WINDOW_HEAVY_FIELDS: &[&str] = &[
    "segments",
    "toolRounds",
    "_continueToolRounds",
    "toolSummary",
];
const API_ROUND_FIELDS: &[&str] = &["apiRounds", "_continueApiRounds"];
const TRANSIENT_OUTPUT_FIELDS: &[&str] = &[
    "_partialOutput",
    "_partialOutputTotalChars",
    "_partialOutputTruncated",
];
const ELIDED_PAYLOAD_MIN_CHARS: usize = 4096;
const TOOL_RESULT_CONTRACT_VERSION: &str = "tofu.tool-result/v2";

const TASK_REPLAY_FORMAT: &str = "tofu.task-replay/v1";
const TASK_REPLAY_NOT_FOUND: &str = "not_found";
const TASK_REPLAY_EVENT_TYPE_FIELD: &str = "type";
const TASK_REPLAY_EVENT_SEQUENCE_FIELD: &str = "seq";
const TASK_REPLAY_EVENTS_FIELD: &str = "events";
const TASK_REPLAY_UNKNOWN_EVENT_TYPES: &str = "allow";
const TASK_REPLAY_TERMINAL_EVENT_TYPES: &[&str] = &["done", "error", "aborted"];
const TASK_REPLAY_TERMINAL_STATUSES: &[&str] = &["done", "error", "aborted", "interrupted"];
const TASK_REPLAY_STATUS_FIELD: &str = "status";
const TASK_REPLAY_NEXT_CURSOR_FIELD: &str = "next_cursor";
const TASK_REPLAY_TERMINAL_FIELD: &str = "done";
const TASK_REPLAY_CAUGHT_UP_FIELD: &str = "caught_up";
const TASK_REPLAY_CURSOR_FIELD: &str = "cursor";
const TASK_REPLAY_CURSOR_REQUESTED_FIELD: &str = "requested";
const TASK_REPLAY_CURSOR_NEXT_FIELD: &str = "next";
const TASK_REPLAY_CURSOR_RESET_FIELD: &str = "reset";
const TASK_REPLAY_QUERY_FIELD: &str = "cursor";
const TASK_REPLAY_HTTP_PAGE_MAX_EVENTS: i64 = 128;
const TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES: i64 = 1024 * 1024;
const TASK_REPLAY_PAGE_FIELDS: &[&str] = &[
    "format",
    "ok",
    TASK_REPLAY_EVENTS_FIELD,
    TASK_REPLAY_NEXT_CURSOR_FIELD,
    TASK_REPLAY_STATUS_FIELD,
    TASK_REPLAY_TERMINAL_FIELD,
    TASK_REPLAY_CURSOR_FIELD,
];

fn op_attempt_evidence_reference(payload: &Value) -> TailResult<Value> {
    let reference = if let Some(r) = payload.get("ref") {
        r
    } else if let Some(body) = payload.get("body").and_then(Value::as_object) {
        body.get("eventRef").unwrap_or(&Value::Null)
    } else {
        &Value::Null
    };
    let Some(ref_obj) = reference.as_object() else {
        return Ok(Value::Null);
    };
    let Some(task_id) = ref_obj.get("taskId").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    if task_id.is_empty() {
        return Ok(Value::Null);
    }
    let Some(seq) = ref_obj.get("sequence").and_then(strict_int) else {
        return Ok(Value::Null);
    };
    if seq < 0 {
        return Ok(Value::Null);
    }
    Ok(json!([task_id, seq]))
}

fn op_project_request_inspector_event(payload: &Value) -> TailResult<Value> {
    let Some(event) = payload.get("event").and_then(Value::as_object) else {
        return Ok(json!({"projected": false, "event": Value::Null}));
    };
    if event.get("type").and_then(Value::as_str) != Some("messages_snapshot")
        || !event.contains_key("prefixLen")
        || event.get("messageCount").and_then(strict_int).is_none()
        || event.get("toolsCount").and_then(strict_int).is_none()
    {
        return Ok(json!({"projected": false, "event": Value::Null}));
    }
    let empty_vec = Vec::new();
    let messages: &[Value] = match event.get("newMessages") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => &empty_vec,
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return Ok(json!({"projected": false, "event": Value::Null})),
    };

    let snapshot_fields: Vec<&str> = match opt_arr(payload, "snapshot_fields") {
        Some(arr) => arr.iter().filter_map(Value::as_str).collect(),
        None => DEFAULT_SNAPSHOT_FIELDS.to_vec(),
    };

    let mut tail = Vec::new();
    for message in messages {
        let Some(msg_obj) = message.as_object() else {
            continue;
        };
        let calls: &[Value] = match msg_obj.get("tool_calls") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => &empty_vec,
            Some(Value::Array(arr)) => arr.as_slice(),
            _ => return Ok(json!({"projected": false, "event": Value::Null})),
        };
        let mut names = Vec::new();
        for call in calls {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let name = match call_obj.get("function").and_then(Value::as_object) {
                Some(func) => func.get("name").cloned().unwrap_or(Value::Null),
                None => call_obj.get("name").cloned().unwrap_or(Value::Null),
            };
            names.push(json!({"name": name}));
        }
        let blocks: Vec<Value> = match msg_obj.get("content").and_then(Value::as_array) {
            Some(content_arr) => content_arr
                .iter()
                .filter_map(|block| {
                    let b = block.as_object()?;
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        Some(json!({
                            "type": "tool_use",
                            "name": b.get("name").cloned().unwrap_or(Value::Null),
                        }))
                    } else {
                        None
                    }
                })
                .collect(),
            None => Vec::new(),
        };
        if !names.is_empty() || !blocks.is_empty() {
            tail.push(json!({"tool_calls": names, "content": blocks}));
        }
    }

    let mut projected = Map::new();
    for key in snapshot_fields {
        if let Some(val) = event.get(key) {
            projected.insert(key.to_owned(), val.clone());
        }
    }
    projected.insert("newMessages".to_owned(), Value::Array(tail));
    Ok(json!({"projected": true, "event": Value::Object(projected)}))
}

fn is_usage_transient_key(key: &str) -> bool {
    USAGE_TRANSIENT_KEYS.contains(&key) || key.starts_with("_wire_")
}

fn op_usage_transient_keys(payload: &Value) -> TailResult<Value> {
    let keys = opt_arr(payload, "keys").unwrap_or(&[]);
    let drop_keys: Vec<Value> = keys
        .iter()
        .filter_map(Value::as_str)
        .filter(|k| is_usage_transient_key(k))
        .map(|k| Value::String(k.to_owned()))
        .collect();
    Ok(Value::Array(drop_keys))
}

fn op_trim_tool_round_drop_keys(payload: &Value) -> TailResult<Value> {
    let status = payload.get("status").and_then(Value::as_str);
    let keys = opt_arr(payload, "keys").unwrap_or(&[]);
    let is_done = status == Some("done");
    let drop_keys: Vec<Value> = keys
        .iter()
        .filter_map(Value::as_str)
        .filter(|k| {
            *k == "_toolResultPublicationClosed" || (is_done && TRANSIENT_OUTPUT_FIELDS.contains(k))
        })
        .map(|k| Value::String(k.to_owned()))
        .collect();
    Ok(Value::Array(drop_keys))
}

fn string_payload_chars(value: &Value) -> u64 {
    match value {
        Value::String(s) => s.chars().count() as u64,
        Value::Object(map) => map.values().map(string_payload_chars).sum(),
        Value::Array(arr) => arr.iter().map(string_payload_chars).sum(),
        _ => 0,
    }
}

fn op_string_payload_chars(payload: &Value) -> TailResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    Ok(json!(string_payload_chars(value)))
}

fn sparse_result_items_local(value: &Value) -> Option<&[Value]> {
    let obj = value.as_object()?;
    let items = obj.get("items")?.as_array()?;
    match obj.get("contractVersion") {
        Some(Value::String(s)) if s == TOOL_RESULT_CONTRACT_VERSION => Some(items.as_slice()),
        None | Some(Value::Null) if obj.get("summary").is_some_and(Value::is_string) => {
            Some(items.as_slice())
        }
        _ => None,
    }
}

fn swarm_stub_from_handle_value(handle: &Value) -> Option<Value> {
    let unwrapped: &Value = if let Some(items) = sparse_result_items_local(handle) {
        if items.is_empty() {
            handle
        } else {
            items
                .iter()
                .find(|entry| {
                    entry.as_object().is_some_and(|m| {
                        m.get("agent_id").is_some_and(py_truthy)
                            || ["agents", "completed", "results"]
                                .iter()
                                .any(|k| m.get(*k).is_some_and(Value::is_array))
                    })
                })
                .unwrap_or_else(|| {
                    if items[0].is_object() {
                        &items[0]
                    } else {
                        handle
                    }
                })
        }
    } else {
        handle
    };

    let agents = unwrapped.as_object()?.get("agents")?.as_array()?;
    let mut stubs = Vec::new();
    for entry in agents {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let id = match obj.get("id") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::String(String::new()),
        };
        let role = match obj.get("role") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::String("agent".to_owned()),
        };
        let objective = match obj.get("objective") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::String(String::new()),
        };
        stubs.push(json!({
            "id": id,
            "role": role,
            "objective": objective,
            "status": "unknown",
        }));
    }
    if stubs.is_empty() {
        return None;
    }
    let count = stubs.len();
    Some(json!({
        "agents": stubs,
        "settled": false,
        "agentCount": count,
        "doneCount": 0,
        "version": 0,
        "recoveredFromHandle": true,
    }))
}

fn op_swarm_stub_snapshot(payload: &Value) -> TailResult<Value> {
    if payload.get("tool_name").and_then(Value::as_str) != Some("spawn_agents") {
        return Ok(json!({"needs_observation": false, "snapshot": Value::Null}));
    }
    if get_bool(payload, "has_existing_agents", false) {
        return Ok(json!({"needs_observation": false, "snapshot": Value::Null}));
    }
    if let Some(parsed) = payload.get("parsed_handle") {
        if !parsed.is_null() {
            let snap = swarm_stub_from_handle_value(parsed).unwrap_or(Value::Null);
            return Ok(json!({"needs_observation": false, "snapshot": snap}));
        }
    }
    let Some(raw) = payload.get("raw_content").and_then(Value::as_str) else {
        return Ok(json!({"needs_observation": false, "snapshot": Value::Null}));
    };
    if raw.is_empty() {
        return Ok(json!({"needs_observation": false, "snapshot": Value::Null}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(handle) => {
            let snap = swarm_stub_from_handle_value(&handle).unwrap_or(Value::Null);
            Ok(json!({"needs_observation": false, "snapshot": snap}))
        }
        Err(_) => Ok(json!({"needs_observation": true, "snapshot": Value::Null})),
    }
}

fn elided_payload_stub(original_chars: usize) -> String {
    format!(
        "[payload elided from the durable projection so the turn frame \
         stays writable — originalChars={original_chars}. The complete \
         output was delivered to the model live; consult task logs or \
         re-run the tool for the full payload.]"
    )
}

fn elide_string_field(container: &mut Map<String, Value>, field: &str) -> i64 {
    let Some(Value::String(s)) = container.get(field) else {
        return 0;
    };
    let orig_chars = s.chars().count();
    if orig_chars < ELIDED_PAYLOAD_MIN_CHARS {
        return 0;
    }
    let stub = elided_payload_stub(orig_chars);
    let stub_chars = stub.chars().count();
    container.insert(field.to_owned(), Value::String(stub));
    (orig_chars as i64) - (stub_chars as i64)
}

fn elide_results_payloads(round_obj: &mut Map<String, Value>) -> i64 {
    let Some(Value::Array(results)) = round_obj.get_mut("results") else {
        return 0;
    };
    let mut reclaimed: i64 = 0;
    for result in results.iter_mut() {
        let Some(res_obj) = result.as_object_mut() else {
            continue;
        };
        let keys: Vec<String> = res_obj.keys().cloned().collect();
        for key in keys {
            if let Some(Value::String(s)) = res_obj.get(&key) {
                let orig_chars = s.chars().count();
                if orig_chars >= ELIDED_PAYLOAD_MIN_CHARS {
                    let stub = elided_payload_stub(orig_chars);
                    let stub_chars = stub.chars().count();
                    res_obj.insert(key, Value::String(stub));
                    reclaimed += (orig_chars as i64) - (stub_chars as i64);
                }
            }
        }
    }
    reclaimed
}

fn op_elide_string_field(payload: &Value) -> TailResult<Value> {
    let Some(Value::String(s)) = payload.get("value") else {
        return Ok(json!({"changed": false, "value": Value::Null, "reclaimed": 0}));
    };
    let orig_chars = s.chars().count();
    if orig_chars < ELIDED_PAYLOAD_MIN_CHARS {
        return Ok(json!({"changed": false, "value": Value::Null, "reclaimed": 0}));
    }
    let stub = elided_payload_stub(orig_chars);
    let reclaimed = (orig_chars as i64) - (stub.chars().count() as i64);
    Ok(json!({"changed": true, "value": stub, "reclaimed": reclaimed}))
}

fn op_elide_results_payloads(payload: &Value) -> TailResult<Value> {
    let Some(Value::Array(results)) = payload.get("results") else {
        return Ok(json!({"changed": false, "results": Value::Null, "reclaimed": 0}));
    };
    let mut wrapper = Map::new();
    wrapper.insert("results".to_owned(), Value::Array(results.clone()));
    let reclaimed = elide_results_payloads(&mut wrapper);
    let updated = wrapper.remove("results").unwrap_or(Value::Null);
    Ok(json!({"changed": reclaimed > 0, "results": updated, "reclaimed": reclaimed}))
}

fn op_elide_tool_round(payload: &Value) -> TailResult<Value> {
    let Some(item_obj) = opt_obj(payload, "item") else {
        return Ok(json!({"clone": Value::Null, "reclaimed": 0, "stub_chars": 0}));
    };
    let mut clone = item_obj.clone();
    let mut reclaimed = elide_string_field(&mut clone, "toolContent");
    reclaimed += elide_results_payloads(&mut clone);
    if reclaimed <= 0 {
        return Ok(json!({"clone": Value::Null, "reclaimed": reclaimed, "stub_chars": 0}));
    }
    let mut stub_chars: u64 = 0;
    if let Some(stub_snap) = payload.get("stub_snapshot") {
        if !stub_snap.is_null() {
            stub_chars = string_payload_chars(stub_snap);
            clone.insert("_swarmSnapshot".to_owned(), stub_snap.clone());
        }
    }
    clone.insert("_persistCompacted".to_owned(), Value::Bool(true));
    Ok(json!({
        "clone": Value::Object(clone),
        "reclaimed": reclaimed,
        "stub_chars": stub_chars,
    }))
}

fn sanitize_usage_map(usage: &Map<String, Value>) -> Option<Map<String, Value>> {
    if !usage.keys().any(|k| is_usage_transient_key(k)) {
        return None;
    }
    let cleaned: Map<String, Value> = usage
        .iter()
        .filter(|(k, _)| !is_usage_transient_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some(cleaned)
}

fn sanitize_api_rounds_list(rounds: &[Value]) -> Option<Vec<Value>> {
    let mut changed = false;
    let mut out = Vec::with_capacity(rounds.len());
    for item in rounds {
        if let Some(obj) = item.as_object() {
            if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                if let Some(clean_usage) = sanitize_usage_map(usage) {
                    let mut cloned = obj.clone();
                    cloned.insert("usage".to_owned(), Value::Object(clean_usage));
                    out.push(Value::Object(cloned));
                    changed = true;
                    continue;
                }
            }
        }
        out.push(item.clone());
    }
    if changed {
        Some(out)
    } else {
        None
    }
}

fn op_project_message_for_window(payload: &Value) -> TailResult<Value> {
    let Some(msg) = opt_obj(payload, "message") else {
        return Ok(json!({"changed": false, "message": Value::Null}));
    };
    let strips_heavy = WINDOW_HEAVY_FIELDS.iter().any(|k| msg.contains_key(*k));
    let mut projected: Option<Map<String, Value>> = if strips_heavy {
        Some(
            msg.iter()
                .filter(|(k, _)| !WINDOW_HEAVY_FIELDS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    } else {
        None
    };

    if let Some(usage) = msg.get("usage").and_then(Value::as_object) {
        if let Some(clean_usage) = sanitize_usage_map(usage) {
            projected
                .get_or_insert_with(|| msg.clone())
                .insert("usage".to_owned(), Value::Object(clean_usage));
        }
    }
    for field in API_ROUND_FIELDS {
        if let Some(rounds) = msg.get(*field).and_then(Value::as_array) {
            if let Some(clean_rounds) = sanitize_api_rounds_list(rounds) {
                projected
                    .get_or_insert_with(|| msg.clone())
                    .insert((*field).to_owned(), Value::Array(clean_rounds));
            }
        }
    }
    if let Some(live_usage) = msg.get("_liveLastRoundUsage").and_then(Value::as_object) {
        if let Some(usage) = live_usage.get("usage").and_then(Value::as_object) {
            if let Some(clean_live) = sanitize_usage_map(usage) {
                let mut live_copy = live_usage.clone();
                live_copy.insert("usage".to_owned(), Value::Object(clean_live));
                projected
                    .get_or_insert_with(|| msg.clone())
                    .insert("_liveLastRoundUsage".to_owned(), Value::Object(live_copy));
            }
        }
    }

    let Some(mut out) = projected else {
        return Ok(json!({"changed": false, "message": Value::Null}));
    };
    out.insert("_trimmed".to_owned(), Value::Bool(true));
    if let Some(tool_rounds) = msg.get("toolRounds").and_then(Value::as_array) {
        out.insert(
            "_trimmedToolRoundCount".to_owned(),
            json!(tool_rounds.len()),
        );
    }
    Ok(json!({"changed": true, "message": Value::Object(out)}))
}

fn op_safe_replay_cursor(payload: &Value) -> TailResult<Value> {
    Ok(json!(safe_replay_cursor_val(payload.get("value"))))
}

fn task_replay_request_contract_val() -> Value {
    json!({
        "queryField": TASK_REPLAY_QUERY_FIELD,
        "minimum": 0,
        "default": 0,
        "description": "Producer-owned next event sequence.",
    })
}

fn op_page_frames_sequences(payload: &Value) -> TailResult<Value> {
    let seqs = opt_arr(payload, "seqs").unwrap_or(&[]);
    let next_cursor = payload.get("next_cursor").and_then(py_int).unwrap_or(0);
    let first_cursor = (next_cursor - seqs.len() as i64).max(0);
    let out: Vec<Value> = seqs
        .iter()
        .enumerate()
        .map(|(offset, raw_seq)| {
            let fallback = first_cursor + offset as i64;
            let seq = match py_int(raw_seq) {
                Some(s) if s >= 0 => s,
                _ => fallback,
            };
            json!(seq)
        })
        .collect();
    Ok(Value::Array(out))
}

fn op_page_payload(payload: &Value) -> TailResult<Value> {
    let events = payload
        .get("events")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let next_cursor = payload
        .get("next_cursor")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0);
    let requested_cursor = payload
        .get("requested_cursor")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0);
    let run_status = match payload.get("run_status") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let done = payload.get("done").is_some_and(py_truthy);
    let ok = payload.get("ok").map(py_truthy).unwrap_or(true);
    let cursor_reset = payload.get("cursor_reset").is_some_and(py_truthy);

    let mut out = Map::new();
    out.insert("format".to_owned(), json!(TASK_REPLAY_FORMAT));
    out.insert("ok".to_owned(), Value::Bool(ok));
    out.insert(TASK_REPLAY_EVENTS_FIELD.to_owned(), events);
    out.insert(TASK_REPLAY_NEXT_CURSOR_FIELD.to_owned(), json!(next_cursor));
    out.insert(
        TASK_REPLAY_STATUS_FIELD.to_owned(),
        Value::String(run_status),
    );
    out.insert(TASK_REPLAY_TERMINAL_FIELD.to_owned(), Value::Bool(done));
    out.insert(
        TASK_REPLAY_CURSOR_FIELD.to_owned(),
        json!({
            TASK_REPLAY_CURSOR_REQUESTED_FIELD: requested_cursor,
            TASK_REPLAY_CURSOR_NEXT_FIELD: next_cursor,
            TASK_REPLAY_CURSOR_RESET_FIELD: cursor_reset,
        }),
    );
    if let Some(err) = payload.get("error") {
        if !err.is_null() {
            out.insert("error".to_owned(), err.clone());
        }
    }
    if let Some(extras) = opt_obj(payload, "extras") {
        for (k, v) in extras {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(Value::Object(out))
}

fn op_project_bounded_replay_payload(payload: &Value) -> TailResult<Value> {
    let Some(source) = opt_obj(payload, "payload") else {
        return Err(TailError::type_err("replay payload must be a dict"));
    };
    let max_events = payload
        .get("max_events")
        .and_then(py_int)
        .unwrap_or(TASK_REPLAY_HTTP_PAGE_MAX_EVENTS)
        .max(1) as usize;
    let max_event_bytes = payload
        .get("max_event_bytes")
        .and_then(py_int)
        .unwrap_or(TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES)
        .max(1) as usize;

    let empty = Vec::new();
    let events: &[Value] = match source
        .get(TASK_REPLAY_EVENTS_FIELD)
        .and_then(Value::as_array)
    {
        Some(arr) => arr.as_slice(),
        None => &empty,
    };

    let mut delivered: Vec<Value> = Vec::new();
    let mut encoded_bytes: usize = 2; // JSON array brackets "[]"
    for event in events.iter().take(max_events) {
        let event_bytes = py_json_dumps(event, false, false, true).len();
        let separator_bytes = usize::from(!delivered.is_empty());
        if !delivered.is_empty() && encoded_bytes + separator_bytes + event_bytes > max_event_bytes
        {
            break;
        }
        delivered.push(event.clone());
        encoded_bytes += separator_bytes + event_bytes;
    }

    let full_next_cursor = safe_replay_cursor_val(source.get(TASK_REPLAY_NEXT_CURSOR_FIELD));
    let page_start_cursor = (full_next_cursor - events.len() as i64).max(0);
    let caught_up = delivered.len() == events.len();
    let page_next_cursor = if caught_up {
        full_next_cursor
    } else {
        let delivered_sequence = delivered
            .last()
            .and_then(Value::as_object)
            .and_then(|m| m.get(TASK_REPLAY_EVENT_SEQUENCE_FIELD))
            .and_then(py_int)
            .filter(|&s| s >= 0);
        match delivered_sequence {
            Some(seq) => seq + 1,
            None => page_start_cursor + delivered.len() as i64,
        }
    };

    let mut projected = source.clone();
    projected.insert(TASK_REPLAY_EVENTS_FIELD.to_owned(), Value::Array(delivered));
    projected.insert(
        TASK_REPLAY_NEXT_CURSOR_FIELD.to_owned(),
        json!(page_next_cursor),
    );
    projected.insert(
        TASK_REPLAY_CAUGHT_UP_FIELD.to_owned(),
        Value::Bool(caught_up),
    );
    if let Some(cursor_state) = projected
        .get(TASK_REPLAY_CURSOR_FIELD)
        .and_then(Value::as_object)
        .cloned()
    {
        let mut updated = cursor_state;
        updated.insert(
            TASK_REPLAY_CURSOR_NEXT_FIELD.to_owned(),
            json!(page_next_cursor),
        );
        projected.insert(TASK_REPLAY_CURSOR_FIELD.to_owned(), Value::Object(updated));
    }

    if !caught_up && projected.get("ok") == Some(&Value::Bool(true)) {
        projected.insert(TASK_REPLAY_TERMINAL_FIELD.to_owned(), Value::Bool(false));
        for field in [
            "finishedAt",
            "artifact_quality",
            "error",
            "result",
            "content",
            "thinking",
        ] {
            projected.remove(field);
        }
    }
    Ok(Value::Object(projected))
}

fn compute_window(
    snapshot_len: i64,
    cursor: Option<&Value>,
    base_cursor: i64,
    visible_cursor: Option<i64>,
    status: String,
    done: bool,
) -> Value {
    let requested = safe_replay_cursor_val(cursor);
    let base = base_cursor.max(0);
    let mut boundary = base + snapshot_len;
    let mut end = snapshot_len;
    if let Some(vis) = visible_cursor {
        boundary = boundary.min(vis.max(0));
        end = (boundary - base).max(0);
    }
    let effective = requested.min(boundary).max(base.min(boundary));
    let start = (effective - base).max(0);
    json!({
        "start": start,
        "end": end,
        "next_cursor": boundary,
        "requested_cursor": requested,
        "cursor_reset": effective != requested,
        "run_status": status,
        "done": done,
    })
}

fn op_compute_replay_window(payload: &Value) -> TailResult<Value> {
    let snapshot_len = payload
        .get("snapshot_len")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0);
    let base_cursor = match payload.get("base_cursor") {
        Some(v) if py_truthy(v) => py_int(v).unwrap_or(0).max(0),
        _ => 0,
    };
    let visible_cursor = payload
        .get("visible_cursor")
        .filter(|v| !v.is_null())
        .and_then(py_int);
    let status = match payload.get("status") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let done = payload.get("done").is_some_and(py_truthy);
    Ok(compute_window(
        snapshot_len,
        payload.get("cursor"),
        base_cursor,
        visible_cursor,
        status,
        done,
    ))
}

fn resolve_event_base_cursor(
    first_seq: Option<&Value>,
    snapshot_len: i64,
    event_base_seq: Option<&Value>,
    event_next_seq: Option<&Value>,
) -> i64 {
    if snapshot_len > 0 {
        if let Some(seq) = first_seq.and_then(py_int) {
            if seq >= 0 {
                return seq;
            }
        }
    }
    if let Some(val) = event_base_seq.and_then(py_int) {
        if val >= 0 {
            return val;
        }
    }
    if let Some(val) = event_next_seq.and_then(py_int) {
        if val >= 0 {
            if snapshot_len > 0 {
                return (val - snapshot_len).max(0);
            }
            return val;
        }
    }
    0
}

fn op_event_base_cursor(payload: &Value) -> TailResult<Value> {
    let snapshot_len = payload
        .get("snapshot_len")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0);
    let base = resolve_event_base_cursor(
        payload.get("first_seq"),
        snapshot_len,
        payload.get("event_base_seq"),
        payload.get("event_next_seq"),
    );
    Ok(json!(base))
}

fn op_task_memory_window(payload: &Value) -> TailResult<Value> {
    let snapshot_len = payload
        .get("snapshot_len")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0);
    let base = resolve_event_base_cursor(
        payload.get("first_seq"),
        snapshot_len,
        payload.get("event_base_seq"),
        payload.get("event_next_seq"),
    );
    let mut status = match payload.get("status") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let mut terminal = TASK_REPLAY_TERMINAL_STATUSES.contains(&status.as_str());
    let visible_cursor = payload
        .get("visible_cursor")
        .filter(|v| !v.is_null())
        .and_then(py_int);
    let delivery_revoked = payload.get("delivery_revoked").is_some_and(py_truthy);
    let terminal_pending = payload
        .get("terminal_persistence_pending")
        .is_some_and(py_truthy);
    let next_seq = match payload.get("event_next_seq") {
        Some(v) if py_truthy(v) => py_int(v).unwrap_or(0),
        _ => 0,
    };
    if let Some(vis) = visible_cursor {
        if !delivery_revoked && (vis < next_seq || terminal_pending) {
            status = "running".to_owned();
            terminal = false;
        }
    }
    Ok(compute_window(
        snapshot_len,
        payload.get("cursor"),
        base,
        visible_cursor,
        status,
        terminal,
    ))
}

fn op_public_task_view_plan(payload: &Value) -> TailResult<Value> {
    let keys = opt_arr(payload, "keys").unwrap_or(&[]);
    let mut keep_keys = Vec::new();
    for key_val in keys {
        let Some(k) = key_val.as_str() else {
            continue;
        };
        if matches!(k, "events_lock" | "abort_event" | "content_lock")
            || k.starts_with('_')
            || matches!(k, "config" | "messages" | "events")
        {
            continue;
        }
        keep_keys.push(Value::String(k.to_owned()));
    }

    let config_keep_keys = opt_arr(payload, "config_keys").map(|cfg_keys| {
        Value::Array(
            cfg_keys
                .iter()
                .filter_map(Value::as_str)
                .filter(|ck| !ck.starts_with('_'))
                .map(|ck| Value::String(ck.to_owned()))
                .collect(),
        )
    });

    let msg_count = if get_bool(payload, "has_messages", false) {
        let n = payload
            .get("messages_len")
            .and_then(py_int)
            .unwrap_or(0)
            .max(0);
        Some(json!(n))
    } else {
        None
    };

    let event_replay = if get_bool(payload, "has_events", false) {
        let meta = opt_obj(payload, "events_meta");
        let retained_count = meta
            .and_then(|m| m.get("snapshot_len"))
            .and_then(py_int)
            .unwrap_or(0)
            .max(0);
        let base_cursor = resolve_event_base_cursor(
            meta.and_then(|m| m.get("first_seq")),
            retained_count,
            meta.and_then(|m| m.get("event_base_seq")),
            meta.and_then(|m| m.get("event_next_seq")),
        );
        Some(json!({
            "retained_count": retained_count,
            "base_cursor": base_cursor,
            "next_cursor": base_cursor + retained_count,
        }))
    } else {
        None
    };

    Ok(json!({
        "keep_keys": keep_keys,
        "config_keep_keys": config_keep_keys,
        "msg_count": msg_count,
        "event_replay": event_replay,
    }))
}

fn sse_last_event_id_to_cursor_val(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if v.is_null() {
        return None;
    }
    if let Some(s) = v.as_str() {
        if py_strip(s).is_empty() {
            return None;
        }
    }
    let last_event_id = py_int(v)?;
    if last_event_id < 0 {
        return None;
    }
    last_event_id.checked_add(1)
}

fn op_sse_last_event_id_to_cursor(payload: &Value) -> TailResult<Value> {
    Ok(
        match sse_last_event_id_to_cursor_val(payload.get("value")) {
            Some(v) => json!(v),
            None => Value::Null,
        },
    )
}

fn op_sse_resume_serviceable(payload: &Value) -> TailResult<Value> {
    let Some(requested) = sse_last_event_id_to_cursor_val(payload.get("last_event_id")) else {
        return Ok(Value::Bool(false));
    };
    let base_cursor = payload
        .get("base_cursor")
        .and_then(py_int)
        .ok_or_else(|| TailError::value("invalid base_cursor"))?
        .max(0);
    let next_cursor = payload
        .get("next_cursor")
        .and_then(py_int)
        .ok_or_else(|| TailError::value("invalid next_cursor"))?
        .max(0);
    Ok(Value::Bool(
        base_cursor <= requested && requested <= next_cursor,
    ))
}

fn op_http_status(payload: &Value) -> TailResult<Value> {
    if !get_bool(payload, "is_dict", false) {
        return Ok(json!(500));
    }
    if payload.get("ok") == Some(&Value::Bool(true)) {
        return Ok(json!(200));
    }
    if payload.get("error").and_then(Value::as_str) == Some(TASK_REPLAY_NOT_FOUND) {
        return Ok(json!(404));
    }
    Ok(json!(500))
}

fn op_terminal_event_type(payload: &Value) -> TailResult<Value> {
    let normalized = match payload.get("status") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    if !TASK_REPLAY_TERMINAL_EVENT_TYPES.contains(&normalized.as_str()) {
        return Err(TailError::value(format!(
            "unsupported terminal task status: {}",
            py_str_repr(&normalized)
        )));
    }
    Ok(Value::String(normalized))
}

fn task_replay_contract_val() -> Value {
    json!({
        "format": TASK_REPLAY_FORMAT,
        "httpStatuses": {
            "success": 200,
            "notFound": 404,
            "failure": 500,
        },
        "notFoundReason": TASK_REPLAY_NOT_FOUND,
        "statusField": TASK_REPLAY_STATUS_FIELD,
        "nextCursorField": TASK_REPLAY_NEXT_CURSOR_FIELD,
        "pageFields": TASK_REPLAY_PAGE_FIELDS,
        "cursor": {
            "queryField": TASK_REPLAY_QUERY_FIELD,
            "minimum": 0,
            "default": 0,
            "description": "Producer-owned next event sequence.",
            "field": TASK_REPLAY_CURSOR_FIELD,
            "requestedField": TASK_REPLAY_CURSOR_REQUESTED_FIELD,
            "nextField": TASK_REPLAY_CURSOR_NEXT_FIELD,
            "resetField": TASK_REPLAY_CURSOR_RESET_FIELD,
            "unit": "next event sequence",
            "producerOwned": true,
            "futureCursorReset": true,
        },
        "terminalField": TASK_REPLAY_TERMINAL_FIELD,
        "caughtUpField": TASK_REPLAY_CAUGHT_UP_FIELD,
        "eventsField": TASK_REPLAY_EVENTS_FIELD,
        "eventTypeField": TASK_REPLAY_EVENT_TYPE_FIELD,
        "eventSequenceField": TASK_REPLAY_EVENT_SEQUENCE_FIELD,
        "eventRequiredFields": [TASK_REPLAY_EVENT_TYPE_FIELD, TASK_REPLAY_EVENT_SEQUENCE_FIELD],
        "unknownEventTypes": TASK_REPLAY_UNKNOWN_EVENT_TYPES,
        "terminalEventTypes": TASK_REPLAY_TERMINAL_EVENT_TYPES,
        "terminalSnapshot": {
            "field": "run",
            "when": {"field": "done", "equals": true},
            "optional": true,
        },
    })
}

fn task_replay_cursor_schema_val() -> Value {
    json!({
        "type": "object",
        "required": [
            TASK_REPLAY_CURSOR_REQUESTED_FIELD,
            TASK_REPLAY_CURSOR_NEXT_FIELD,
            TASK_REPLAY_CURSOR_RESET_FIELD,
        ],
        "properties": {
            TASK_REPLAY_CURSOR_REQUESTED_FIELD: {"type": "integer", "minimum": 0},
            TASK_REPLAY_CURSOR_NEXT_FIELD: {"type": "integer", "minimum": 0},
            TASK_REPLAY_CURSOR_RESET_FIELD: {"type": "boolean"},
        },
    })
}

fn build_event_schema(event_types: &[Value], event_schema: &Value) -> Value {
    let mut seen = HashSet::new();
    let mut known_types = Vec::new();
    for t in event_types {
        if let Some(s) = t.as_str() {
            if seen.insert(s.to_owned()) {
                known_types.push(Value::String(s.to_owned()));
            }
        }
    }
    for t in TASK_REPLAY_TERMINAL_EVENT_TYPES {
        if seen.insert((*t).to_owned()) {
            known_types.push(Value::String((*t).to_owned()));
        }
    }
    json!({
        "type": "object",
        "required": [TASK_REPLAY_EVENT_TYPE_FIELD, TASK_REPLAY_EVENT_SEQUENCE_FIELD],
        "properties": {
            TASK_REPLAY_EVENT_TYPE_FIELD: {
                "type": "string",
                "minLength": 1,
                "x-knownValues": known_types,
                "x-unknownValuePolicy": TASK_REPLAY_UNKNOWN_EVENT_TYPES,
            },
            TASK_REPLAY_EVENT_SEQUENCE_FIELD: {"type": "integer", "minimum": 0},
        },
        "additionalProperties": true,
        "x-eventSchema": event_schema.clone(),
    })
}

fn op_event_schema(payload: &Value) -> TailResult<Value> {
    let event_types = opt_arr(payload, "event_types").unwrap_or(&[]);
    let event_schema = payload.get("event_schema").unwrap_or(&Value::Null);
    Ok(build_event_schema(event_types, event_schema))
}

fn op_response_schema(payload: &Value) -> TailResult<Value> {
    let missing = get_bool(payload, "missing", false);
    let live = get_bool(payload, "live", false);
    let message_required = get_bool(payload, "message_required", false);
    let run_statuses = payload
        .get("run_statuses")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let event_types = opt_arr(payload, "event_types").unwrap_or(&[]);
    let event_schema = payload.get("event_schema").unwrap_or(&Value::Null);

    let mut properties = Map::new();
    properties.insert(
        "format".to_owned(),
        json!({"type": "string", "enum": [TASK_REPLAY_FORMAT]}),
    );
    properties.insert(
        "ok".to_owned(),
        json!({"type": "boolean", "const": !missing}),
    );
    properties.insert(
        TASK_REPLAY_EVENTS_FIELD.to_owned(),
        json!({
            "type": "array",
            "items": build_event_schema(event_types, event_schema),
        }),
    );
    properties.insert(
        TASK_REPLAY_NEXT_CURSOR_FIELD.to_owned(),
        json!({"type": "integer", "minimum": 0}),
    );
    properties.insert(
        TASK_REPLAY_STATUS_FIELD.to_owned(),
        if missing {
            json!({"type": "string", "const": ""})
        } else {
            json!({"type": "string", "enum": run_statuses})
        },
    );
    properties.insert(
        TASK_REPLAY_TERMINAL_FIELD.to_owned(),
        if missing {
            json!({"type": "boolean", "const": true})
        } else {
            json!({"type": "boolean"})
        },
    );
    properties.insert(
        TASK_REPLAY_CURSOR_FIELD.to_owned(),
        task_replay_cursor_schema_val(),
    );

    let mut required: Vec<Value> = TASK_REPLAY_PAGE_FIELDS
        .iter()
        .map(|s| Value::String((*s).to_owned()))
        .collect();

    if missing {
        properties.insert(
            "error".to_owned(),
            json!({"type": "string", "enum": [TASK_REPLAY_NOT_FOUND]}),
        );
        properties.insert("message".to_owned(), json!({"type": "string"}));
        required.push(json!("error"));
        if message_required {
            required.push(json!("message"));
        }
    } else if live {
        let live_extras = json!({
            "taskId": {"type": "string", "minLength": 1},
            "requestId": {"type": "string", "minLength": 1},
            "createdAt": {"type": ["integer", "null"], "minimum": 0},
            "updatedAt": {"type": ["integer", "null"], "minimum": 0},
            "finishedAt": {"type": ["integer", "null"], "minimum": 0},
            "workerActive": {
                "type": "boolean",
                "description": "An entered TaskRuntime worker is still executing; independent of the primary task terminal status.",
            },
            "model": {"type": "string"},
            "artifact_quality": {"type": "object"},
            "result": {},
            "error": {"type": "object"},
        });
        if let Some(map) = live_extras.as_object() {
            for (k, v) in map {
                properties.insert(k.clone(), v.clone());
            }
        }
        for req in ["taskId", "createdAt", "updatedAt"] {
            required.push(json!(req));
        }
    } else {
        if let Some(snap) = payload.get("snapshot_schema") {
            if !snap.is_null() {
                properties.insert("run".to_owned(), snap.clone());
            }
        }
        if let Some(extras) = opt_obj(payload, "extra_properties") {
            for (k, v) in extras {
                properties.insert(k.clone(), v.clone());
            }
        }
        if let Some(extra_req) = opt_arr(payload, "extra_required") {
            for item in extra_req {
                required.push(item.clone());
            }
        }
    }

    Ok(json!({
        "type": "object",
        "required": required,
        "properties": Value::Object(properties),
    }))
}

// ═════════════════════════════════════════════════════════════════════════════
//  Domain 2: conv_config
// ═════════════════════════════════════════════════════════════════════════════

fn canonicalise_model_id_str(value: Option<&Value>) -> String {
    let Some(s) = value.and_then(Value::as_str) else {
        return String::new();
    };
    if s.is_empty() {
        return String::new();
    }
    match s {
        "qwen" | "low" => "qwen3.6-plus".to_owned(),
        "gemini" | "gemini_flash" => "gemini-3-flash-preview".to_owned(),
        "minimax" => "MiniMax-M2.7".to_owned(),
        "doubao" => "Doubao-Seed-2.0-pro".to_owned(),
        "opus" | "medium" | "high" | "xhigh" | "max" => "aws.claude-opus-4.7".to_owned(),
        "gpt-5.6-pro" => "gpt-5.6".to_owned(),
        other => other.to_owned(),
    }
}

fn extract_legacy_thinking_depth_str(value: Option<&Value>) -> Option<&'static str> {
    match value.and_then(Value::as_str)? {
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

fn op_canonicalise_model_id(payload: &Value) -> TailResult<Value> {
    Ok(Value::String(canonicalise_model_id_str(
        payload.get("value"),
    )))
}

fn op_extract_legacy_thinking_depth(payload: &Value) -> TailResult<Value> {
    Ok(
        match extract_legacy_thinking_depth_str(payload.get("value")) {
            Some(s) => Value::String(s.to_owned()),
            None => Value::Null,
        },
    )
}

fn parse_active_flow_pair(value: Option<&Value>, builtins: &[&str]) -> (String, String) {
    let Some(s) = value.and_then(Value::as_str) else {
        return (String::new(), String::new());
    };
    if s.is_empty() {
        return (String::new(), String::new());
    }
    if let Some(name) = s.strip_prefix("builtin:") {
        if builtins.contains(&name) {
            return (name.to_owned(), String::new());
        }
        return (String::new(), String::new());
    }
    (String::new(), s.to_owned())
}

fn op_parse_active_flow(payload: &Value) -> TailResult<Value> {
    let builtins: Vec<&str> = match opt_arr(payload, "builtins") {
        Some(arr) => arr.iter().filter_map(Value::as_str).collect(),
        None => vec!["autopilot"],
    };
    let (builtin, flow_id) = parse_active_flow_pair(payload.get("value"), &builtins);
    Ok(json!([builtin, flow_id]))
}

fn uilangs_to_target(code: &str) -> Option<&'static str> {
    match code {
        "zh" | "zh-cn" | "zh-tw" => Some("Chinese"),
        "en" => Some("English"),
        "ja" => Some("Japanese"),
        "ko" => Some("Korean"),
        "fr" => Some("French"),
        "de" => Some("German"),
        "es" => Some("Spanish"),
        "ru" => Some("Russian"),
        _ => None,
    }
}

fn target_to_code(target_name: &str) -> &'static str {
    match target_name {
        "Chinese" => "zh",
        "English" => "en",
        "Japanese" => "ja",
        "Korean" => "ko",
        "French" => "fr",
        "German" => "de",
        "Spanish" => "es",
        "Russian" => "ru",
        _ => "zh",
    }
}

fn op_resolve_translate_target(payload: &Value) -> TailResult<Value> {
    let sources = opt_arr(payload, "sources").unwrap_or(&[]);
    for src in sources {
        let Some(obj) = src.as_object() else {
            continue;
        };
        if obj.is_empty() {
            continue;
        }
        if let Some(code) = obj.get("uiLang") {
            if py_truthy(code) {
                let norm = py_strip(&py_str(code)).to_lowercase();
                if let Some(name) = uilangs_to_target(&norm) {
                    return Ok(Value::String(name.to_owned()));
                }
            }
        }
    }
    Ok(Value::String("Chinese".to_owned()))
}

fn op_target_lang_code(payload: &Value) -> TailResult<Value> {
    let target = opt_str(payload, "target_name").unwrap_or("");
    Ok(Value::String(target_to_code(target).to_owned()))
}

fn op_resolve_auto_translate(payload: &Value) -> TailResult<Value> {
    let sources = opt_arr(payload, "sources").unwrap_or(&[]);
    for src in sources {
        let Some(obj) = src.as_object() else {
            continue;
        };
        if obj.is_empty() {
            continue;
        }
        if let Some(val) = obj.get("autoTranslate") {
            if !val.is_null() {
                return Ok(Value::Bool(py_truthy(val)));
            }
        }
    }
    Ok(Value::Bool(false))
}

fn coerce_bool_val(v: Option<&Value>, default: Value) -> Value {
    match v {
        None | Some(Value::Null) => default,
        Some(other) => Value::Bool(py_truthy(other)),
    }
}

fn coerce_bool(v: Option<&Value>, default: bool) -> bool {
    match v {
        None | Some(Value::Null) => default,
        Some(other) => py_truthy(other),
    }
}

fn normalize_external_runtime(raw: Option<&Value>) -> Option<Value> {
    let obj = raw?.as_object()?;
    let runtime = match obj.get("runtime") {
        Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_owned(),
        _ => String::new(),
    };
    let subscription = match obj.get("subscription") {
        Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_owned(),
        _ => String::new(),
    };
    if (runtime.as_str(), subscription.as_str()) != ("acp", "antigravity") {
        return None;
    }
    Some(json!({"runtime": runtime, "subscription": subscription}))
}

fn normalize_model_ref(raw: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = raw?.as_object()?;
    let is_creator_ref =
        obj.len() == 2 && obj.contains_key("creator_id") && obj.contains_key("model_id");
    let is_offering_ref =
        obj.len() == 2 && obj.contains_key("provider_id") && obj.contains_key("offering_id");
    if !is_creator_ref && !is_offering_ref {
        return None;
    }
    let mut cleaned = Map::new();
    for (k, v) in obj {
        let s = py_strip(&py_str(v)).to_owned();
        if s.is_empty() {
            return None;
        }
        cleaned.insert(k.clone(), Value::String(s));
    }
    Some(cleaned)
}

fn truthy_or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if py_truthy(v) => Some(v),
        _ => match b {
            Some(v) if py_truthy(v) => Some(v),
            _ => None,
        },
    }
}

fn first_defined_val<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if !v.is_null() => Some(v),
        _ => match b {
            Some(v) if !v.is_null() => Some(v),
            _ => None,
        },
    }
}

fn list_copy_or_empty(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Array(arr)) if !arr.is_empty() => Value::Array(arr.clone()),
        _ => Value::Array(Vec::new()),
    }
}

fn op_resolve_config(payload: &Value) -> TailResult<Value> {
    let empty_map = Map::new();
    let conv = opt_obj(payload, "conv_settings").unwrap_or(&empty_map);
    let ov = opt_obj(payload, "overrides").unwrap_or(&empty_map);
    let defaults = opt_obj(payload, "server_defaults").unwrap_or(&empty_map);
    let is_active = get_bool(payload, "is_active", true);
    let builtins: Vec<&str> = match opt_arr(payload, "flow_builtins") {
        Some(arr) => arr.iter().filter_map(Value::as_str).collect(),
        None => vec!["autopilot"],
    };
    let experiment_blocks: Vec<&str> = opt_arr(payload, "experiment_blocks")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .collect();

    let server_model = match defaults.get("serverModel") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let model_active_raw = match first_defined_val(ov.get("model"), Some(&server_model)) {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let model_inactive_raw = match first_defined_val(conv.get("model"), Some(&server_model)) {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let model_raw = if is_active {
        model_active_raw
    } else {
        model_inactive_raw
    };
    let model = canonicalise_model_id_str(Some(&model_raw));

    let model_ref_raw = if is_active {
        ov.get("modelRef")
    } else {
        conv.get("modelRef")
    };
    let mut model_ref = normalize_model_ref(model_ref_raw).map(Value::Object);

    let pref_raw = if is_active {
        ov.get("preferredProviderId")
    } else {
        conv.get("preferredProviderId")
    };
    let mut preferred_provider_id = match pref_raw {
        Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_owned(),
        _ => String::new(),
    };

    let ext_raw = if is_active {
        ov.get("externalRuntime")
    } else {
        conv.get("externalRuntime")
    };
    let external_runtime = normalize_external_runtime(ext_raw);
    if external_runtime.is_some() {
        model_ref = None;
        preferred_provider_id.clear();
    }

    let legacy_depth =
        extract_legacy_thinking_depth_str(Some(&model_raw)).map(|s| Value::String(s.to_owned()));
    let thinking_depth = if is_active {
        match ov.get("thinkingDepth") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => legacy_depth.clone().unwrap_or(Value::Null),
        }
    } else {
        match conv.get("thinkingDepth") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => legacy_depth.clone().unwrap_or(Value::Null),
        }
    };

    let thinking_enabled_default = if py_truthy(&thinking_depth) {
        let is_off_or_default = matches!(thinking_depth.as_str(), Some("off") | Some("default"));
        Value::Bool(!is_off_or_default)
    } else {
        defaults
            .get("thinkingEnabled")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let thinking_enabled = coerce_bool_val(
        if is_active {
            ov.get("thinkingEnabled")
        } else {
            conv.get("thinkingEnabled")
        },
        thinking_enabled_default,
    );

    let max_tokens = truthy_or(ov.get("maxTokens"), defaults.get("maxTokens"))
        .cloned()
        .unwrap_or_else(|| json!(128_000));
    let routing = if preferred_provider_id.is_empty() {
        json!({})
    } else {
        json!({"preferred_provider_id": preferred_provider_id})
    };
    let system_prompt = truthy_or(ov.get("systemPrompt"), defaults.get("systemPrompt"))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let system_prompt_mode =
        truthy_or(ov.get("systemPromptMode"), defaults.get("systemPromptMode"))
            .cloned()
            .unwrap_or_else(|| Value::String("append".to_owned()));
    let system_prompt_blocks = truthy_or(
        ov.get("systemPromptBlocks"),
        defaults.get("systemPromptBlocks"),
    )
    .cloned()
    .unwrap_or_else(|| json!({}));
    let temperature = if let Some(v) = ov.get("temperature") {
        v.clone()
    } else {
        defaults.get("temperature").cloned().unwrap_or(Value::Null)
    };
    let search_mode = if is_active {
        ov.get("searchMode").cloned().unwrap_or(Value::Null)
    } else {
        match conv.get("searchMode") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::String("multi".to_owned()),
        }
    };
    let fetch_enabled = if is_active {
        coerce_bool(ov.get("fetchEnabled"), true)
    } else {
        coerce_bool(conv.get("fetchEnabled"), false)
    };
    let code_exec_enabled = if is_active {
        coerce_bool(ov.get("codeExecEnabled"), false)
    } else {
        coerce_bool(conv.get("codeExecEnabled"), false)
    };
    let memory_enabled = if is_active {
        coerce_bool(ov.get("memoryEnabled"), true)
    } else {
        coerce_bool(conv.get("memoryEnabled"), true)
    };
    let scheduler_enabled = if is_active {
        coerce_bool(ov.get("schedulerEnabled"), false)
    } else {
        coerce_bool(conv.get("schedulerEnabled"), false)
    };
    let conv_project_path = match conv.get("projectPath") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let project_path = if is_active {
        ov.get("projectPath").cloned().unwrap_or(conv_project_path)
    } else {
        conv_project_path
    };
    let project_paths = list_copy_or_empty(if is_active {
        if ov.contains_key("projectPaths") {
            ov.get("projectPaths")
        } else {
            conv.get("projectPaths")
        }
    } else {
        conv.get("projectPaths")
    });
    let read_only_paths = list_copy_or_empty(if is_active {
        if ov.contains_key("readOnlyPaths") {
            ov.get("readOnlyPaths")
        } else {
            conv.get("readOnlyPaths")
        }
    } else {
        conv.get("readOnlyPaths")
    });
    let auto_apply = if is_active {
        coerce_bool(
            ov.get("autoApply"),
            coerce_bool(conv.get("autoApply"), true),
        )
    } else {
        coerce_bool(conv.get("autoApply"), true)
    };
    let browser_enabled = if is_active {
        coerce_bool(ov.get("browserEnabled"), true)
    } else {
        coerce_bool(conv.get("browserEnabled"), false)
    };
    let conv_desktop_enabled = coerce_bool(conv.get("desktopEnabled"), false);
    let desktop_enabled = if is_active {
        true
    } else {
        conv_desktop_enabled
    };
    let image_gen_enabled = if is_active {
        coerce_bool(ov.get("imageGenEnabled"), false)
    } else {
        coerce_bool(conv.get("imageGenEnabled"), false)
    };
    let human_guidance_enabled = if is_active {
        coerce_bool(ov.get("humanGuidanceEnabled"), false)
    } else {
        coerce_bool(conv.get("humanGuidanceEnabled"), false)
    };
    let autopilot = if is_active {
        coerce_bool(ov.get("autopilot"), false)
    } else {
        coerce_bool(conv.get("autopilotEnabled"), false)
    };
    let auto_translate = if conv.get("autoTranslate").is_some_and(|v| !v.is_null()) {
        coerce_bool(
            conv.get("autoTranslate"),
            coerce_bool(ov.get("autoTranslate"), false),
        )
    } else {
        coerce_bool(ov.get("autoTranslate"), false)
    };
    let lang_correction_enabled = coerce_bool(
        ov.get("langCorrectionEnabled"),
        coerce_bool(conv.get("langCorrectionEnabled"), true),
    );
    let ui_lang_raw = if is_active {
        ov.get("uiLang")
    } else {
        conv.get("uiLang")
    };
    let ui_lang = match ui_lang_raw {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::Null,
    };

    let active_flow_val = if is_active {
        ov.get("activeFlow")
    } else {
        conv.get("activeFlow")
    };
    let (flow_builtin, flow_id) = parse_active_flow_pair(active_flow_val, &builtins);
    let active_flow = active_flow_val
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let plan_mode = if is_active {
        coerce_bool(ov.get("planMode"), coerce_bool(conv.get("planMode"), false))
    } else {
        coerce_bool(conv.get("planMode"), false)
    };
    let delegate_mode = if is_active {
        coerce_bool(
            ov.get("delegateMode"),
            coerce_bool(conv.get("delegateMode"), false),
        )
    } else {
        coerce_bool(conv.get("delegateMode"), false)
    };

    let raw_disabled_tools = if is_active {
        if ov.contains_key("disabledTools") {
            ov.get("disabledTools").cloned().unwrap_or(Value::Null)
        } else {
            conv.get("disabledTools").cloned().unwrap_or(Value::Null)
        }
    } else {
        conv.get("disabledTools").cloned().unwrap_or(Value::Null)
    };

    let browser_client_id = if browser_enabled {
        match ov.get("browserClientId") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::Null,
        }
    } else {
        Value::Null
    };

    let mut out = Map::new();
    out.insert("maxTokens".to_owned(), max_tokens);
    out.insert("thinkingEnabled".to_owned(), thinking_enabled);
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("preset".to_owned(), Value::String(model));
    out.insert("modelRef".to_owned(), model_ref.unwrap_or(Value::Null));
    out.insert(
        "preferredProviderId".to_owned(),
        Value::String(preferred_provider_id),
    );
    out.insert(
        "externalRuntime".to_owned(),
        external_runtime.unwrap_or(Value::Null),
    );
    out.insert("routing".to_owned(), routing);
    out.insert("systemPrompt".to_owned(), system_prompt);
    out.insert("systemPromptMode".to_owned(), system_prompt_mode);
    out.insert("systemPromptBlocks".to_owned(), system_prompt_blocks);
    out.insert("thinkingDepth".to_owned(), thinking_depth);
    out.insert("temperature".to_owned(), temperature);
    out.insert("searchMode".to_owned(), search_mode);
    out.insert("fetchEnabled".to_owned(), Value::Bool(fetch_enabled));
    out.insert("codeExecEnabled".to_owned(), Value::Bool(code_exec_enabled));
    out.insert("memoryEnabled".to_owned(), Value::Bool(memory_enabled));
    out.insert(
        "schedulerEnabled".to_owned(),
        Value::Bool(scheduler_enabled),
    );
    out.insert("projectPath".to_owned(), project_path);
    out.insert("project_remote".to_owned(), Value::Null);
    out.insert("projectPaths".to_owned(), project_paths);
    out.insert("readOnlyPaths".to_owned(), read_only_paths);
    out.insert("autoApply".to_owned(), Value::Bool(auto_apply));
    out.insert("browserEnabled".to_owned(), Value::Bool(browser_enabled));
    out.insert("desktopEnabled".to_owned(), Value::Bool(desktop_enabled));
    out.insert(
        "convDesktopEnabled".to_owned(),
        Value::Bool(conv_desktop_enabled),
    );
    out.insert("imageGenEnabled".to_owned(), Value::Bool(image_gen_enabled));
    out.insert(
        "humanGuidanceEnabled".to_owned(),
        Value::Bool(human_guidance_enabled),
    );
    out.insert("autopilot".to_owned(), Value::Bool(autopilot));
    out.insert("autoTranslate".to_owned(), Value::Bool(auto_translate));
    out.insert(
        "langCorrectionEnabled".to_owned(),
        Value::Bool(lang_correction_enabled),
    );
    out.insert("uiLang".to_owned(), ui_lang);
    out.insert("browserClientId".to_owned(), browser_client_id);
    out.insert("planMode".to_owned(), Value::Bool(plan_mode));
    out.insert("delegateMode".to_owned(), Value::Bool(delegate_mode));

    let chat_mode_raw = if is_active {
        ov.get("chatMode")
    } else {
        conv.get("chatMode")
    };
    if let Some(cm) = chat_mode_raw.and_then(Value::as_str) {
        let trimmed = py_strip(cm);
        if !trimmed.is_empty() {
            out.insert("chatMode".to_owned(), Value::String(trimmed.to_lowercase()));
        }
    }
    out.insert("activeFlow".to_owned(), Value::String(active_flow));
    out.insert("flowBuiltin".to_owned(), Value::String(flow_builtin));
    out.insert("flowId".to_owned(), Value::String(flow_id));

    for block in experiment_blocks {
        if let Some(v) = ov.get(block).and_then(Value::as_object) {
            out.insert(block.to_owned(), Value::Object(v.clone()));
        } else if let Some(v) = defaults.get(block).and_then(Value::as_object) {
            out.insert(block.to_owned(), Value::Object(v.clone()));
        }
    }

    Ok(json!({
        "config": Value::Object(out),
        "raw_disabled_tools": raw_disabled_tools,
    }))
}

fn op_resolve_settings(payload: &Value) -> TailResult<Value> {
    let empty_map = Map::new();
    let conv = opt_obj(payload, "conv_settings").unwrap_or(&empty_map);
    let ov = opt_obj(payload, "overrides").unwrap_or(&empty_map);

    let server_model = match ov.get("serverModel") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let conv_has_choice = conv.get("model").is_some_and(py_truthy)
        || conv.get("modelRef").is_some_and(py_truthy)
        || conv.get("externalRuntime").is_some_and(py_truthy);
    let choice = if conv_has_choice { conv } else { ov };

    let mut raw_model = match choice.get("model") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => server_model,
    };
    let external_runtime = normalize_external_runtime(choice.get("externalRuntime"));
    let model_ref = if external_runtime.is_none() {
        normalize_model_ref(choice.get("modelRef"))
    } else {
        None
    };
    if let Some(ref mr) = model_ref {
        if let Some(mid) = mr.get("model_id").filter(|v| py_truthy(v)) {
            raw_model = mid.clone();
        }
    }
    let model = canonicalise_model_id_str(Some(&raw_model));
    let preferred_provider_id = if external_runtime.is_some() {
        String::new()
    } else {
        match choice.get("preferredProviderId") {
            Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_owned(),
            _ => String::new(),
        }
    };
    let legacy_depth =
        extract_legacy_thinking_depth_str(Some(&raw_model)).map(|s| Value::String(s.to_owned()));

    let raw_image_count = if let Some(v) = conv.get("imageGenCount") {
        v.clone()
    } else if let Some(v) = ov.get("imageGenCount") {
        v.clone()
    } else {
        json!(1)
    };
    let image_count = py_int(&raw_image_count).unwrap_or(1).clamp(1, 16);

    let image_aspect_str = truthy_or(conv.get("imageGenAspect"), ov.get("imageGenAspect"))
        .map(py_str)
        .unwrap_or_else(|| "1:1".to_owned());
    let image_aspect = if matches!(
        image_aspect_str.as_str(),
        "1:1" | "16:9" | "9:16" | "4:3" | "3:4"
    ) {
        image_aspect_str
    } else {
        "1:1".to_owned()
    };

    let image_res_str = truthy_or(conv.get("imageGenResolution"), ov.get("imageGenResolution"))
        .map(|v| py_str(v).to_uppercase())
        .unwrap_or_else(|| "1K".to_owned());
    let image_resolution = if matches!(image_res_str.as_str(), "1K" | "2K") {
        image_res_str
    } else {
        "1K".to_owned()
    };

    let thinking_depth = truthy_or(conv.get("thinkingDepth"), ov.get("thinkingDepth"))
        .cloned()
        .or(legacy_depth)
        .unwrap_or(Value::Null);
    let search_mode = truthy_or(conv.get("searchMode"), ov.get("searchMode"))
        .cloned()
        .unwrap_or_else(|| Value::String("multi".to_owned()));
    let image_gen_model = canonicalise_model_id_str(truthy_or(
        conv.get("imageGenModel"),
        ov.get("imageGenModel"),
    ));
    let image_gen_provider_raw = match conv.get("imageGenProviderId") {
        Some(v) if !v.is_null() => py_str(v),
        _ => match ov.get("imageGenProviderId") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => String::new(),
        },
    };
    let image_gen_provider_id = chars_prefix(py_strip(&image_gen_provider_raw), 256);

    let active_flow = if let Some(s) = conv.get("activeFlow").and_then(Value::as_str) {
        s.to_owned()
    } else if let Some(s) = ov.get("activeFlow").and_then(Value::as_str) {
        s.to_owned()
    } else {
        String::new()
    };
    let project_path = match conv.get("projectPath") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let auto_translate = if conv.get("autoTranslate").is_some_and(|v| !v.is_null()) {
        coerce_bool(
            conv.get("autoTranslate"),
            coerce_bool(ov.get("autoTranslate"), false),
        )
    } else {
        coerce_bool(ov.get("autoTranslate"), false)
    };
    let folder_id = match conv.get("folderId") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::Null,
    };
    let auto_apply = coerce_bool(
        conv.get("autoApply"),
        coerce_bool(ov.get("autoApply"), true),
    );
    let ui_lang = truthy_or(conv.get("uiLang"), ov.get("uiLang"))
        .cloned()
        .unwrap_or(Value::Null);
    let plan_mode = coerce_bool(conv.get("planMode"), coerce_bool(ov.get("planMode"), false));
    let delegate_mode = coerce_bool(
        conv.get("delegateMode"),
        coerce_bool(ov.get("delegateMode"), false),
    );
    let raw_disabled_tools = if conv.contains_key("disabledTools") {
        conv.get("disabledTools").cloned().unwrap_or(Value::Null)
    } else {
        ov.get("disabledTools").cloned().unwrap_or(Value::Null)
    };

    let mut out = Map::new();
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("preset".to_owned(), Value::String(model));
    out.insert(
        "modelRef".to_owned(),
        model_ref.map(Value::Object).unwrap_or(Value::Null),
    );
    out.insert(
        "preferredProviderId".to_owned(),
        Value::String(preferred_provider_id),
    );
    out.insert(
        "externalRuntime".to_owned(),
        external_runtime.unwrap_or(Value::Null),
    );
    out.insert("thinkingDepth".to_owned(), thinking_depth);
    out.insert("searchMode".to_owned(), search_mode);
    out.insert(
        "fetchEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("fetchEnabled"), false)),
    );
    out.insert(
        "codeExecEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("codeExecEnabled"), false)),
    );
    out.insert(
        "browserEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("browserEnabled"), false)),
    );
    out.insert(
        "desktopEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("desktopEnabled"), false)),
    );
    out.insert(
        "memoryEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("memoryEnabled"), true)),
    );
    out.insert(
        "schedulerEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("schedulerEnabled"), false)),
    );
    out.insert(
        "autopilotEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("autopilotEnabled"), false)),
    );
    out.insert(
        "imageGenEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("imageGenEnabled"), false)),
    );
    out.insert(
        "imageGenMode".to_owned(),
        Value::Bool(coerce_bool(conv.get("imageGenMode"), false)),
    );
    out.insert("imageGenModel".to_owned(), Value::String(image_gen_model));
    out.insert(
        "imageGenProviderId".to_owned(),
        Value::String(image_gen_provider_id),
    );
    out.insert("imageGenCount".to_owned(), json!(image_count));
    out.insert("imageGenAspect".to_owned(), Value::String(image_aspect));
    out.insert(
        "imageGenResolution".to_owned(),
        Value::String(image_resolution),
    );
    out.insert(
        "humanGuidanceEnabled".to_owned(),
        Value::Bool(coerce_bool(conv.get("humanGuidanceEnabled"), false)),
    );
    out.insert("activeFlow".to_owned(), Value::String(active_flow));
    out.insert("projectPath".to_owned(), project_path);
    out.insert(
        "projectPaths".to_owned(),
        list_copy_or_empty(conv.get("projectPaths")),
    );
    out.insert(
        "readOnlyPaths".to_owned(),
        list_copy_or_empty(conv.get("readOnlyPaths")),
    );
    out.insert("autoTranslate".to_owned(), Value::Bool(auto_translate));
    out.insert("folderId".to_owned(), folder_id);
    out.insert("autoApply".to_owned(), Value::Bool(auto_apply));
    out.insert("uiLang".to_owned(), ui_lang);
    out.insert("planMode".to_owned(), Value::Bool(plan_mode));
    out.insert("delegateMode".to_owned(), Value::Bool(delegate_mode));

    if let Some(cm) = truthy_or(conv.get("chatMode"), ov.get("chatMode")).and_then(Value::as_str) {
        let trimmed = py_strip(cm);
        if !trimmed.is_empty() {
            out.insert("chatMode".to_owned(), Value::String(trimmed.to_lowercase()));
        }
    }

    Ok(json!({
        "settings": Value::Object(out),
        "raw_disabled_tools": raw_disabled_tools,
    }))
}

// ═════════════════════════════════════════════════════════════════════════════
//  Domain 3: chat
// ═════════════════════════════════════════════════════════════════════════════

const VIDEO_ATTACHMENT_KEYS: &[&str] = &[
    "video_id",
    "name",
    "video_url",
    "poster",
    "duration_s",
    "width",
    "height",
    "fps",
    "frame_count",
    "avg_frame_bytes",
    "transcript",
    "transcript_status",
    "transcript_model",
    "storyboard",
    "storyboard_model",
];

fn op_extract_conv_ref_requests(payload: &Value) -> TailResult<Value> {
    let refs = opt_arr(payload, "conv_refs").unwrap_or(&[]);
    let mut out = Vec::new();
    for item in refs {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let ref_id = obj.get("id").cloned().unwrap_or_else(|| json!(""));
        if !py_truthy(&ref_id) {
            continue;
        }
        let title = obj.get("title").cloned().unwrap_or_else(|| json!(""));
        out.push(json!({"id": ref_id, "title": title}));
    }
    Ok(Value::Array(out))
}

fn op_extract_db_meta(payload: &Value) -> TailResult<Value> {
    let raw = payload.get("metadata");
    let Some(v) = raw else {
        return Ok(json!({"meta": {}, "error": Value::Null}));
    };
    if !py_truthy(v) {
        return Ok(json!({"meta": {}, "error": Value::Null}));
    }
    let Some(s) = v.as_str() else {
        return Ok(json!({
            "meta": {},
            "error": "the JSON object must be str, bytes or bytearray",
        }));
    };
    match serde_json::from_str::<Value>(s) {
        Ok(parsed) => Ok(json!({"meta": parsed, "error": Value::Null})),
        Err(err) => Ok(json!({"meta": {}, "error": err.to_string()})),
    }
}

fn op_running_checkpoint_verdict(payload: &Value) -> TailResult<Value> {
    let sharded = payload.get("sharded").is_some_and(py_truthy);
    if sharded {
        Ok(json!(["running", true]))
    } else {
        Ok(json!(["interrupted", false]))
    }
}

fn op_should_translate_source_lang(payload: &Value) -> TailResult<Value> {
    let source_lang = match payload.get("source_lang") {
        Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_owned(),
        _ => String::new(),
    };
    if !source_lang.is_empty() {
        let lower = source_lang.to_lowercase();
        let should = lower != "english" && lower != "en";
        return Ok(json!({
            "decided": true,
            "should_translate": should,
            "source_lang": source_lang,
        }));
    }
    Ok(json!({
        "decided": false,
        "should_translate": false,
        "source_lang": "",
    }))
}

fn op_extract_translate_model(payload: &Value) -> TailResult<Value> {
    let Some(usage) = opt_obj(payload, "usage") else {
        return Ok(Value::Null);
    };
    if let Some(disp) = usage.get("_dispatch").and_then(Value::as_object) {
        if let Some(m) = disp.get("model") {
            return Ok(m.clone());
        }
    }
    Ok(usage.get("model").cloned().unwrap_or(Value::Null))
}

fn apply_input_translation_stamp(
    user_msg: &mut Map<String, Value>,
    translated_text: Value,
    original_text: Option<&Value>,
    translate_model: Option<&Value>,
    translate_fail: Option<&Value>,
) {
    user_msg.insert("content".to_owned(), translated_text);
    if let Some(orig) = original_text.filter(|v| py_truthy(v)) {
        user_msg.insert("originalContent".to_owned(), orig.clone());
        user_msg.insert("_translateDone".to_owned(), Value::Bool(true));
        if let Some(model) = translate_model.filter(|v| py_truthy(v)) {
            user_msg.insert("_translateModel".to_owned(), model.clone());
        }
    } else if let Some(fail) = translate_fail.filter(|v| py_truthy(v)) {
        user_msg.insert("_translateFailed".to_owned(), fail.clone());
    }
}

fn op_stamp_input_translation(payload: &Value) -> TailResult<Value> {
    let mut user_msg = opt_obj(payload, "user_msg").cloned().unwrap_or_default();
    let translated_text = payload
        .get("translated_text")
        .cloned()
        .unwrap_or_else(|| json!(""));
    apply_input_translation_stamp(
        &mut user_msg,
        translated_text,
        payload.get("original_text"),
        payload.get("translate_model"),
        payload.get("translate_fail"),
    );
    Ok(Value::Object(user_msg))
}

fn op_needs_projection_translation(payload: &Value) -> TailResult<Value> {
    let Some(proj) = opt_obj(payload, "projection") else {
        return Ok(Value::Bool(false));
    };
    let is_str_content = proj.get("content").is_some_and(Value::is_string);
    let already_done = proj.get("_translateDone").is_some_and(py_truthy)
        || proj.get("originalContent").is_some_and(py_truthy)
        || proj.get("_translateFailed").is_some_and(py_truthy);
    Ok(Value::Bool(is_str_content && !already_done))
}

fn parse_frame_bytes(frame: &Map<String, Value>) -> TailResult<i64> {
    let raw = match frame.get("bytes") {
        Some(v) if py_truthy(v) => v,
        _ => return Ok(0),
    };
    py_int(raw).ok_or_else(|| {
        TailError::new("BadRequest", "Video frame bytes must be an integer")
            .with_field("field", json!("message"))
    })
}

fn sanitize_video_attachments_val(videos: &Value) -> TailResult<Vec<Value>> {
    let Some(arr) = videos.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for v in arr {
        let Some(v_obj) = v.as_object() else {
            continue;
        };
        let mut entry = Map::new();
        for key in VIDEO_ATTACHMENT_KEYS {
            if let Some(val) = v_obj.get(*key) {
                entry.insert((*key).to_owned(), val.clone());
            }
        }
        if let Some(frames) = v_obj.get("frames").and_then(Value::as_array) {
            let mut clean_frames = Vec::new();
            for frame in frames {
                let Some(f_obj) = frame.as_object() else {
                    continue;
                };
                let Some(url) = f_obj.get("url").and_then(Value::as_str) else {
                    continue;
                };
                if !url.starts_with("/api/images/") {
                    continue;
                }
                let t = f_obj.get("t").cloned().unwrap_or_else(|| json!(0));
                let bytes = parse_frame_bytes(f_obj)?;
                clean_frames.push(json!({"url": url, "t": t, "bytes": bytes}));
            }
            entry.insert("frames".to_owned(), Value::Array(clean_frames));
        }
        out.push(Value::Object(entry));
    }
    Ok(out)
}

fn op_sanitize_video_attachments(payload: &Value) -> TailResult<Value> {
    let videos = payload.get("videos").unwrap_or(&Value::Null);
    Ok(Value::Array(sanitize_video_attachments_val(videos)?))
}

fn op_build_user_msg(payload: &Value) -> TailResult<Value> {
    let empty_map = Map::new();
    let msg_payload = opt_obj(payload, "payload").unwrap_or(&empty_map);
    let text = msg_payload
        .get("text")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let fallback_ts = payload.get("timestamp").and_then(py_int).unwrap_or(0);
    let timestamp = match msg_payload.get("timestamp") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => json!(fallback_ts),
    };

    let mut user_msg = Map::new();
    user_msg.insert("role".to_owned(), Value::String("user".to_owned()));
    user_msg.insert("content".to_owned(), text);
    user_msg.insert("timestamp".to_owned(), timestamp);

    if let Some(tr) = opt_obj(payload, "translation") {
        let translated_text = tr
            .get("translated_text")
            .cloned()
            .unwrap_or_else(|| json!(""));
        apply_input_translation_stamp(
            &mut user_msg,
            translated_text,
            tr.get("original_text"),
            tr.get("translate_model"),
            tr.get("translate_fail"),
        );
    }

    if let Some(msg_id) = msg_payload.get("_msgId").filter(|v| py_truthy(v)) {
        user_msg.insert("_msgId".to_owned(), msg_id.clone());
    }
    if let Some(images) = msg_payload.get("images").filter(|v| py_truthy(v)) {
        user_msg.insert("images".to_owned(), images.clone());
    }
    if let Some(attachments) = payload.get("attachments").filter(|v| py_truthy(v)) {
        user_msg.insert("attachments".to_owned(), attachments.clone());
    }
    if let Some(pdf_texts) = msg_payload.get("pdfTexts").filter(|v| py_truthy(v)) {
        user_msg.insert("pdfTexts".to_owned(), pdf_texts.clone());
    }
    if let Some(videos) = msg_payload.get("videos").filter(|v| py_truthy(v)) {
        let clean = sanitize_video_attachments_val(videos)?;
        user_msg.insert("videos".to_owned(), Value::Array(clean));
    }
    if let Some(quotes) = msg_payload.get("replyQuotes").filter(|v| py_truthy(v)) {
        user_msg.insert("replyQuotes".to_owned(), quotes.clone());
    }
    if let Some(conv_refs) = msg_payload.get("convRefs").filter(|v| py_truthy(v)) {
        user_msg.insert("convRefs".to_owned(), conv_refs.clone());
    }
    if let Some(ctx) = msg_payload.get("ctx").filter(|v| py_truthy(v)) {
        user_msg.insert("_ctx".to_owned(), ctx.clone());
    }
    if let Some(conv_ref_texts) = payload.get("conv_ref_texts").filter(|v| py_truthy(v)) {
        user_msg.insert("convRefTexts".to_owned(), conv_ref_texts.clone());
    }

    Ok(Value::Object(user_msg))
}

fn op_summarize_continue_checkpoint(payload: &Value) -> TailResult<Value> {
    let total_rounds = payload
        .get("total_rounds")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0) as usize;
    let kept_count = payload
        .get("kept_count")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0) as usize;
    let discarded_rounds = total_rounds.saturating_sub(kept_count);

    let assistant_contents = opt_arr(payload, "assistant_contents").unwrap_or(&[]);
    let parts: Vec<&str> = assistant_contents
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    let mut preserved_content = parts.join("\n\n");

    let original_content = payload
        .get("raw_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    if preserved_content.is_empty() && kept_count > 0 && !original_content.is_empty() {
        preserved_content = original_content.to_owned();
    }
    let original_content_len = original_content.chars().count();
    let preserved_content_len = preserved_content.chars().count();
    let discarded_content = original_content_len.saturating_sub(preserved_content_len);
    let discarded_content_text = if discarded_content > 0 {
        if let Some(tail) = original_content.strip_prefix(&preserved_content) {
            tail.trim_start_matches('\n').to_owned()
        } else {
            original_content.to_owned()
        }
    } else {
        String::new()
    };

    let thinkings = opt_arr(payload, "thinkings").unwrap_or(&[]);
    let preserved_thinking_chars: usize = thinkings
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.chars().count())
        .sum();
    let original_thinking = payload
        .get("raw_thinking")
        .and_then(Value::as_str)
        .unwrap_or("");
    let original_thinking_len = original_thinking.chars().count();
    let discarded_thinking = original_thinking_len.saturating_sub(preserved_thinking_chars);
    let discarded_thinking_text = if discarded_thinking > 0 {
        original_thinking.to_owned()
    } else {
        String::new()
    };

    Ok(json!({
        "discarded_rounds": discarded_rounds,
        "preserved_content": preserved_content,
        "preserved_thinking_chars": preserved_thinking_chars,
        "discarded_content": discarded_content,
        "discarded_content_text": discarded_content_text,
        "discarded_thinking": discarded_thinking,
        "discarded_thinking_text": discarded_thinking_text,
        "original_content_len": original_content_len,
        "original_thinking_len": original_thinking_len,
    }))
}

// ═════════════════════════════════════════════════════════════════════════════
//  Domain 4: proof
// ═════════════════════════════════════════════════════════════════════════════

const PROOF_MAX_EVIDENCE_ITEMS: usize = 40;
const PROOF_MAX_ROUNDS: usize = 32;
const PROOF_MAX_REASONS: usize = 16;
const PROOF_MAX_BUNDLE_BYTES: usize = 1_048_576;

const VERDICT_VALID: &str = "valid";
const VERDICT_PARTIAL: &str = "partial";
const VERDICT_TAMPERED: &str = "tampered";
const VERDICT_UNKNOWN_EVIDENCE: &str = "unknown_evidence";

fn proof_err(code: &str, message: impl Into<String>) -> TailError {
    TailError::new("ProofError", message).with_field("code", Value::String(code.to_owned()))
}

fn is_valid_digest(value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    let Some(hex_part) = s.strip_prefix("sha256:") else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_task_id(value: &Value) -> bool {
    value.as_str().is_some_and(|s| {
        let len = s.chars().count();
        (1..=128).contains(&len)
    })
}

fn is_opt_str_max(value: &Value, max_len: usize) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.chars().count() <= max_len,
        _ => false,
    }
}

fn validate_allowed_keys(
    obj: &Map<String, Value>,
    required: &[&str],
    allowed: &[&str],
    prefix: &str,
) -> Result<(), String> {
    let path = || {
        if prefix.is_empty() {
            "bundle".to_owned()
        } else {
            prefix.to_owned()
        }
    };
    for req in required {
        if !obj.contains_key(*req) {
            return Err(path());
        }
    }
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(path());
        }
    }
    Ok(())
}

fn join_path(prefix: &str, part: &str) -> String {
    if prefix.is_empty() {
        part.to_owned()
    } else {
        format!("{prefix}.{part}")
    }
}

fn validate_evidence_item(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.len() != 3 {
        return false;
    }
    let Some(kind) = obj.get("kind").and_then(Value::as_str) else {
        return false;
    };
    let Some(digest) = obj.get("digest") else {
        return false;
    };
    if !is_valid_digest(digest) {
        return false;
    }
    let Some(ref_obj) = obj.get("ref").and_then(Value::as_object) else {
        return false;
    };
    match kind {
        "turn_trace" => {
            if !ref_obj.contains_key("taskId")
                || !ref_obj
                    .keys()
                    .all(|k| matches!(k.as_str(), "taskId" | "attemptId"))
            {
                return false;
            }
            if !is_valid_task_id(&ref_obj["taskId"]) {
                return false;
            }
            if let Some(att) = ref_obj.get("attemptId") {
                if !is_opt_str_max(att, 128) {
                    return false;
                }
            }
            true
        }
        "request_round" => {
            if ref_obj.len() != 3
                || !ref_obj.contains_key("taskId")
                || !ref_obj.contains_key("roundNum")
                || !ref_obj.contains_key("turn")
            {
                return false;
            }
            if !is_valid_task_id(&ref_obj["taskId"]) {
                return false;
            }
            if !strict_int(&ref_obj["roundNum"]).is_some_and(|n| n >= 1) {
                return false;
            }
            if !ref_obj["turn"]
                .as_str()
                .is_some_and(|s| s.chars().count() <= 96)
            {
                return false;
            }
            true
        }
        "file_receipt" => ref_obj.len() == 1 && ref_obj.get("taskId").is_some_and(is_valid_task_id),
        _ => false,
    }
}

fn validate_proof_bundle_schema(bundle: &Value) -> Result<(), String> {
    let Some(obj) = bundle.as_object() else {
        return Err("bundle".to_owned());
    };
    const TOP_KEYS: &[&str] = &[
        "version",
        "bundleId",
        "owner",
        "assembledAt",
        "subject",
        "evidence",
        "verdicts",
        "coverage",
        "coverageReasons",
        "contentIncluded",
    ];
    validate_allowed_keys(obj, TOP_KEYS, TOP_KEYS, "")?;

    if strict_int(&obj["version"]) != Some(1) {
        return Err("version".to_owned());
    }
    if !is_valid_digest(&obj["bundleId"]) {
        return Err("bundleId".to_owned());
    }
    if !strict_int(&obj["owner"]).is_some_and(|n| n >= 1) {
        return Err("owner".to_owned());
    }
    if !strict_int(&obj["assembledAt"]).is_some_and(|n| n >= 0) {
        return Err("assembledAt".to_owned());
    }

    // subject
    let Some(subject) = obj["subject"].as_object() else {
        return Err("subject".to_owned());
    };
    validate_allowed_keys(
        subject,
        &["kind", "identity", "contentDigest"],
        &["kind", "identity", "contentDigest"],
        "subject",
    )?;
    if subject["kind"].as_str() != Some("turn") {
        return Err("subject.kind".to_owned());
    }
    if !is_valid_digest(&subject["contentDigest"]) {
        return Err("subject.contentDigest".to_owned());
    }
    let Some(identity) = subject["identity"].as_object() else {
        return Err("subject.identity".to_owned());
    };
    validate_allowed_keys(
        identity,
        &["taskId"],
        &["taskId", "turnId", "attemptId"],
        "subject.identity",
    )?;
    if !is_valid_task_id(&identity["taskId"]) {
        return Err("subject.identity.taskId".to_owned());
    }
    if let Some(tid) = identity.get("turnId") {
        if !is_opt_str_max(tid, 128) {
            return Err("subject.identity.turnId".to_owned());
        }
    }
    if let Some(aid) = identity.get("attemptId") {
        if !is_opt_str_max(aid, 128) {
            return Err("subject.identity.attemptId".to_owned());
        }
    }

    // evidence
    let Some(evidence) = obj["evidence"].as_array() else {
        return Err("evidence".to_owned());
    };
    if evidence.len() > PROOF_MAX_EVIDENCE_ITEMS {
        return Err("evidence".to_owned());
    }
    for (idx, item) in evidence.iter().enumerate() {
        if !validate_evidence_item(item) {
            return Err(format!("evidence.{idx}"));
        }
    }

    // verdicts
    let Some(verdicts) = obj["verdicts"].as_object() else {
        return Err("verdicts".to_owned());
    };
    validate_allowed_keys(verdicts, &["task"], &["task"], "verdicts")?;
    let Some(task) = verdicts["task"].as_object() else {
        return Err("verdicts.task".to_owned());
    };
    const TASK_KEYS: &[&str] = &["status", "finishReason", "errorKind", "model", "usage"];
    validate_allowed_keys(task, TASK_KEYS, TASK_KEYS, "verdicts.task")?;
    if !task["status"]
        .as_str()
        .is_some_and(|s| s.chars().count() <= 32)
    {
        return Err("verdicts.task.status".to_owned());
    }
    if !is_opt_str_max(&task["finishReason"], 64) {
        return Err("verdicts.task.finishReason".to_owned());
    }
    if !is_opt_str_max(&task["errorKind"], 64) {
        return Err("verdicts.task.errorKind".to_owned());
    }
    if !is_opt_str_max(&task["model"], 256) {
        return Err("verdicts.task.model".to_owned());
    }
    if !matches!(task["usage"], Value::Null | Value::Object(_)) {
        return Err("verdicts.task.usage".to_owned());
    }

    // coverage
    if !matches!(obj["coverage"].as_str(), Some("full") | Some("partial")) {
        return Err("coverage".to_owned());
    }

    // coverageReasons
    let Some(reasons) = obj["coverageReasons"].as_array() else {
        return Err("coverageReasons".to_owned());
    };
    if reasons.len() > PROOF_MAX_REASONS {
        return Err("coverageReasons".to_owned());
    }
    for (idx, reason) in reasons.iter().enumerate() {
        let p = format!("coverageReasons.{idx}");
        let Some(robj) = reason.as_object() else {
            return Err(p);
        };
        validate_allowed_keys(robj, &["evidence", "reason"], &["evidence", "reason"], &p)?;
        if !matches!(
            robj["evidence"].as_str(),
            Some("turn_trace") | Some("request_round") | Some("file_receipt")
        ) {
            return Err(join_path(&p, "evidence"));
        }
        if !matches!(
            robj["reason"].as_str(),
            Some("expired") | Some("unavailable") | Some("read-error") | Some("round-cap")
        ) {
            return Err(join_path(&p, "reason"));
        }
    }

    // contentIncluded
    if !obj["contentIncluded"].is_boolean() {
        return Err("contentIncluded".to_owned());
    }

    Ok(())
}

fn op_proof_canonical_json(payload: &Value) -> TailResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(py_json_dumps(val, true, false, true)))
}

fn op_proof_sha256_digest(payload: &Value) -> TailResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(sha256_json_digest(val)))
}

fn op_proof_bundle_id(payload: &Value) -> TailResult<Value> {
    let val = payload.get("bundle").unwrap_or(&Value::Null);
    Ok(Value::String(sha256_json_digest(val)))
}

fn op_proof_limit(payload: &Value) -> TailResult<Value> {
    let name = opt_str(payload, "name").unwrap_or("");
    let val = match name {
        "maxEvidenceItems" => PROOF_MAX_EVIDENCE_ITEMS as i64,
        "maxRounds" => PROOF_MAX_ROUNDS as i64,
        "maxReasons" => PROOF_MAX_REASONS as i64,
        "maxBundleBytes" => PROOF_MAX_BUNDLE_BYTES as i64,
        _ => return Err(TailError::key(name)),
    };
    Ok(json!(val))
}

fn op_proof_validate_bundle(payload: &Value) -> TailResult<Value> {
    let bundle = payload.get("bundle").unwrap_or(&Value::Null);
    validate_proof_bundle_schema(bundle).map_err(|field| {
        proof_err(
            "proof_contract",
            format!("Invalid proof bundle field: {field}"),
        )
    })?;
    Ok(Value::Bool(true))
}

fn validate_proof_owner(value: Option<&Value>) -> TailResult<i64> {
    let owner = value.and_then(strict_int).unwrap_or(0);
    if owner < 1 {
        return Err(proof_err(
            "proof_owner",
            "Proof assembly requires a positive owner",
        ));
    }
    Ok(owner)
}

fn op_proof_validate_owner(payload: &Value) -> TailResult<Value> {
    let owner = validate_proof_owner(payload.get("owner_user_id"))?;
    Ok(json!(owner))
}

fn file_receipt_fact_val(task_id: &str, metadata: &Map<String, Value>) -> Option<Value> {
    if !metadata.contains_key("modifiedFileList") && !metadata.contains_key("modifiedFiles") {
        return None;
    }
    let modified_files = metadata
        .get("modifiedFiles")
        .cloned()
        .unwrap_or(Value::Null);
    let modified_file_list = match metadata.get("modifiedFileList") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::Array(Vec::new()),
    };
    Some(json!({
        "taskId": task_id,
        "modifiedFiles": modified_files,
        "modifiedFileList": modified_file_list,
    }))
}

fn op_proof_file_receipt_fact(payload: &Value) -> TailResult<Value> {
    let task_id = opt_str(payload, "task_id").unwrap_or("");
    let empty = Map::new();
    let metadata = opt_obj(payload, "metadata").unwrap_or(&empty);
    Ok(file_receipt_fact_val(task_id, metadata).unwrap_or(Value::Null))
}

fn op_proof_round_projection(payload: &Value) -> TailResult<Value> {
    let Some(raw) = opt_obj(payload, "payload") else {
        return Err(TailError::type_err("round payload must be a dict"));
    };
    let empty_arr = Value::Array(Vec::new());
    let messages = match raw.get("messages") {
        Some(v) if py_truthy(v) => v,
        _ => &empty_arr,
    };
    let tools = match raw.get("tools") {
        Some(v) if py_truthy(v) => v,
        _ => &empty_arr,
    };
    let msg_count = match messages {
        Value::Array(a) => a.len(),
        Value::Object(m) => m.len(),
        Value::String(s) => s.chars().count(),
        _ => 0,
    };
    let mut proj = Map::new();
    for (k, v) in raw {
        if matches!(k.as_str(), "messages" | "tools" | "rawArchives") {
            continue;
        }
        proj.insert(k.clone(), v.clone());
    }
    proj.insert("messageCount".to_owned(), json!(msg_count));
    proj.insert(
        "messagesDigest".to_owned(),
        Value::String(sha256_json_digest(messages)),
    );
    proj.insert(
        "toolsDigest".to_owned(),
        Value::String(sha256_json_digest(tools)),
    );
    Ok(Value::Object(proj))
}

fn op_proof_extract_request_rounds(payload: &Value) -> TailResult<Value> {
    let Some(folded) = opt_obj(payload, "folded") else {
        return Ok(Value::Null);
    };
    if folded.get("readError").is_some_and(py_truthy)
        || !folded.get("eventsAvailable").is_some_and(py_truthy)
    {
        return Ok(Value::Null);
    }
    let Some(rows) = folded.get("requests").and_then(Value::as_array) else {
        return Ok(Value::Null);
    };
    let mut rounds = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            return Err(proof_err("proof_assembly", "Malformed request-round row"));
        };
        let Some(round_num) = row_obj.get("roundNum").and_then(strict_int) else {
            return Err(proof_err("proof_assembly", "Malformed request-round row"));
        };
        let turn = match row_obj.get("turn") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => String::new(),
        };
        rounds.push(json!({"roundNum": round_num, "turn": turn}));
    }
    Ok(Value::Array(rounds))
}

fn proof_optional_str(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::String(s.to_owned()),
        _ => Value::Null,
    }
}

fn proof_error_kind(error: Option<&Value>) -> Value {
    let Some(err) = error else {
        return Value::Null;
    };
    if let Some(obj) = err.as_object() {
        let kind = truthy_or(obj.get("kind"), obj.get("code"));
        return Value::String(match kind {
            Some(v) => chars_prefix(&py_str(v), 64),
            None => "error".to_owned(),
        });
    }
    if let Some(s) = err.as_str() {
        if !s.is_empty() {
            return Value::String("error".to_owned());
        }
    }
    Value::Null
}

fn op_proof_assemble_bundle(payload: &Value) -> TailResult<Value> {
    let owner_user_id = validate_proof_owner(payload.get("owner_user_id"))?;
    let task_id = opt_str(payload, "task_id").unwrap_or("");
    let assembled_at_ms = payload
        .get("assembled_at_ms")
        .and_then(py_int)
        .unwrap_or(0)
        .max(0);
    let max_rounds = match payload.get("max_rounds") {
        None | Some(Value::Null) => PROOF_MAX_ROUNDS,
        Some(v) => py_int(v).unwrap_or(PROOF_MAX_ROUNDS as i64).max(0) as usize,
    };

    let empty_map = Map::new();
    let snapshot = opt_obj(payload, "snapshot").unwrap_or(&empty_map);
    let metadata = snapshot
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let mut reasons: Vec<Value> = Vec::new();
    let mut evidence: Vec<Value> = Vec::new();

    // Turn Trace
    let trace_doc = opt_obj(payload, "trace_document");
    match trace_doc {
        None => reasons.push(json!({"evidence": "turn_trace", "reason": "unavailable"})),
        Some(doc) => {
            let doc_val = Value::Object(doc.clone());
            evidence.push(json!({
                "kind": "turn_trace",
                "ref": {"taskId": task_id},
                "digest": sha256_json_digest(&doc_val),
            }));
        }
    }

    // Request Inspector rounds
    match opt_arr(payload, "round_rows") {
        None => reasons.push(json!({"evidence": "request_round", "reason": "unavailable"})),
        Some(round_rows) => {
            if round_rows.len() > max_rounds {
                reasons.push(json!({"evidence": "request_round", "reason": "round-cap"}));
            }
            let digests = opt_arr(payload, "round_digests").unwrap_or(&[]);
            for (idx, row) in round_rows.iter().take(max_rounds).enumerate() {
                let digest = digests.get(idx).and_then(Value::as_str);
                match digest {
                    None => {
                        reasons.push(json!({"evidence": "request_round", "reason": "read-error"}))
                    }
                    Some(d) => {
                        let round_num = row.get("roundNum").cloned().unwrap_or_else(|| json!(0));
                        let turn = row
                            .get("turn")
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new()));
                        evidence.push(json!({
                            "kind": "request_round",
                            "ref": {
                                "taskId": task_id,
                                "roundNum": round_num,
                                "turn": turn,
                            },
                            "digest": d,
                        }));
                    }
                }
            }
        }
    }

    // File receipts
    match file_receipt_fact_val(task_id, metadata) {
        None => reasons.push(json!({"evidence": "file_receipt", "reason": "unavailable"})),
        Some(fact) => evidence.push(json!({
            "kind": "file_receipt",
            "ref": {"taskId": task_id},
            "digest": sha256_json_digest(&fact),
        })),
    }

    reasons.truncate(PROOF_MAX_REASONS);
    evidence.truncate(PROOF_MAX_EVIDENCE_ITEMS);

    let identity = json!({
        "taskId": task_id,
        "turnId": proof_optional_str(trace_doc.and_then(|d| d.get("turnId"))),
        "attemptId": proof_optional_str(trace_doc.and_then(|d| d.get("attemptId"))),
    });
    let content_str = match snapshot.get("content") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let thinking_str = match snapshot.get("thinking") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let content_digest = sha256_json_digest(&json!({
        "content": content_str,
        "thinking": thinking_str,
    }));
    let status_str = match snapshot.get("status") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let usage_val = match metadata.get("usage") {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => Value::Null,
    };
    let coverage = if reasons.is_empty() {
        "full"
    } else {
        "partial"
    };

    let mut bundle_map = Map::new();
    bundle_map.insert("version".to_owned(), json!(1));
    bundle_map.insert("owner".to_owned(), json!(owner_user_id));
    bundle_map.insert("assembledAt".to_owned(), json!(assembled_at_ms));
    bundle_map.insert(
        "subject".to_owned(),
        json!({
            "kind": "turn",
            "identity": identity,
            "contentDigest": content_digest,
        }),
    );
    bundle_map.insert("evidence".to_owned(), Value::Array(evidence));
    bundle_map.insert(
        "verdicts".to_owned(),
        json!({
            "task": {
                "status": status_str,
                "finishReason": proof_optional_str(metadata.get("finishReason")),
                "errorKind": proof_error_kind(snapshot.get("error")),
                "model": proof_optional_str(metadata.get("model")),
                "usage": usage_val,
            }
        }),
    );
    bundle_map.insert("coverage".to_owned(), Value::String(coverage.to_owned()));
    bundle_map.insert("coverageReasons".to_owned(), Value::Array(reasons));
    bundle_map.insert("contentIncluded".to_owned(), Value::Bool(false));

    let bid = sha256_json_digest(&Value::Object(bundle_map.clone()));
    bundle_map.insert("bundleId".to_owned(), Value::String(bid));
    let bundle = Value::Object(bundle_map);
    validate_proof_bundle_schema(&bundle).map_err(|field| {
        proof_err(
            "proof_contract",
            format!("Invalid proof bundle field: {field}"),
        )
    })?;
    Ok(bundle)
}

fn verify_result(verdict: &str, scope: &str, checks: Value, reasons: Vec<Value>) -> Value {
    json!({
        "verdict": verdict,
        "verificationScope": scope,
        "checks": checks,
        "reasons": reasons,
    })
}

fn initial_verify_checks() -> Value {
    json!({
        "schema": false,
        "bundleId": false,
        "evidence": {
            "matched": 0,
            "mismatched": [],
            "unavailable": [],
        },
    })
}

fn op_proof_verify_structural(payload: &Value) -> TailResult<Value> {
    let has_resolver = get_bool(payload, "has_resolver", false);
    let scope = if has_resolver { "full" } else { "structural" };
    let mut checks = initial_verify_checks();

    let Some(bundle_obj) = opt_obj(payload, "bundle") else {
        return Ok(json!({
            "done": true,
            "result": verify_result(VERDICT_TAMPERED, scope, checks, vec![json!("schema-invalid")]),
        }));
    };
    let bundle_val = Value::Object(bundle_obj.clone());
    if let Err(field) = validate_proof_bundle_schema(&bundle_val) {
        let msg = format!("schema-invalid:Invalid proof bundle field: {field}");
        return Ok(json!({
            "done": true,
            "result": verify_result(VERDICT_TAMPERED, scope, checks, vec![json!(msg)]),
        }));
    }
    checks["schema"] = Value::Bool(true);

    let mut without_id = bundle_obj.clone();
    without_id.remove("bundleId");
    let expected_id = sha256_json_digest(&Value::Object(without_id));
    if bundle_obj.get("bundleId").and_then(Value::as_str) != Some(expected_id.as_str()) {
        return Ok(json!({
            "done": true,
            "result": verify_result(VERDICT_TAMPERED, scope, checks, vec![json!("bundle-id-mismatch")]),
        }));
    }
    checks["bundleId"] = Value::Bool(true);

    if has_resolver {
        return Ok(json!({"done": false, "result": Value::Null}));
    }

    let result = if bundle_obj.get("coverage").and_then(Value::as_str) == Some("partial") {
        verify_result(
            VERDICT_PARTIAL,
            scope,
            checks,
            vec![json!("assembly-partial")],
        )
    } else {
        verify_result(VERDICT_VALID, scope, checks, Vec::new())
    };
    Ok(json!({"done": true, "result": result}))
}

fn op_proof_verify_finalize(payload: &Value) -> TailResult<Value> {
    let Some(bundle_obj) = opt_obj(payload, "bundle") else {
        return Err(TailError::type_err("bundle must be a dict"));
    };
    let evidence = bundle_obj
        .get("evidence")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let recomputed = opt_arr(payload, "recomputed_digests").unwrap_or(&[]);

    let mut matched: u64 = 0;
    let mut mismatched: Vec<Value> = Vec::new();
    let mut unavailable: Vec<Value> = Vec::new();

    for (idx, item) in evidence.iter().enumerate() {
        let ref_val = item.get("ref").cloned().unwrap_or(Value::Null);
        let expected_digest = item.get("digest").and_then(Value::as_str);
        match recomputed.get(idx) {
            None | Some(Value::Null) => unavailable.push(ref_val),
            Some(val) if val.as_str() != expected_digest => mismatched.push(ref_val),
            Some(_) => matched += 1,
        }
    }

    let checks = json!({
        "schema": true,
        "bundleId": true,
        "evidence": {
            "matched": matched,
            "mismatched": mismatched,
            "unavailable": unavailable,
        },
    });
    if !checks["evidence"]["mismatched"]
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        return Ok(verify_result(
            VERDICT_TAMPERED,
            "full",
            checks,
            vec![json!("evidence-mismatch")],
        ));
    }
    if !checks["evidence"]["unavailable"]
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        return Ok(verify_result(
            VERDICT_UNKNOWN_EVIDENCE,
            "full",
            checks,
            vec![json!("evidence-unavailable")],
        ));
    }
    if bundle_obj.get("coverage").and_then(Value::as_str) == Some("partial") {
        return Ok(verify_result(
            VERDICT_PARTIAL,
            "full",
            checks,
            vec![json!("assembly-partial")],
        ));
    }
    Ok(verify_result(VERDICT_VALID, "full", checks, Vec::new()))
}

// ═════════════════════════════════════════════════════════════════════════════
//  Domain 5: response_surfaces
// ═════════════════════════════════════════════════════════════════════════════

fn provider_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("valid regex"))
}

fn connection_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.-]{1,128}$").expect("valid regex"))
}

fn parse_iso_datetime_with_tz(raw: &str) -> bool {
    let normalized = raw.replace('Z', "+00:00");
    if DateTime::parse_from_rfc3339(&normalized).is_ok() {
        return true;
    }
    // Python 3.12 datetime.fromisoformat also accepts space separator and +HHMM / +HH offsets.
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%dT%H:%M:%S%#z",
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
    ] {
        if DateTime::parse_from_str(&normalized, fmt).is_ok() {
            return true;
        }
    }
    // Validate date+time with +HH or -HH two-digit timezone suffix (Python 3.11+).
    if normalized.len() > 3 {
        let split_at = normalized.len() - 3;
        if normalized.is_char_boundary(split_at) {
            let (dt_part, tz_part) = normalized.split_at(split_at);
            let tz_bytes = tz_part.as_bytes();
            if (tz_bytes[0] == b'+' || tz_bytes[0] == b'-')
                && tz_bytes[1].is_ascii_digit()
                && tz_bytes[2].is_ascii_digit()
            {
                let sep = dt_part.find(['T', 't', ' ']);
                if let Some(pos) = sep {
                    let (d, t) = dt_part.split_at(pos);
                    let t = &t[1..];
                    if NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok()
                        && (NaiveTime::parse_from_str(t, "%H:%M:%S%.f").is_ok()
                            || NaiveTime::parse_from_str(t, "%H:%M:%S").is_ok()
                            || NaiveTime::parse_from_str(t, "%H:%M").is_ok())
                    {
                        return true;
                    }
                } else if NaiveDateTime::parse_from_str(dt_part, "%Y-%m-%dT%H:%M:%S%.f").is_ok() {
                    return true;
                }
            }
        }
    }
    false
}

fn validate_surface_semantics_impl(payload: &Map<String, Value>) -> TailResult<()> {
    let blocks = payload
        .get("blocks")
        .and_then(Value::as_array)
        .ok_or_else(|| TailError::key("blocks"))?;

    if let Some(layout_val) = payload.get("layout").filter(|v| py_truthy(v)) {
        let groups = layout_val
            .as_object()
            .and_then(|m| m.get("groups"))
            .and_then(Value::as_array)
            .ok_or_else(|| TailError::key("groups"))?;
        let mut group_ids = HashSet::new();
        let mut selected = Vec::new();
        let mut selected_set = HashSet::new();
        let mut any_empty_group = false;
        for g in groups {
            let g_obj = g
                .as_object()
                .ok_or_else(|| TailError::type_err("group must be dict"))?;
            let gid = g_obj.get("id").ok_or_else(|| TailError::key("id"))?;
            group_ids.insert(py_json_dumps(gid, true, false, true));
            let g_blocks = g_obj
                .get("blocks")
                .and_then(Value::as_array)
                .ok_or_else(|| TailError::key("blocks"))?;
            if g_blocks.is_empty() {
                any_empty_group = true;
            }
            for k in g_blocks {
                let encoded = py_json_dumps(k, true, false, true);
                selected.push(encoded.clone());
                selected_set.insert(encoded);
            }
        }
        let mut block_ids = HashSet::new();
        for b in blocks {
            let bid = b
                .as_object()
                .and_then(|m| m.get("id"))
                .ok_or_else(|| TailError::key("id"))?;
            block_ids.insert(py_json_dumps(bid, true, false, true));
        }
        if groups.is_empty()
            || group_ids.len() != groups.len()
            || any_empty_group
            || selected_set.len() != selected.len()
            || selected_set != block_ids
        {
            return Err(TailError::value(
                "Layout must place every block exactly once in unique nonempty groups",
            ));
        }
    }

    for block in blocks {
        let b_obj = block
            .as_object()
            .ok_or_else(|| TailError::type_err("block must be dict"))?;
        let b_type = b_obj.get("type").and_then(Value::as_str).unwrap_or("");
        let item_key = match b_type {
            "metric_grid" => Some("items"),
            "workflow" => Some("steps"),
            _ => None,
        };
        if let Some(key) = item_key {
            let items = b_obj
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| TailError::key(key))?;
            let mut ids = HashSet::new();
            for v in items {
                let vid = v
                    .as_object()
                    .and_then(|m| m.get("id"))
                    .ok_or_else(|| TailError::key("id"))?;
                ids.insert(py_json_dumps(vid, true, false, true));
            }
            if items.is_empty() || ids.len() != items.len() {
                return Err(TailError::value(
                    "Surface item identities must be unique and nonempty",
                ));
            }
        }
        if b_type != "resource_panel" || !b_obj.contains_key("snapshot") {
            continue;
        }
        let snapshot = b_obj
            .get("snapshot")
            .and_then(Value::as_object)
            .ok_or_else(|| TailError::type_err("snapshot must be dict"))?;
        let fetched_at = snapshot.get("fetchedAt").and_then(Value::as_str);
        if !fetched_at.is_some_and(parse_iso_datetime_with_tz) {
            return Err(TailError::value(
                "Resource snapshot needs an explicit timestamp with timezone",
            ));
        }
        let rows = snapshot
            .get("rows")
            .and_then(Value::as_array)
            .ok_or_else(|| TailError::key("rows"))?;
        let mut row_ids = HashSet::new();
        for row in rows {
            let rid = row
                .as_object()
                .and_then(|m| m.get("id"))
                .ok_or_else(|| TailError::key("id"))?;
            row_ids.insert(py_json_dumps(rid, true, false, true));
        }
        if row_ids.len() != rows.len() {
            return Err(TailError::value("Duplicate resource row identity"));
        }
        for row in rows {
            let Some(r_obj) = row.as_object() else {
                continue;
            };
            for field in ["total", "allocated", "available", "pending"] {
                if let Some(val) = r_obj.get(field) {
                    if val.is_null() {
                        continue;
                    }
                    let num = match val {
                        Value::Number(n) => n.as_f64(),
                        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                        _ => return Err(TailError::type_err("quantity must be numeric")),
                    };
                    if num.is_some_and(|x| x < 0.0) {
                        return Err(TailError::value("Resource quantities cannot be negative"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn op_rs_validate_semantics(payload: &Value) -> TailResult<Value> {
    let Some(obj) = opt_obj(payload, "payload") else {
        return Err(TailError::type_err("payload must be a dict"));
    };
    validate_surface_semantics_impl(obj)?;
    Ok(Value::Bool(true))
}

fn op_rs_validate_scope_shape(payload: &Value) -> TailResult<Value> {
    let Some(scope) = opt_obj(payload, "scope") else {
        return Err(TailError::permission("Owned surface context required"));
    };
    if scope.len() == 2
        && scope.contains_key("conversationId")
        && scope.contains_key("turnId")
        && scope
            .values()
            .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        return Ok(Value::Bool(true));
    }
    Err(TailError::permission("Owned surface context required"))
}

fn validate_resource_quantity(val: &Value, field: &str) -> TailResult<()> {
    match val {
        Value::Null => Ok(()),
        Value::Number(n) => {
            let Some(f) = n.as_f64() else {
                return Err(TailError::value(format!("Invalid {field} quantity")));
            };
            if !f.is_finite() || !(-1_000_000_000_000.0..=1_000_000_000_000.0).contains(&f) {
                return Err(TailError::value(format!("Out-of-range {field} quantity")));
            }
            Ok(())
        }
        _ => Err(TailError::value(format!("Invalid {field} quantity type"))),
    }
}

fn op_rs_build_resource_snapshot(payload: &Value) -> TailResult<Value> {
    let Some(catalog) = opt_obj(payload, "catalog") else {
        return Err(TailError::type_err("catalog must be a dict"));
    };
    let fetched_at =
        opt_str(payload, "fetched_at").ok_or_else(|| TailError::value("missing fetched_at"))?;
    if fetched_at.chars().count() > 64 {
        return Err(TailError::value("fetchedAt exceeds maxLength"));
    }
    let queues = catalog
        .get("queues")
        .and_then(Value::as_array)
        .ok_or_else(|| TailError::key("queues"))?;

    let mut rows = Vec::new();
    let mut identities = HashSet::new();

    for queue in queues {
        let q_obj = queue
            .as_object()
            .ok_or_else(|| TailError::type_err("queue must be dict"))?;
        let q_name = q_obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| TailError::key("name"))?;
        if q_name.chars().count() > 1000 {
            return Err(TailError::value("queue name exceeds maxLength"));
        }
        let resources = q_obj
            .get("resources")
            .and_then(Value::as_array)
            .ok_or_else(|| TailError::key("resources"))?;
        for resource in resources {
            let r_obj = resource
                .as_object()
                .ok_or_else(|| TailError::type_err("resource must be dict"))?;
            let kind = r_obj
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| TailError::key("kind"))?;
            let r_name = r_obj
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| TailError::key("name"))?;
            let unit = r_obj
                .get("unit")
                .and_then(Value::as_str)
                .ok_or_else(|| TailError::key("unit"))?;

            let key = format!("{q_name}\0{kind}\0{r_name}\0{unit}");
            let identity = format!("resource-{}", &sha256_hex(key.as_bytes())[..32]);
            if !identities.insert(identity.clone()) {
                return Err(TailError::value(
                    "Provider returned duplicate resource identities",
                ));
            }
            if !matches!(kind, "gpu" | "cpu" | "memory" | "storage" | "other") {
                return Err(TailError::value(format!("Invalid resource kind: {kind}")));
            }
            if r_name.chars().count() > 1000 || unit.chars().count() > 32 {
                return Err(TailError::value("Resource field exceeds maxLength"));
            }
            let total = r_obj.get("total").ok_or_else(|| TailError::key("total"))?;
            let allocated = r_obj
                .get("allocated")
                .ok_or_else(|| TailError::key("allocated"))?;
            let available = r_obj
                .get("available")
                .ok_or_else(|| TailError::key("available"))?;
            validate_resource_quantity(total, "total")?;
            validate_resource_quantity(allocated, "allocated")?;
            validate_resource_quantity(available, "available")?;

            let mut row = Map::new();
            row.insert("id".to_owned(), Value::String(identity));
            row.insert("queue".to_owned(), Value::String(q_name.to_owned()));
            row.insert("kind".to_owned(), Value::String(kind.to_owned()));
            row.insert("name".to_owned(), Value::String(r_name.to_owned()));
            row.insert("unit".to_owned(), Value::String(unit.to_owned()));
            row.insert("total".to_owned(), total.clone());
            row.insert("allocated".to_owned(), allocated.clone());
            row.insert("available".to_owned(), available.clone());
            if let Some(pending) = r_obj.get("pending") {
                validate_resource_quantity(pending, "pending")?;
                row.insert("pending".to_owned(), pending.clone());
            }
            rows.push(Value::Object(row));
        }
    }

    let snapshot = json!({
        "fetchedAt": fetched_at,
        "rows": rows,
    });
    let wrapper = json!({
        "version": 1,
        "title": "Resources",
        "blocks": [{
            "type": "resource_panel",
            "id": "resources",
            "title": "Resources",
            "provider": "catalog",
            "snapshot": snapshot.clone(),
        }],
    });
    if let Some(w_obj) = wrapper.as_object() {
        validate_surface_semantics_impl(w_obj)?;
    }
    Ok(snapshot)
}

fn op_rs_filter_native_providers(payload: &Value) -> TailResult<Value> {
    let native = opt_arr(payload, "native").unwrap_or(&[]);
    let re = provider_id_regex();
    let mut names: Vec<String> = native
        .iter()
        .filter_map(Value::as_str)
        .filter(|n| re.is_match(n))
        .map(ToOwned::to_owned)
        .collect();
    names.sort();
    names.dedup();
    Ok(Value::Array(
        names.into_iter().map(|id| json!({"id": id})).collect(),
    ))
}

fn op_rs_validate_read_resources_args(payload: &Value) -> TailResult<Value> {
    let valid_provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .is_some_and(|p| provider_id_regex().is_match(p));
    if !valid_provider {
        return Err(
            TailError::new("BadRequest", "Invalid provider").with_field("field", json!("provider"))
        );
    }
    let has_connection = get_bool(payload, "has_connection", false);
    let has_queue = get_bool(payload, "has_queue", false);
    if !has_connection && has_queue {
        return Err(TailError::new(
            "BadRequest",
            "Queue resources require an explicit connection",
        )
        .with_field("field", json!("connection")));
    }
    Ok(Value::Bool(true))
}

fn op_rs_mcp_filter_tools(payload: &Value) -> TailResult<Value> {
    let rows = opt_arr(payload, "rows").unwrap_or(&[]);
    let empty = Map::new();
    let safety = opt_obj(payload, "safety").unwrap_or(&empty);
    let filtered: Vec<Value> = rows
        .iter()
        .filter(|row| {
            let Some(obj) = row.as_object() else {
                return false;
            };
            let tool_ok = matches!(
                obj.get("tool_name").and_then(Value::as_str),
                Some("compute_catalog") | Some("get_queue_resource")
            );
            let ns_ok = obj
                .get("namespaced_name")
                .and_then(Value::as_str)
                .is_some_and(|ns| safety.get(ns) == Some(&Value::Bool(true)));
            tool_ok && ns_ok
        })
        .cloned()
        .collect();
    Ok(Value::Array(filtered))
}

fn op_rs_mcp_extract_providers(payload: &Value) -> TailResult<Value> {
    let rows = opt_arr(payload, "rows").unwrap_or(&[]);
    let re = provider_id_regex();
    let mut values = Vec::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let server_name = obj.get("server_name").cloned().unwrap_or(Value::Null);
        if obj.get("tool_name").and_then(Value::as_str) == Some("get_queue_resource") {
            values.push(json!({
                "id": "queue",
                "connection": server_name,
                "requiresQueue": true,
            }));
            continue;
        }
        let declared = obj
            .get("openai_def")
            .and_then(Value::as_object)
            .and_then(|d| d.get("function"))
            .and_then(Value::as_object)
            .and_then(|f| f.get("parameters"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("properties"))
            .and_then(Value::as_object)
            .and_then(|props| props.get("provider"))
            .and_then(Value::as_object);
        let choices: Vec<Value> = match declared {
            Some(decl) => match decl.get("enum") {
                Some(Value::Array(arr)) => arr.clone(),
                Some(_) => Vec::new(),
                None => vec![decl.get("const").cloned().unwrap_or(Value::Null)],
            },
            None => Vec::new(),
        };
        for provider in choices {
            if let Some(p) = provider.as_str() {
                if re.is_match(p) {
                    values.push(json!({
                        "id": p,
                        "connection": server_name.clone(),
                    }));
                }
            }
        }
    }
    Ok(Value::Array(values))
}

fn op_rs_mcp_select_tool(payload: &Value) -> TailResult<Value> {
    let Some(connection) = payload.get("connection").and_then(Value::as_str) else {
        return Err(TailError::permission("Invalid compute connection"));
    };
    if !connection_id_regex().is_match(connection) {
        return Err(TailError::permission("Invalid compute connection"));
    }
    let queue_val = payload.get("queue");
    let has_queue = queue_val.is_some_and(|v| !v.is_null());
    let operation = if has_queue {
        "get_queue_resource"
    } else {
        "compute_catalog"
    };
    if has_queue {
        let valid_queue = queue_val
            .and_then(Value::as_str)
            .is_some_and(|q| !py_strip(q).is_empty() && q.chars().count() <= 256);
        if !valid_queue {
            return Err(TailError::new("BadRequest", "Explicit queue name required")
                .with_field("field", json!("queue")));
        }
    }
    let rows = opt_arr(payload, "rows").unwrap_or(&[]);
    let selected: Vec<&Map<String, Value>> = rows
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("server_name").and_then(Value::as_str) == Some(connection)
                && row.get("tool_name").and_then(Value::as_str) == Some(operation)
        })
        .collect();
    if selected.len() != 1 {
        return Err(TailError::permission(
            "Read-only compute catalog unavailable",
        ));
    }
    let namespaced_name = selected[0]
        .get("namespaced_name")
        .and_then(Value::as_str)
        .ok_or_else(|| TailError::key("namespaced_name"))?;
    let arguments = if has_queue {
        json!({
            "queue": queue_val.cloned().unwrap_or(Value::Null),
            "include_apps": false,
        })
    } else {
        json!({
            "provider": payload.get("provider").cloned().unwrap_or(Value::Null),
        })
    };
    Ok(json!({
        "operation": operation,
        "namespaced_name": namespaced_name,
        "arguments": arguments,
    }))
}

fn op_rs_mcp_validate_catalog_result(payload: &Value) -> TailResult<Value> {
    let raw = payload.get("value").unwrap_or(&Value::Null);
    let parsed = if let Some(s) = raw.as_str() {
        serde_json::from_str::<Value>(s).map_err(|e| TailError::value(e.to_string()))?
    } else {
        raw.clone()
    };
    let is_queue = opt_bool(payload, "is_queue").unwrap_or(false);
    if is_queue {
        return Ok(parsed);
    }
    let provider = opt_str(payload, "provider").unwrap_or("");
    let ok = parsed.as_object().is_some_and(|obj| {
        obj.get("ok") != Some(&Value::Bool(false))
            && obj.get("provider").and_then(Value::as_str) == Some(provider)
    });
    if !ok {
        return Err(TailError::value("Invalid compute catalog result"));
    }
    Ok(parsed)
}

// ═════════════════════════════════════════════════════════════════════════════
//  Unit Tests
// ═════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    fn call(op: &str, payload: Value) -> TailResult<Value> {
        let mut state = State::default();
        dispatch(&mut state, op, &payload).expect("op should be registered")
    }

    #[test]
    fn op_names_and_dispatch_are_in_sync() {
        let mut state = State::default();
        let mut seen = HashSet::new();
        for &op in OP_NAMES {
            assert!(seen.insert(op), "duplicate op {op}");
            assert!(
                op.starts_with("task_replay.")
                    || op.starts_with("conv_config.")
                    || op.starts_with("chat.")
                    || op.starts_with("proof.")
                    || op.starts_with("response_surfaces."),
                "invalid prefix for {op}"
            );
            assert!(
                dispatch(&mut state, op, &json!({})).is_some(),
                "OP_NAMES entry {op} not handled by dispatch"
            );
        }
        assert!(dispatch(&mut state, "unknown.op", &json!({})).is_none());
    }

    #[test]
    fn task_replay_cursors_and_bounded_pages() {
        assert_eq!(
            call("task_replay.safe_replay_cursor", json!({"value": -4})).unwrap(),
            0
        );
        assert_eq!(
            call("task_replay.safe_replay_cursor", json!({"value": "12"})).unwrap(),
            12
        );
        assert_eq!(
            call("task_replay.safe_replay_cursor", json!({"value": 3.8})).unwrap(),
            3
        );
        assert_eq!(
            call("task_replay.safe_replay_cursor", json!({"value": "bad"})).unwrap(),
            0
        );

        assert_eq!(
            call(
                "task_replay.sse_last_event_id_to_cursor",
                json!({"value": "0"})
            )
            .unwrap(),
            1
        );
        assert_eq!(
            call(
                "task_replay.sse_last_event_id_to_cursor",
                json!({"value": ""})
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            call(
                "task_replay.sse_resume_serviceable",
                json!({"last_event_id": 39, "base_cursor": 40, "next_cursor": 43})
            )
            .unwrap(),
            true
        );
        assert_eq!(
            call(
                "task_replay.sse_resume_serviceable",
                json!({"last_event_id": 43, "base_cursor": 40, "next_cursor": 43})
            )
            .unwrap(),
            false
        );

        let full = json!({
            "format": TASK_REPLAY_FORMAT,
            "ok": true,
            "events": [
                {"type": "progress", "seq": 40},
                {"type": "progress", "seq": 41},
                {"type": "done", "seq": 42},
            ],
            "next_cursor": 43,
            "status": "done",
            "done": true,
            "cursor": {"requested": 0, "next": 43, "reset": true},
            "result": {"answer": "complete"},
            "finishedAt": 123,
        });
        let page = call(
            "task_replay.project_bounded_replay_payload",
            json!({"payload": full, "max_events": 2, "max_event_bytes": 10000}),
        )
        .unwrap();
        assert_eq!(page["next_cursor"], 42);
        assert_eq!(page["caught_up"], false);
        assert_eq!(page["done"], false);
        assert!(page.get("result").is_none());
        assert!(page.get("finishedAt").is_none());
    }

    #[test]
    fn task_replay_inspector_and_persistence_projection() {
        let ev = json!({
            "type": "messages_snapshot",
            "roundNum": 2,
            "kind": "request",
            "turn": "root",
            "model": "test",
            "prefixLen": 1,
            "messageCount": 4,
            "toolsCount": 2,
            "contextManifest": {"private": "x"},
            "newMessages": [
                {
                    "role": "assistant",
                    "tool_calls": [{"function": {"name": "read_file"}}],
                    "content": [{"type": "tool_use", "name": "inspect"}],
                }
            ]
        });
        let res = call(
            "task_replay.project_request_inspector_event",
            json!({"event": ev}),
        )
        .unwrap();
        assert_eq!(res["projected"], true);
        assert!(res["event"].get("contextManifest").is_none());
        assert_eq!(
            res["event"]["newMessages"][0]["tool_calls"][0]["name"],
            "read_file"
        );

        let bad_bool = json!({
            "type": "messages_snapshot",
            "prefixLen": 1,
            "messageCount": true,
            "toolsCount": 2,
        });
        let res2 = call(
            "task_replay.project_request_inspector_event",
            json!({"event": bad_bool}),
        )
        .unwrap();
        assert_eq!(res2["projected"], false);

        let elided = call(
            "task_replay.elide_tool_round",
            json!({
                "item": {
                    "toolCallId": "c1",
                    "toolContent": "x".repeat(5000),
                    "results": [{"output": "y".repeat(5000), "exitCode": 0}],
                },
                "stub_snapshot": Value::Null,
            }),
        )
        .unwrap();
        assert_eq!(elided["clone"]["_persistCompacted"], true);
        assert!(elided["reclaimed"].as_i64().unwrap() > 8000);
        assert_eq!(elided["clone"]["results"][0]["exitCode"], 0);
    }

    #[test]
    fn conv_config_resolution_and_legacy_presets() {
        assert_eq!(
            call(
                "conv_config.canonicalise_model_id",
                json!({"value": "opus"})
            )
            .unwrap(),
            "aws.claude-opus-4.7"
        );
        assert_eq!(
            call(
                "conv_config.extract_legacy_thinking_depth",
                json!({"value": "high"})
            )
            .unwrap(),
            "high"
        );
        assert_eq!(
            call(
                "conv_config.parse_active_flow",
                json!({"value": "builtin:autopilot", "builtins": ["autopilot"]})
            )
            .unwrap(),
            json!(["autopilot", ""])
        );
        assert_eq!(
            call(
                "conv_config.resolve_auto_translate",
                json!({"sources": [{"autoTranslate": null}, {"autoTranslate": 1}]})
            )
            .unwrap(),
            true
        );

        let cfg_res = call(
            "conv_config.resolve_config",
            json!({
                "conv_settings": {
                    "model": "gemini-4-neon-high",
                    "modelRef": {"creator_id": "google", "model_id": "gemini-4-neon-high"},
                    "preferredProviderId": "prov_1",
                    "externalRuntime": {"runtime": "acp", "subscription": "antigravity"},
                },
                "overrides": {},
                "server_defaults": {},
                "is_active": false,
                "flow_builtins": ["autopilot"],
                "experiment_blocks": ["cache", "tools"],
            }),
        )
        .unwrap();
        let cfg = &cfg_res["config"];
        assert_eq!(cfg["externalRuntime"]["subscription"], "antigravity");
        assert_eq!(cfg["modelRef"], Value::Null);
        assert_eq!(cfg["preferredProviderId"], "");
        assert_eq!(cfg["routing"], json!({}));

        let settings_res = call(
            "conv_config.resolve_settings",
            json!({
                "conv_settings": {
                    "model": "max",
                    "imageGenCount": 999,
                    "imageGenAspect": "bad",
                    "imageGenResolution": "2k",
                },
                "overrides": {},
            }),
        )
        .unwrap();
        let st = &settings_res["settings"];
        assert_eq!(st["model"], "aws.claude-opus-4.7");
        assert_eq!(st["thinkingDepth"], "max");
        assert_eq!(st["imageGenCount"], 16);
        assert_eq!(st["imageGenAspect"], "1:1");
        assert_eq!(st["imageGenResolution"], "2K");
    }

    #[test]
    fn chat_video_sanitize_and_continue_summary() {
        let videos = call(
            "chat.sanitize_video_attachments",
            json!({
                "videos": [{
                    "video_id": "v1",
                    "evil_extra": "drop",
                    "frames": [
                        {"url": "/api/images/x.jpg", "t": 1.0, "bytes": 100},
                        {"url": "https://evil.example/x.jpg", "t": 2.0},
                    ]
                }]
            }),
        )
        .unwrap();
        assert_eq!(videos[0]["video_id"], "v1");
        assert!(videos[0].get("evil_extra").is_none());
        assert_eq!(videos[0]["frames"].as_array().unwrap().len(), 1);

        let bad_frame = call(
            "chat.sanitize_video_attachments",
            json!({"videos": [{"frames": [{"url": "/api/images/x.jpg", "bytes": "bad"}]}]}),
        );
        assert_eq!(bad_frame.unwrap_err().error_type, "BadRequest");

        let summary = call(
            "chat.summarize_continue_checkpoint",
            json!({
                "assistant_contents": ["step 1", "step 2"],
                "thinkings": ["t1"],
                "raw_content": "step 1\n\nstep 2\n\ntrailing prose",
                "raw_thinking": "t1 extra",
                "total_rounds": 3,
                "kept_count": 2,
            }),
        )
        .unwrap();
        assert_eq!(summary["discarded_rounds"], 1);
        assert_eq!(summary["preserved_content"], "step 1\n\nstep 2");
        assert_eq!(summary["discarded_content_text"], "trailing prose");
        assert_eq!(summary["discarded_thinking_text"], "t1 extra");
    }

    #[test]
    fn proof_assemble_validate_and_verify() {
        let trace = json!({"version": 1, "taskId": "task-1", "spans": []});
        let bundle = call(
            "proof.assemble_bundle",
            json!({
                "task_id": "task-1",
                "owner_user_id": 42,
                "assembled_at_ms": 1727000000000_i64,
                "max_rounds": 32,
                "snapshot": {
                    "status": "done",
                    "content": "final answer",
                    "thinking": "reasoning",
                    "error": null,
                    "metadata": {
                        "finishReason": "stop",
                        "model": "kimi-k3",
                        "usage": {"input_tokens": 10},
                        "modifiedFiles": 0,
                        "modifiedFileList": [],
                    },
                },
                "trace_document": trace,
                "round_rows": [],
                "round_digests": [],
            }),
        )
        .unwrap();
        assert_eq!(bundle["coverage"], "full");
        assert!(call("proof.validate_bundle", json!({"bundle": bundle.clone()})).is_ok());

        let structural = call(
            "proof.verify_structural",
            json!({"bundle": bundle.clone(), "has_resolver": false}),
        )
        .unwrap();
        assert_eq!(structural["done"], true);
        assert_eq!(structural["result"]["verdict"], "valid");

        // Tamper without resealing
        let mut tampered = bundle.clone();
        tampered["verdicts"]["task"]["status"] = json!("error");
        let check = call(
            "proof.verify_structural",
            json!({"bundle": tampered, "has_resolver": true}),
        )
        .unwrap();
        assert_eq!(check["done"], true);
        assert_eq!(check["result"]["verdict"], "tampered");

        // Bool owner rejected
        let bad_owner = call("proof.validate_owner", json!({"owner_user_id": true}));
        assert_eq!(bad_owner.unwrap_err().error_type, "ProofError");
    }

    #[test]
    fn response_surfaces_snapshot_and_semantics() {
        let snap = call(
            "response_surfaces.build_resource_snapshot",
            json!({
                "catalog": {
                    "provider": "test",
                    "queues": [{
                        "name": "training",
                        "resources": [{
                            "kind": "gpu",
                            "name": "H200",
                            "unit": "count",
                            "total": 8,
                            "allocated": 8,
                            "available": 0,
                        }],
                    }],
                },
                "fetched_at": "2026-01-01T00:00:00+00:00",
            }),
        )
        .unwrap();
        assert_eq!(snap["rows"][0]["available"], 0);
        assert!(snap["rows"][0].get("pending").is_none());

        let dup_layout = call(
            "response_surfaces.validate_semantics",
            json!({
                "payload": {
                    "blocks": [{"id": "one", "type": "notice"}],
                    "layout": {"groups": [{"id": "g", "blocks": ["one", "one"]}]},
                }
            }),
        );
        assert!(dup_layout.unwrap_err().message.contains("exactly once"));

        let mcp_sel = call(
            "response_surfaces.mcp_select_tool",
            json!({
                "connection": "capacity",
                "provider": "queue",
                "queue": "root.training",
                "rows": [{
                    "server_name": "capacity",
                    "tool_name": "get_queue_resource",
                    "namespaced_name": "mcp__capacity__get_queue_resource",
                }],
            }),
        )
        .unwrap();
        assert_eq!(mcp_sel["operation"], "get_queue_resource");
        assert_eq!(mcp_sel["arguments"]["include_apps"], false);
    }

    #[test]
    fn task_replay_all_remaining_ops() {
        assert_eq!(
            call(
                "task_replay.attempt_evidence_reference",
                json!({"ref": {"taskId": "t1", "sequence": 7}})
            )
            .unwrap(),
            json!(["t1", 7])
        );
        assert_eq!(
            call(
                "task_replay.attempt_evidence_reference",
                json!({"ref": {"taskId": "t1", "sequence": true}})
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            call(
                "task_replay.attempt_evidence_reference",
                json!({"ref": {"taskId": "", "sequence": 0}})
            )
            .unwrap(),
            Value::Null
        );

        assert_eq!(
            call(
                "task_replay.usage_transient_keys",
                json!({"keys": ["prompt_tokens", "_wire_fp", "_wire_custom", "_dispatch"]})
            )
            .unwrap(),
            json!(["_wire_fp", "_wire_custom"])
        );
        assert_eq!(
            call("task_replay.trim_tool_round_drop_keys", json!({"status": "running", "keys": ["_partialOutput", "_toolResultPublicationClosed"]})).unwrap(),
            json!(["_toolResultPublicationClosed"])
        );
        assert_eq!(
            call(
                "task_replay.trim_tool_round_drop_keys",
                json!({"status": "done", "keys": ["_partialOutput", "_partialOutputTruncated"]})
            )
            .unwrap(),
            json!(["_partialOutput", "_partialOutputTruncated"])
        );
        assert_eq!(
            call(
                "task_replay.string_payload_chars",
                json!({"value": {"a": "界界", "b": ["abc", 123]}})
            )
            .unwrap(),
            5
        );

        let sparse_handle = json!({"summary": "Launched", "items": [{"agents": [{"id": "a1", "role": "coder", "objective": "fix"}]}]});
        let stub_res = call(
            "task_replay.swarm_stub_snapshot",
            json!({
                "tool_name": "spawn_agents",
                "has_existing_agents": false,
                "raw_content": sparse_handle.to_string(),
            }),
        )
        .unwrap();
        assert_eq!(stub_res["needs_observation"], false);
        assert_eq!(stub_res["snapshot"]["agents"][0]["id"], "a1");
        assert_eq!(stub_res["snapshot"]["version"], 0);

        let needs_obs = call(
            "task_replay.swarm_stub_snapshot",
            json!({
                "tool_name": "spawn_agents",
                "has_existing_agents": false,
                "raw_content": "not json",
            }),
        )
        .unwrap();
        assert_eq!(needs_obs["needs_observation"], true);

        let sf = call(
            "task_replay.elide_string_field",
            json!({"value": "x".repeat(5000)}),
        )
        .unwrap();
        assert_eq!(sf["changed"], true);
        assert!(sf["reclaimed"].as_i64().unwrap() > 4500);
        let rp = call(
            "task_replay.elide_results_payloads",
            json!({"results": [{"output": "y".repeat(5000), "ok": true}]}),
        )
        .unwrap();
        assert_eq!(rp["changed"], true);
        assert_eq!(rp["results"][0]["ok"], true);

        let clean_msg = json!({"role": "user", "content": "hi"});
        assert_eq!(
            call(
                "task_replay.project_message_for_window",
                json!({"message": clean_msg})
            )
            .unwrap()["changed"],
            false
        );
        let fat_msg = json!({
            "role": "assistant",
            "content": "done",
            "usage": {"prompt_tokens": 1, "_wire_fp": [1, 2]},
            "toolRounds": [{"roundNum": 1}],
            "_liveLastRoundUsage": {"usage": {"_wire_x": 1, "in": 2}},
        });
        let proj_msg = call(
            "task_replay.project_message_for_window",
            json!({"message": fat_msg}),
        )
        .unwrap();
        assert_eq!(proj_msg["changed"], true);
        assert_eq!(proj_msg["message"]["_trimmed"], true);
        assert_eq!(proj_msg["message"]["_trimmedToolRoundCount"], 1);
        assert!(proj_msg["message"]["usage"].get("_wire_fp").is_none());
        assert!(proj_msg["message"]["_liveLastRoundUsage"]["usage"]
            .get("_wire_x")
            .is_none());

        assert_eq!(
            call(
                "task_replay.page_frames_sequences",
                json!({"seqs": [null, 45], "next_cursor": 46})
            )
            .unwrap(),
            json!([44, 45])
        );
        let mem_win = call(
            "task_replay.task_memory_window",
            json!({
                "first_seq": 10, "snapshot_len": 5, "event_base_seq": 10, "event_next_seq": 15,
                "status": "done", "visible_cursor": 12, "delivery_revoked": false,
                "terminal_persistence_pending": false, "cursor": 10,
            }),
        )
        .unwrap();
        assert_eq!(mem_win["run_status"], "running");
        assert_eq!(mem_win["done"], false);
        assert_eq!(mem_win["next_cursor"], 12);
        assert_eq!(mem_win["end"], 2);

        let plan = call("task_replay.public_task_view_plan", json!({
            "keys": ["id", "_secret", "events_lock", "config", "messages", "events"],
            "config_keys": ["model", "_mcpCache"],
            "has_messages": true,
            "messages_len": 3,
            "has_events": true,
            "events_meta": {"first_seq": 4, "snapshot_len": 2, "event_base_seq": 4, "event_next_seq": 6},
        })).unwrap();
        assert_eq!(plan["keep_keys"], json!(["id"]));
        assert_eq!(plan["config_keep_keys"], json!(["model"]));
        assert_eq!(plan["msg_count"], 3);
        assert_eq!(
            plan["event_replay"],
            json!({"retained_count": 2, "base_cursor": 4, "next_cursor": 6})
        );

        assert_eq!(
            call(
                "task_replay.http_status",
                json!({"is_dict": true, "ok": true, "error": null})
            )
            .unwrap(),
            200
        );
        assert_eq!(
            call(
                "task_replay.http_status",
                json!({"is_dict": true, "ok": false, "error": "not_found"})
            )
            .unwrap(),
            404
        );
        assert_eq!(
            call(
                "task_replay.http_status",
                json!({"is_dict": false, "ok": null, "error": null})
            )
            .unwrap(),
            500
        );
        assert_eq!(
            call(
                "task_replay.terminal_event_type",
                json!({"status": "aborted"})
            )
            .unwrap(),
            "aborted"
        );
        assert!(call(
            "task_replay.terminal_event_type",
            json!({"status": "running"})
        )
        .is_err());

        let schema = call(
            "task_replay.response_schema",
            json!({
                "missing": false, "live": true, "run_statuses": ["running", "done"],
                "event_types": ["delta"], "event_schema": {},
            }),
        )
        .unwrap();
        assert!(schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("taskId")));
    }

    #[test]
    fn conv_config_and_chat_additional_edge_cases() {
        assert_eq!(
            call(
                "conv_config.resolve_translate_target",
                json!({"sources": [{}, {"uiLang": "ja"}]})
            )
            .unwrap(),
            "Japanese"
        );
        assert_eq!(
            call(
                "conv_config.resolve_translate_target",
                json!({"sources": [{"uiLang": "unknown"}]})
            )
            .unwrap(),
            "Chinese"
        );
        assert_eq!(
            call(
                "conv_config.target_lang_code",
                json!({"target_name": "English"})
            )
            .unwrap(),
            "en"
        );
        assert_eq!(
            call(
                "conv_config.target_lang_code",
                json!({"target_name": "Mars"})
            )
            .unwrap(),
            "zh"
        );
        assert_eq!(
            call(
                "conv_config.parse_active_flow",
                json!({"value": "builtin:nope", "builtins": ["autopilot"]})
            )
            .unwrap(),
            json!(["", ""])
        );

        assert_eq!(
            call("chat.running_checkpoint_verdict", json!({"sharded": true})).unwrap(),
            json!(["running", true])
        );
        assert_eq!(
            call("chat.running_checkpoint_verdict", json!({"sharded": false})).unwrap(),
            json!(["interrupted", false])
        );
        assert_eq!(
            call("chat.extract_db_meta", json!({"metadata": "{\"k\":1}"})).unwrap(),
            json!({"meta": {"k": 1}, "error": null})
        );
        assert!(
            call("chat.extract_db_meta", json!({"metadata": "{bad"})).unwrap()["error"].is_string()
        );
        assert_eq!(
            call(
                "chat.should_translate_source_lang",
                json!({"source_lang": "en"})
            )
            .unwrap(),
            json!({"decided": true, "should_translate": false, "source_lang": "en"})
        );
        assert_eq!(
            call(
                "chat.extract_translate_model",
                json!({"usage": {"_dispatch": {"model": "m1"}, "model": "m2"}})
            )
            .unwrap(),
            "m1"
        );
        assert_eq!(
            call(
                "chat.needs_projection_translation",
                json!({"projection": {"content": "hello", "_translateDone": true}})
            )
            .unwrap(),
            false
        );
        let msg = call("chat.build_user_msg", json!({
            "payload": {"text": "hi", "_msgId": "m1", "ctx": {"k": 1}},
            "timestamp": 12345,
            "translation": {"translated_text": "hello", "original_text": "hi", "translate_model": "t1", "translate_fail": null},
        })).unwrap();
        assert_eq!(msg["content"], "hello");
        assert_eq!(msg["originalContent"], "hi");
        assert_eq!(msg["_msgId"], "m1");
        assert_eq!(msg["_ctx"], json!({"k": 1}));
    }

    #[test]
    fn proof_and_response_surfaces_edge_cases() {
        assert_eq!(
            call("proof.limit", json!({"name": "maxRounds"})).unwrap(),
            32
        );
        assert_eq!(
            call("proof.limit", json!({"name": "nope"}))
                .unwrap_err()
                .error_type,
            "KeyError"
        );

        assert_eq!(
            call(
                "proof.file_receipt_fact",
                json!({"task_id": "t1", "metadata": {}})
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            call(
                "proof.file_receipt_fact",
                json!({"task_id": "t1", "metadata": {"modifiedFileList": []}})
            )
            .unwrap(),
            json!({"taskId": "t1", "modifiedFiles": null, "modifiedFileList": []})
        );

        let proj = call("proof.round_projection", json!({
            "payload": {"roundNum": 1, "messages": [{"role": "user"}], "tools": [], "rawArchives": ["secret"]}
        })).unwrap();
        assert!(proj.get("messages").is_none());
        assert!(proj.get("rawArchives").is_none());
        assert_eq!(proj["messageCount"], 1);
        assert!(proj["messagesDigest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));

        assert_eq!(
            call(
                "proof.extract_request_rounds",
                json!({"folded": {"eventsAvailable": false, "requests": []}})
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            call(
                "proof.extract_request_rounds",
                json!({"folded": {"eventsAvailable": true, "requests": [{"roundNum": true}]}})
            )
            .unwrap_err()
            .error_type,
            "ProofError"
        );

        let fin_unknown = call("proof.verify_finalize", json!({
            "bundle": {"coverage": "full", "evidence": [{"ref": {"taskId": "t1"}, "digest": "sha256:aaa"}]},
            "recomputed_digests": [null],
        })).unwrap();
        assert_eq!(fin_unknown["verdict"], "unknown_evidence");

        let fin_tampered = call(
            "proof.verify_finalize",
            json!({
                "bundle": {"coverage": "partial", "evidence": [
                    {"ref": {"taskId": "t1"}, "digest": "sha256:aaa"},
                    {"ref": {"taskId": "t2"}, "digest": "sha256:bbb"},
                ]},
                "recomputed_digests": [null, "sha256:ccc"],
            }),
        )
        .unwrap();
        assert_eq!(fin_tampered["verdict"], "tampered");

        assert!(call(
            "response_surfaces.validate_scope_shape",
            json!({"scope": {"conversationId": "c", "turnId": "t"}})
        )
        .is_ok());
        assert_eq!(
            call(
                "response_surfaces.validate_scope_shape",
                json!({"scope": {"conversationId": "c", "turnId": "t", "projectPath": "/x"}})
            )
            .unwrap_err()
            .error_type,
            "PermissionError"
        );
        assert_eq!(
            call(
                "response_surfaces.filter_native_providers",
                json!({"native": ["b", "a", "bad!", "a"]})
            )
            .unwrap(),
            json!([{"id": "a"}, {"id": "b"}])
        );
        assert_eq!(
            call(
                "response_surfaces.validate_read_resources_args",
                json!({"provider": "test", "has_connection": false, "has_queue": true})
            )
            .unwrap_err()
            .error_type,
            "BadRequest"
        );
        let filtered = call(
            "response_surfaces.mcp_filter_tools",
            json!({
                "rows": [
                    {"tool_name": "compute_catalog", "namespaced_name": "n1"},
                    {"tool_name": "compute_catalog", "namespaced_name": "n2"},
                    {"tool_name": "write_op", "namespaced_name": "n3"},
                ],
                "safety": {"n1": true, "n2": false, "n3": true},
            }),
        )
        .unwrap();
        assert_eq!(filtered.as_array().unwrap().len(), 1);
        assert_eq!(filtered[0]["namespaced_name"], "n1");
    }
}
