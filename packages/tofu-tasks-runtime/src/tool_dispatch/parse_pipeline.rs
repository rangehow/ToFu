//! Pure-Rust parse receipt/argument logic (`_parse.py`) and pipeline pure helpers (`_pipeline.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::crypto::py_json_dumps;
use crate::rpc::RpcError;
use crate::tool_dispatch::approval::fmt_commas;
use crate::tool_dispatch::ordering_reuse::ORDERED_STATE_TOOLS;

// ── _parse.py pure helpers ─────────────────────────────────────────────────

pub fn tool_round_arguments(payload: &Value) -> String {
    let raw_arguments = payload.get("raw_arguments").and_then(Value::as_str);
    let fn_args = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let json_repaired = payload
        .get("json_repaired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_repair_log = payload
        .get("has_repair_log")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(raw) = raw_arguments {
        if !json_repaired && !has_repair_log {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                if parsed.is_object() && parsed == fn_args {
                    return raw.to_string();
                }
            }
        }
    }
    if let Some(obj) = fn_args.as_object() {
        if obj.is_empty() {
            return "{}".to_string();
        }
    }
    py_json_dumps(&fn_args, false, false, false)
}

pub fn format_parse_rejection(payload: &Value) -> Value {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "malformed_entry" => {
            let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
            let shape = payload.get("shape").and_then(Value::as_str).unwrap_or("");
            let msg = format!(
                "[SYSTEM: TOOL CALL DID NOT RUN]\nThe provider returned tool_calls[{index}] as {shape}, but each entry must be an object. This malformed occurrence was isolated and not executed; any valid sibling calls continue normally."
            );
            json!({
                "display_name": "(malformed tool call)",
                "message": msg,
                "meta": {
                    "kind": "malformed_tool_call_shape",
                    "attempted": "",
                    "suggestions": [],
                    "drop_reason": "malformed_shape",
                }
            })
        }
        "malformed_function" => {
            let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
            let shape = payload.get("shape").and_then(Value::as_str).unwrap_or("");
            let msg = format!(
                "[SYSTEM: TOOL CALL DID NOT RUN]\nTool call {tc_id} had a `{shape}` function field; an object with name and arguments is required. This occurrence was isolated and not executed."
            );
            json!({
                "display_name": "(malformed tool call)",
                "message": msg,
                "meta": {
                    "kind": "malformed_tool_call_shape",
                    "attempted": "",
                    "suggestions": [],
                    "drop_reason": "malformed_shape",
                }
            })
        }
        "malformed_name" => {
            let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
            let shape = payload.get("shape").and_then(Value::as_str).unwrap_or("");
            let msg = format!(
                "[SYSTEM: TOOL CALL DID NOT RUN]\nTool call {tc_id} had a `{shape}` function name; a string is required. This occurrence was isolated and not executed."
            );
            json!({
                "display_name": "(malformed tool call)",
                "message": msg,
                "meta": {
                    "kind": "malformed_tool_call_shape",
                    "attempted": "",
                    "suggestions": [],
                    "drop_reason": "malformed_shape",
                }
            })
        }
        "invalid_caller" => {
            let tool_name = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let msg = format!(
                "[SYSTEM: ATTRIBUTED TOOL CALL DID NOT RUN]\nTool call `{tool_name}` carried an invalid caller authority envelope ({reason}). It was rejected instead of being promoted to a direct root call. Re-issue it with valid provider attribution."
            );
            json!({
                "message": msg,
                "meta": {
                    "kind": "invalid_tool_caller",
                    "attempted": tool_name,
                    "reason": reason,
                    "retryable": true,
                }
            })
        }
        "unavailable_env" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
            let recovery_hint = payload
                .get("recovery_hint")
                .and_then(Value::as_str)
                .unwrap_or("");
            let missing = payload
                .get("missing_capabilities")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            json!({
                "message": format!("Error: {message} {recovery_hint}"),
                "meta": {
                    "kind": "tool_unavailable",
                    "attempted": fn_name,
                    "suggestions": [],
                    "reason": "environment_capability_missing",
                    "missing_capabilities": missing,
                    "declared": false,
                    "executable": false,
                }
            })
        }
        "unavailable_mcp" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let msg = format!(
                "Error: `{fn_name}` was declared to the model but is not currently available in this task's live tool catalog and was NOT executed. The retained MCP declaration is not an execution grant. Connection, discovery, or permission state may have changed; restore availability before retrying, or use a currently available tool. This is not a fabricated tool name."
            );
            json!({
                "message": msg,
                "meta": {
                    "kind": "tool_unavailable",
                    "attempted": fn_name,
                    "suggestions": [],
                    "reason": "declared_without_live_authority",
                    "declared": true,
                    "executable": false,
                }
            })
        }
        "disabled_by_user" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let rule = payload
                .get("rule")
                .and_then(Value::as_str)
                .unwrap_or(fn_name);
            let msg = format!(
                "Error: `{fn_name}` is disabled in this conversation by the user (matched rule: `{rule}`) and was NOT executed. Its schema may remain declared earlier for prompt-cache stability, but execution authority is revoked. Do not retry calling it or search for workarounds unless the user re-enables it."
            );
            json!({
                "message": msg,
                "meta": {
                    "kind": "tool_unavailable",
                    "attempted": fn_name,
                    "suggestions": [],
                    "reason": "disabled_by_user",
                    "rule": rule,
                    "declared": true,
                    "executable": false,
                    "retryable": false,
                }
            })
        }
        "plan_mode_soft_revoked" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let msg = format!(
                "Error: `{fn_name}` is blocked in Plan Mode (read-only) and was NOT executed. Its schema remains frozen on the wire for prompt-cache stability, but mutations are disallowed until Plan Mode exits. Continue read-only exploration and present your <proposed_plan>."
            );
            json!({
                "message": msg,
                "meta": {
                    "kind": "plan_mode_blocked",
                    "attempted": fn_name,
                    "suggestions": [],
                    "reason": "plan_mode_read_only",
                    "declared": true,
                    "executable": false,
                    "retryable": false,
                }
            })
        }
        "dropped_artifact" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let fn_name_repr = payload
                .get("fn_name_repr")
                .and_then(Value::as_str)
                .unwrap_or("''");
            let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
            let drop_reason = payload
                .get("drop_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("missing");
            let why = match drop_reason {
                "internal_artifact" => format!(
                    "its function name {fn_name_repr} is an internal/proxy artefact (contains \":\" or starts with \"__\"), not a real tool"
                ),
                "malformed" => format!(
                    "its function name {fn_name_repr} was corrupted in transit (not alphanumeric — typically XML/HTML fragments from a broken stream)"
                ),
                _ => "its function name was EMPTY — a malformed streaming artefact, not a call you actually made".to_string(),
            };
            let msg = format!(
                "[SYSTEM: TOOL CALL DID NOT RUN]\nA tool call in your previous message was discarded without being executed: {why} (tool_call id={tc_id}). No result exists for it. This is NOT a tool-call limit — this harness has no per-turn tool-call cap, so do not stop or ask the user to re-prompt on that assumption. If you intended to call a tool, re-issue it now with an explicit name from the available tool list."
            );
            let display_name = if fn_name.is_empty() {
                "(unnamed tool call)"
            } else {
                fn_name
            };
            json!({
                "display_name": display_name,
                "message": msg,
                "meta": {
                    "kind": "dropped_artifact",
                    "attempted": fn_name,
                    "suggestions": [],
                    "drop_reason": drop_reason,
                }
            })
        }
        "rejection_meta" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            if let Some(h) = payload.get("hallucinated").filter(|v| !v.is_null()) {
                return h.clone();
            }
            let parse_error = payload
                .get("parse_error")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(ce) = payload.get("contract_error").and_then(Value::as_object) {
                return json!({
                    "kind": "tool_contract_invalid",
                    "tool": fn_name,
                    "code": ce.get("code").and_then(Value::as_str).unwrap_or(""),
                    "path": ce.get("path").and_then(Value::as_str).unwrap_or(""),
                    "reason": parse_error,
                    "retryable": ce.get("retryable").and_then(Value::as_bool).unwrap_or(false),
                });
            }
            if !parse_error.is_empty() {
                return json!({
                    "kind": "invalid_tool_arguments",
                    "tool": fn_name,
                    "reason": parse_error,
                    "retryable": true,
                });
            }
            Value::Null
        }
        _ => Value::Null,
    }
}

// ── _pipeline.py pure helpers ──────────────────────────────────────────────

pub const SEARCH_RESULTS_ACCUM_BYTES: usize = 200_000;
const SEARCH_RESULTS_FALLBACK_SEPARATOR: &str = "\n\n---\n\n";
const SEARCH_RESULTS_TRUNCATION_MARKER: &str =
    "\n… [search-result text truncated to fit the turn accumulator budget]";

pub fn truncate_to_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn search_results_append(payload: &Value) -> Vec<String> {
    let mut results: Vec<String> = payload
        .get("results")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(SEARCH_RESULTS_ACCUM_BYTES);
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        if let Some(pos) = results.iter().position(|r| r == text) {
            results.remove(pos);
        }
        results.push(text.to_string());
    }
    if results.is_empty() {
        return results;
    }
    let newest = results.last().unwrap();
    if newest.len() > max_bytes {
        let head_budget = max_bytes.saturating_sub(SEARCH_RESULTS_TRUNCATION_MARKER.len());
        let trunc = format!(
            "{}{SEARCH_RESULTS_TRUNCATION_MARKER}",
            truncate_to_utf8_bytes(newest, head_budget)
        );
        return vec![trunc];
    }
    let mut total: usize = results.iter().map(String::len).sum();
    while total > max_bytes && results.len() > 1 {
        total -= results.remove(0).len();
    }
    results
}

pub fn bounded_search_results_text(payload: &Value) -> String {
    let results: Vec<String> = payload
        .get("results")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    let separator = payload
        .get("separator")
        .and_then(Value::as_str)
        .unwrap_or(SEARCH_RESULTS_FALLBACK_SEPARATOR);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(SEARCH_RESULTS_ACCUM_BYTES);
    let sep_len = separator.len();
    let mut kept: Vec<String> = Vec::new();
    let mut total: usize = 0;
    for item in results.into_iter().rev() {
        let sep_cost = if kept.is_empty() { 0 } else { sep_len };
        let Some(room) = max_bytes.checked_sub(total + sep_cost) else {
            break;
        };
        if room == 0 {
            break;
        }
        let eff = if item.len() > room {
            if let Some(head_budget) = room.checked_sub(SEARCH_RESULTS_TRUNCATION_MARKER.len()) {
                if head_budget > 0 {
                    format!(
                        "{}{SEARCH_RESULTS_TRUNCATION_MARKER}",
                        truncate_to_utf8_bytes(&item, head_budget)
                    )
                } else {
                    truncate_to_utf8_bytes(&item, room).to_string()
                }
            } else {
                truncate_to_utf8_bytes(&item, room).to_string()
            }
        } else {
            item
        };
        total += sep_cost + eff.len();
        kept.push(eff);
    }
    kept.reverse();
    kept.join(separator)
}

pub fn screenshot_display_content(payload: &Value) -> Value {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let supports_vision = payload
        .get("supports_vision")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let empty_map = Map::new();
    let tc = payload
        .get("tool_content")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    if !model.is_empty() && !supports_vision {
        if let Some(cf) = tc
            .get("_no_vision_fallback")
            .filter(|v| !v.is_null() && v.as_str() != Some("") && v != &&Value::Bool(false))
        {
            let s = cf
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| cf.to_string());
            return json!({ "text": s, "no_vision": true });
        }
        return json!({
            "text": format!(
                "[Image not shown — the current model ({model}) has no vision support, so this image cannot be analyzed. Do not retry reading images; rely on text, code, and test output instead.]"
            ),
            "no_vision": true,
        });
    }
    let fallback = tc
        .get("_text_fallback")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Image captured.");
    json!({ "text": fallback, "no_vision": false })
}

pub fn build_screenshot_message(payload: &Value) -> Value {
    let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let tc = payload
        .get("tool_content")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    if let Some(replay_blocks) = tc.get("_modelReplayBlocks").and_then(Value::as_array) {
        let sources = tc
            .get("_modelReplaySources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return json!({
            "role": "tool",
            "tool_call_id": tc_id,
            "content": replay_blocks,
            "_modelImageSources": sources,
        });
    }
    let img_dicts: Vec<&Map<String, Value>> = match tc.get("images").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.iter().filter_map(Value::as_object).collect(),
        _ => vec![tc],
    };
    let mut blocks: Vec<Value> = Vec::with_capacity(img_dicts.len() + 1);
    for img in &img_dicts {
        let du = img.get("dataUrl").and_then(Value::as_str).unwrap_or("");
        let (media_type, b64_data) = if let Some(rest) = du.strip_prefix("data:") {
            if let Some((header, b64)) = rest.split_once(',') {
                let mime = header.split(';').next().unwrap_or("image/png");
                (mime.to_string(), b64)
            } else {
                let fmt = img.get("format").and_then(Value::as_str).unwrap_or("png");
                (format!("image/{fmt}"), du)
            }
        } else {
            let fmt = img.get("format").and_then(Value::as_str).unwrap_or("png");
            (format!("image/{fmt}"), du)
        };
        blocks.push(json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{media_type};base64,{b64_data}") },
        }));
    }
    let mut text_desc = tc
        .get("_text_fallback")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let fmt = tc.get("format").and_then(Value::as_str).unwrap_or("png");
            let orig_size = tc.get("originalSize").and_then(Value::as_i64).unwrap_or(0);
            let comp_size = tc.get("compressedSize").and_then(Value::as_i64).unwrap_or(0);
            let applied = tc
                .get("compressionApplied")
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false) && v != &json!(0));
            let size_info = if applied && orig_size != 0 {
                format!(
                    "{} → {} bytes (compressed)",
                    fmt_commas(orig_size),
                    fmt_commas(comp_size)
                )
            } else {
                format!("{} bytes", fmt_commas(comp_size))
            };
            format!(
                "📸 Screenshot captured ({fmt}, {size_info}). The image above shows the current visible area of the page. Analyze it visually."
            )
        });
    if img_dicts.len() > 1 {
        text_desc = format!("{} images loaded above.\n{text_desc}", img_dicts.len());
    }
    blocks.push(json!({ "type": "text", "text": text_desc }));
    json!({
        "role": "tool",
        "tool_call_id": tc_id,
        "content": blocks,
    })
}

pub fn mcp_image_blocks_for_model(payload: &Value) -> Value {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
    let max_bytes = payload
        .get("max_mcp_image_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(5 * 1024 * 1024) as usize;
    let payloads = payload
        .get("payloads")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut ref_by_ordinal: HashMap<usize, String> = HashMap::new();
    if let Some(refs) = payload.get("refs").and_then(Value::as_array) {
        for r in refs {
            if let Some(obj) = r.as_object() {
                if let Some(ord) = obj.get("sourceOrdinal").and_then(Value::as_u64) {
                    if let Some(att) = obj.get("attachmentId").and_then(Value::as_str) {
                        if !att.is_empty() {
                            ref_by_ordinal.insert(ord as usize, att.to_string());
                        }
                    }
                }
            }
        }
    }
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    for (ordinal, p) in payloads.iter().enumerate() {
        if let Some(att) = ref_by_ordinal.get(&ordinal) {
            blocks.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("tofu-media:{att}") },
            }));
            continue;
        }
        let data = p.get("data").and_then(Value::as_str).unwrap_or("");
        let compact: String = data.split_whitespace().collect();
        let mime = p
            .get("mimeType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("image/png");
        if (compact.len() * 3) / 4 <= max_bytes {
            blocks.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{compact}") },
            }));
        } else {
            blocks.push(json!({
                "type": "text",
                "text": format!("[tool image {ordinal} unavailable: media capture failed for call {call_id}]"),
            }));
        }
    }
    Value::Array(blocks)
}

pub fn declared_parallel_names(payload: &Value) -> Result<Value, RpcError> {
    let Some(cfg) = payload.get("cfg").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let Some(names_val) = cfg.get("parallel_tool_names") else {
        return Ok(Value::Null);
    };
    let Some(arr) = names_val.as_array() else {
        return Err(RpcError::value(
            "parallel_tool_names must be a list of unique non-empty tool names",
        ));
    };
    let mut seen: HashSet<&str> = HashSet::new();
    let mut names: Vec<&str> = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(RpcError::value(
                "parallel_tool_names must be a list of unique non-empty tool names",
            ));
        };
        if s.is_empty() || !seen.insert(s) {
            return Err(RpcError::value(
                "parallel_tool_names must be a list of unique non-empty tool names",
            ));
        }
        names.push(s);
    }
    let mut forbidden: HashSet<&str> = ORDERED_STATE_TOOLS.iter().copied().collect();
    for key in ["write_tools", "gateway_tool_names", "confirmation_tools"] {
        if let Some(a) = payload.get(key).and_then(Value::as_array) {
            for v in a {
                if let Some(s) = v.as_str() {
                    forbidden.insert(s);
                }
            }
        }
    }
    let mut invalid: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| forbidden.contains(n))
        .collect();
    invalid.sort();
    if !invalid.is_empty() {
        return Err(RpcError::value(format!(
            "parallel_tool_names may name only side-effect-free read tools; refused: {}",
            invalid.join(", ")
        )));
    }
    Ok(Value::Array(
        names.into_iter().map(|s| Value::String(s.into())).collect(),
    ))
}

pub fn qualified_call_predecessors(payload: &Value) -> Value {
    let admitted = payload
        .get("admitted")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let empty_map = Map::new();
    let predecessors = payload
        .get("predecessors")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let parallel_names: HashSet<&str> = payload
        .get("parallel_names")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut ordered_ids: Vec<String> = Vec::new();
    let mut barrier_ids: Vec<String> = Vec::new();
    let mut qualified = Map::new();
    for item in admitted {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let call_id = obj
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        let has_parse_error = obj
            .get("has_parse_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut inherited: Vec<String> = predecessors
            .get(&call_id)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let is_qual = parallel_names.contains(name) && !has_parse_error;
        if is_qual {
            inherited.extend(barrier_ids.iter().cloned());
        } else {
            inherited.extend(ordered_ids.iter().cloned());
        }
        let mut dedup: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for id in inherited {
            if seen.insert(id.clone()) {
                dedup.push(Value::String(id));
            }
        }
        qualified.insert(call_id.clone(), Value::Array(dedup));
        ordered_ids.push(call_id.clone());
        if !is_qual {
            barrier_ids.push(call_id);
        }
    }
    Value::Object(qualified)
}

pub fn collect_used_tool_call_ids(payload: &Value) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let exclude_trailing = payload
        .get("exclude_trailing_assistant")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut msg_limit = messages.len();
    if exclude_trailing && msg_limit > 0 {
        if let Some(last) = messages[msg_limit - 1].as_object() {
            let is_asst = last.get("role").and_then(Value::as_str) == Some("assistant");
            let has_tcs = last
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if is_asst && has_tcs {
                msg_limit -= 1;
            }
        }
    }
    for msg in &messages[..msg_limit] {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if let Some(tcid) = obj.get("tool_call_id").and_then(Value::as_str) {
            if !tcid.is_empty() {
                seen.insert(tcid.to_string());
            }
        }
        if let Some(tcs) = obj.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(id) = tc
                    .as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(Value::as_str)
                {
                    if !id.is_empty() {
                        seen.insert(id.to_string());
                    }
                }
            }
        }
    }
    if let Some(rids) = payload.get("round_call_ids").and_then(Value::as_array) {
        for r in rids {
            if let Some(s) = r.as_str() {
                if !s.is_empty() {
                    seen.insert(s.to_string());
                }
            }
        }
    }
    if let Some(rcpt) = payload.get("receipt_ids").and_then(Value::as_array) {
        for r in rcpt {
            if let Some(s) = r.as_str() {
                if !s.is_empty() {
                    seen.insert(s.to_string());
                }
            }
        }
    }
    let mut out: Vec<String> = seen.into_iter().collect();
    out.sort();
    out
}

pub fn missing_tool_result_spec(payload: &Value) -> Value {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
    let policy = payload.get("policy").and_then(Value::as_str).unwrap_or("");
    let effect = payload.get("execution_effect");
    let effect_matches = match effect {
        None | Some(Value::Null) => true,
        Some(Value::Object(m)) => m.get("recovery").and_then(Value::as_str) == Some(policy),
        _ => false,
    };
    let retryable = matches!(policy, "read_only" | "idempotent") && effect_matches;
    let next_action = if retryable {
        "The declared recovery policy permits retry through the normal tool gateway and its authorization checks. Continue independent authorized work if result collection fails again."
    } else {
        "Inspect the existing operation status or durable receipt before repeating this call; its effects are unconfirmed. Continue independent authorized work and report any unresolved outcome."
    };
    let message = format!(
        "The harness did not collect a result for tool \"{name}\" (call \"{call_id}\"). Tool availability and execution outcome cannot be inferred from the missing receipt."
    );
    json!({
        "retryable": retryable,
        "next_action": next_action,
        "message": message,
    })
}

pub fn tool_result_recovery_policy(payload: &Value) -> String {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let policy = payload
        .get("documents")
        .and_then(Value::as_object)
        .and_then(|d| d.get(tool_name))
        .and_then(Value::as_object)
        .and_then(|doc| doc.get("resultRecovery"))
        .and_then(Value::as_str)
        .unwrap_or("artifact")
        .trim()
        .to_lowercase();
    match policy.as_str() {
        "artifact" | "source" | "none" => policy,
        _ => "artifact".into(),
    }
}

pub fn source_retry_safe(payload: &Value) -> bool {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rec = payload
        .get("documents")
        .and_then(Value::as_object)
        .and_then(|d| d.get(tool_name))
        .and_then(Value::as_object)
        .and_then(|doc| doc.get("effectRecovery"))
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(rec, "read_only" | "idempotent")
}

pub fn blocked_multi_agent_write(payload: &Value) -> String {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let Some(caller) = payload
        .get("tc")
        .and_then(Value::as_object)
        .and_then(|tc| tc.get("caller"))
        .and_then(Value::as_object)
    else {
        return String::new();
    };
    if caller.get("type").and_then(Value::as_str) != Some("multi_agent") {
        return String::new();
    }
    let agent_name = caller
        .get("agent_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if agent_name.is_empty() || agent_name == "/root" {
        return String::new();
    }
    let banned: HashSet<&str> = payload
        .get("banned_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if banned.contains(fn_name) {
        agent_name.to_string()
    } else {
        String::new()
    }
}
