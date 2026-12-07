//! Pure-Rust outbound OpenAI Chat Completions → OpenAI Responses API helpers.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::responses_replay;
use super::support as conversion;
use super::support as reasoning;
use super::support as wire_utils;
use super::support::{dumps_py_default, WireError as RpcError};

pub const MAX_TOOL_NAME: usize = 64;

pub const REPLAY_RESPONSE_ITEM_TYPES: &[&str] = &[
    "reasoning",
    "program",
    "program_output",
    "tool_search_call",
    "tool_search_output",
    "multi_agent_call",
    "multi_agent_call_output",
    "agent_message",
    "shell_call",
    "shell_call_output",
    "code_interpreter_call",
    "web_search_call",
    "file_search_call",
    "computer_call",
];

fn pce(code: &str) -> RpcError {
    RpcError::coded(
        "ProtocolConversionError",
        code,
        format!("protocol_conversion:{code}"),
    )
}

pub fn truncate_name(name: &str, reverse: &mut Map<String, Value>) -> Result<String, RpcError> {
    if name.chars().count() <= MAX_TOOL_NAME {
        return Ok(name.to_owned());
    }
    for (alias, original) in reverse.iter() {
        if original.as_str() == Some(name) {
            return Ok(alias.clone());
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(format!("0:{name}").as_bytes());
    let hex_digest = hex::encode(hasher.finalize());
    let prefix: String = name.chars().take(39).collect();
    let alias = format!("{prefix}_{}", &hex_digest[..24]);
    if let Some(existing) = reverse.get(&alias) {
        if existing.as_str() != Some(name) {
            return Err(pce("tool_name_collision"));
        }
    }
    reverse.insert(alias.clone(), Value::String(name.to_owned()));
    Ok(alias)
}

pub fn add_stable_prefix_breakpoint_pos(items: &[Value]) -> Option<(usize, usize)> {
    let mut candidate: Option<(usize, usize)> = None;
    let mut saw_developer = false;
    for (i, item) in items.iter().enumerate() {
        let obj = item.as_object();
        if obj.and_then(|m| m.get("type")).and_then(Value::as_str) != Some("message") {
            if saw_developer {
                break;
            }
            continue;
        }
        if obj.and_then(|m| m.get("role")).and_then(Value::as_str) != Some("developer") {
            if saw_developer {
                break;
            }
            continue;
        }
        saw_developer = true;
        if let Some(parts) = obj.and_then(|m| m.get("content")).and_then(Value::as_array) {
            for (j, part) in parts.iter().enumerate() {
                if let Some(po) = part.as_object() {
                    if po.get("type").and_then(Value::as_str) == Some("input_text")
                        && po
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                    {
                        candidate = Some((i, j));
                    }
                }
            }
        }
    }
    if candidate.is_none() {
        for (i, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("message")
                || obj.get("role").and_then(Value::as_str) != Some("user")
            {
                continue;
            }
            if let Some(parts) = obj.get("content").and_then(Value::as_array) {
                for (j, part) in parts.iter().enumerate() {
                    if let Some(po) = part.as_object() {
                        if po.get("type").and_then(Value::as_str) == Some("input_text")
                            && po
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty())
                        {
                            candidate = Some((i, j));
                        }
                    }
                }
            }
            break;
        }
    }
    candidate
}

pub fn filter_response_items(items: &[Value], allow_compaction: bool) -> Vec<Value> {
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            continue;
        };
        let allowed = REPLAY_RESPONSE_ITEM_TYPES.contains(&kind)
            || (allow_compaction && kind == "compaction");
        if !allowed {
            continue;
        }
        if matches!(kind, "program" | "program_output") {
            let corr = if obj.contains_key("call_id") {
                obj.get("call_id")
            } else {
                obj.get("id")
            };
            let corr_str = match corr {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            if corr_str.trim().is_empty() {
                continue;
            }
        }
        out.push(Value::Object(obj.clone()));
    }
    out
}

pub fn responses_text_format(response_format: &Value) -> Result<Option<Value>, RpcError> {
    if response_format.is_null() {
        return Ok(None);
    }
    let Some(obj) = response_format.as_object() else {
        return Err(pce("response_format_unrepresentable"));
    };
    let kind = obj.get("type").and_then(Value::as_str);
    if kind == Some("json_schema") {
        let extra = obj
            .keys()
            .any(|k| !matches!(k.as_str(), "type" | "json_schema"));
        let Some(schema) = obj.get("json_schema").and_then(Value::as_object) else {
            return Err(pce("response_format_unrepresentable"));
        };
        let schema_extra = schema
            .keys()
            .any(|k| !matches!(k.as_str(), "name" | "schema" | "strict" | "description"));
        let valid = !extra
            && !schema_extra
            && schema.get("schema").is_some_and(Value::is_object)
            && schema
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            && schema.get("strict").is_none_or(Value::is_boolean)
            && schema.get("description").is_none_or(Value::is_string);
        if !valid {
            return Err(pce("response_format_unrepresentable"));
        }
        let mut out = Map::new();
        out.insert("type".to_owned(), Value::String("json_schema".to_owned()));
        for (k, v) in schema {
            out.insert(k.clone(), v.clone());
        }
        return Ok(Some(Value::Object(out)));
    }
    if matches!(kind, Some("json_object" | "text")) && obj.len() == 1 {
        return Ok(Some(json!({"type": kind.unwrap()})));
    }
    Err(pce("response_format_unrepresentable"))
}

pub fn input_image_part(block: &Value, default_image_detail: &str) -> Value {
    let image = block.get("image_url").unwrap_or(&Value::Null);
    let (url, detail) = if let Some(s) = image.as_str() {
        (Value::String(s.to_owned()), String::new())
    } else if let Some(m) = image.as_object() {
        let u = m.get("url").cloned().unwrap_or(Value::Null);
        let d = m
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        (u, d)
    } else {
        (Value::Null, String::new())
    };
    let mut part = Map::new();
    part.insert("type".to_owned(), Value::String("input_image".to_owned()));
    part.insert("image_url".to_owned(), url);
    if matches!(detail.as_str(), "low" | "high" | "auto" | "original") {
        part.insert("detail".to_owned(), Value::String(detail));
    } else if !default_image_detail.is_empty() {
        part.insert(
            "detail".to_owned(),
            Value::String(default_image_detail.to_owned()),
        );
    }
    Value::Object(part)
}

pub fn custom_execute_tools(source: &[Value], converted: &[Value]) -> Vec<Value> {
    source
        .iter()
        .zip(converted.iter())
        .map(|(tool, wire)| {
            let func = tool
                .as_object()
                .and_then(|t| t.get("function"))
                .and_then(Value::as_object);
            let is_custom = func.is_some_and(|f| {
                f.get("name").and_then(Value::as_str) == Some("execute")
                    && f.get("x-tofu-freeform").and_then(Value::as_bool) == Some(true)
            }) && wire
                .as_object()
                .and_then(|w| w.get("type"))
                .and_then(Value::as_str)
                == Some("function");
            if is_custom {
                let w = wire.as_object().unwrap();
                let mut custom = Map::new();
                custom.insert("type".to_owned(), Value::String("custom".to_owned()));
                custom.insert(
                    "name".to_owned(),
                    w.get("name").cloned().unwrap_or(Value::Null),
                );
                if let Some(desc) = w.get("description").filter(|v| match v {
                    Value::String(s) => !s.is_empty(),
                    Value::Null => false,
                    _ => true,
                }) {
                    custom.insert("description".to_owned(), desc.clone());
                }
                Value::Object(custom)
            } else {
                wire.clone()
            }
        })
        .collect()
}

pub fn convert_tool_choice(
    choice: &Value,
    reverse: &mut Map<String, Value>,
    custom_execute: bool,
) -> Result<Value, RpcError> {
    if let Some(s) = choice.as_str() {
        return Ok(Value::String(if s == "any" {
            "required".to_owned()
        } else {
            s.to_owned()
        }));
    }
    if let Some(obj) = choice.as_object() {
        match obj.get("type").and_then(Value::as_str) {
            Some("function") => {
                let name = obj
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let kind = if custom_execute && name == "execute" {
                    "custom"
                } else {
                    "function"
                };
                let truncated = truncate_name(name, reverse)?;
                return Ok(json!({
                    "type": kind,
                    "name": truncated,
                }));
            }
            Some("allowed_tools") => {
                let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("auto");
                let mut converted_tools = Vec::new();
                if let Some(arr) = obj.get("tools").and_then(Value::as_array) {
                    for entry in arr {
                        let Some(eobj) = entry.as_object() else {
                            continue;
                        };
                        let name = eobj.get("name").and_then(Value::as_str).unwrap_or("");
                        if name.is_empty() {
                            continue;
                        }
                        let kind = if custom_execute && name == "execute" {
                            "custom"
                        } else {
                            eobj.get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("function")
                        };
                        let truncated = truncate_name(name, reverse)?;
                        converted_tools.push(json!({
                            "type": kind,
                            "name": truncated,
                        }));
                    }
                }
                return Ok(json!({
                    "type": "allowed_tools",
                    "mode": mode,
                    "tools": converted_tools,
                }));
            }
            _ => {}
        }
    }
    Ok(choice.clone())
}

pub fn build_function_call_items(
    msg: &Value,
    reverse: &mut Map<String, Value>,
    wire_ids: &Map<String, Value>,
    custom_execute: bool,
) -> Result<Vec<Value>, RpcError> {
    let Some(msg_obj) = msg.as_object() else {
        return Ok(Vec::new());
    };
    let custom_indices = responses_replay::custom_call_indices(msg_obj).map_err(|e| {
        let code = e.code.unwrap_or(e.message);
        pce(&code)
    })?;
    let tool_calls = msg_obj
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut calls = Vec::new();
    for (index, tc) in tool_calls.iter().enumerate() {
        let Some(tc_obj) = tc.as_object() else {
            continue;
        };
        let tc_type = tc_obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("function");
        if tc_type != "function" {
            continue;
        }
        let func = tc_obj.get("function").and_then(Value::as_object);
        let raw_id = tc_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let call_id = wire_ids
            .get(raw_id)
            .and_then(Value::as_str)
            .unwrap_or(raw_id)
            .to_owned();
        let raw_name = func
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let wire_name = truncate_name(raw_name, reverse)?;
        let default_args = Value::String("{}".to_owned());
        let raw_args = func
            .and_then(|f| f.get("arguments"))
            .unwrap_or(&default_args);
        let args_str = if let Some(s) = raw_args.as_str() {
            s.to_owned()
        } else {
            let validated = conversion::object_arguments(raw_args)?;
            serde_json::to_string(&validated).unwrap_or_else(|_| "{}".to_owned())
        };

        let mut fc = if custom_execute && custom_indices.contains(&index) {
            let validated = conversion::object_arguments(
                func.and_then(|f| f.get("arguments"))
                    .unwrap_or(&Value::Null),
            )?;
            let Some(args_obj) = validated.as_object() else {
                return Err(pce("native_replay_projection_mismatch"));
            };
            if raw_name != "execute"
                || args_obj.len() != 1
                || !args_obj.get("input").is_some_and(Value::is_string)
            {
                return Err(pce("native_replay_projection_mismatch"));
            }
            let mut m = Map::new();
            m.insert(
                "type".to_owned(),
                Value::String("custom_tool_call".to_owned()),
            );
            m.insert("call_id".to_owned(), Value::String(call_id));
            m.insert("name".to_owned(), Value::String(wire_name));
            m.insert("input".to_owned(), args_obj["input"].clone());
            m
        } else {
            let mut m = Map::new();
            m.insert("type".to_owned(), Value::String("function_call".to_owned()));
            m.insert("call_id".to_owned(), Value::String(call_id));
            m.insert("name".to_owned(), Value::String(wire_name));
            m.insert("arguments".to_owned(), Value::String(args_str));
            m
        };

        if let Some(caller) = tc_obj.get("caller") {
            if let Some(caller_obj) = caller.as_object() {
                if caller_obj.get("type").and_then(Value::as_str) == Some("multi_agent")
                    && caller_obj
                        .get("agent_name")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                {
                    let agent_name = caller_obj["agent_name"].as_str().unwrap().to_owned();
                    fc.insert("agent".to_owned(), json!({"agent_name": agent_name}));
                } else {
                    fc.insert("caller".to_owned(), Value::Object(caller_obj.clone()));
                }
            } else if !caller.is_null() {
                fc.insert("caller".to_owned(), caller.clone());
            }
        }
        calls.push(Value::Object(fc));
    }
    Ok(calls)
}

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
    }
}

/// Build the Responses API request envelope (everything except `input`, `tools`,
/// `tool_choice`, `prompt_cache_key`, and `prompt_cache_options`).
pub fn build_responses_envelope(params: &Value) -> Result<Value, RpcError> {
    let body = params
        .get("body")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("body must be an object"))?;
    let profile = params
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let stream = params
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prof = params
        .get("prof")
        .and_then(Value::as_object)
        .ok_or_else(|| pce("unsupported_responses_profile"))?;
    let selected = params.get("selected").filter(|v| v.is_object());
    let is_gpt_56 = params
        .get("is_gpt_56")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let replay_enabled = params
        .get("replay_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut summary_enabled = params
        .get("summary_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_text_verbosity = params
        .get("supports_text_verbosity")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_reasoning_mode = params
        .get("supports_reasoning_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_safety_identifier = params
        .get("supports_safety_identifier")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let multi_agent_enabled = params
        .get("multi_agent_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let normalized_gpt56_effort = params
        .get("normalized_gpt56_effort")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let model = body
        .get("model")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let mut out = Map::new();
    out.insert("model".to_owned(), model);
    out.insert("store".to_owned(), Value::Bool(false));
    out.insert("stream".to_owned(), Value::Bool(stream));

    if let Some(instr) = prof.get("instructions") {
        if !instr.is_null() {
            out.insert("instructions".to_owned(), instr.clone());
        }
    }
    if let Some(ptc) = body.get("parallel_tool_calls") {
        out.insert("parallel_tool_calls".to_owned(), ptc.clone());
    } else if prof.get("parallel_tool_calls").is_some_and(value_is_truthy) {
        out.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
    }

    let drop_params: Vec<&str> = prof
        .get("drop_params")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let map_max_tokens = prof
        .get("map_max_tokens")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    for k in ["temperature", "top_p"] {
        if let Some(v) = body.get(k) {
            if !drop_params.contains(&k) {
                out.insert(k.to_owned(), v.clone());
            }
        }
    }
    if let Some(mt) = body.get("max_tokens") {
        if !drop_params.contains(&"max_tokens") {
            if map_max_tokens {
                out.insert("max_output_tokens".to_owned(), mt.clone());
            } else {
                out.insert("max_tokens".to_owned(), mt.clone());
            }
        }
    }

    // text config
    if let Some(t) = body.get("text") {
        if !t.is_object() {
            return Err(pce("text_config_object_required"));
        }
    }
    let mut text_config = body
        .get("text")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(rf) = body.get("response_format") {
        if let Some(tf) = responses_text_format(rf)? {
            if let Some(existing) = text_config.get("format") {
                if *existing != tf {
                    return Err(pce("response_format_conflict"));
                }
            }
            text_config.insert("format".to_owned(), tf);
        }
    }
    let verbosity = body
        .get("_text_verbosity")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if supports_text_verbosity && matches!(verbosity.as_str(), "low" | "medium" | "high") {
        text_config.insert("verbosity".to_owned(), Value::String(verbosity));
    }
    if !text_config.is_empty() {
        out.insert("text".to_owned(), Value::Object(text_config));
    }

    // reasoning config
    if body.get("output_config").is_some_and(value_is_truthy) {
        return Err(pce("output_config_unrepresentable"));
    }
    let native_reasoning = match body.get("reasoning") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(pce("reasoning_object_required")),
    };
    if native_reasoning
        .keys()
        .any(|k| !matches!(k.as_str(), "effort" | "summary" | "context" | "mode"))
    {
        return Err(pce("unsupported_reasoning_field"));
    }

    let mut effort = reasoning::native_reasoning_effort(body).map_err(|e| {
        let code = e.code.unwrap_or(e.message);
        pce(&code)
    })?;

    if let (Some(sel), Some(eff)) = (selected, effort.as_deref()) {
        let declared_reasoning = sel
            .get("reasoning")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let disabled = declared_reasoning
            .get("disabled_effort")
            .and_then(Value::as_str)
            .unwrap_or("none");
        let mode = if eff == "none" || eff == disabled {
            "off"
        } else {
            "exact"
        };
        let (fmt, _, res_eff, _) =
            reasoning::resolve_reasoning_control(&declared_reasoning, mode, Some(eff), false)
                .map_err(|e| {
                    let code = e.code.unwrap_or(e.message);
                    pce(&code)
                })?;
        if fmt != "reasoning_effort" || res_eff.as_deref() != Some(eff) {
            return Err(pce("reasoning_wire_unrepresentable"));
        }
    }

    if let Some(summary) = native_reasoning.get("summary") {
        let valid =
            summary.is_null() || matches!(summary.as_str(), Some("auto" | "concise" | "detailed"));
        if !valid {
            return Err(pce("invalid_reasoning_summary"));
        }
    }
    if let Some(ctx) = native_reasoning.get("context") {
        if ctx.as_str() != Some("all_turns") {
            return Err(pce("reasoning_context_conflict"));
        }
        if !replay_enabled {
            return Err(pce("reasoning_context_unrepresentable"));
        }
    }
    if let Some(mode_val) = native_reasoning.get("mode") {
        if mode_val.as_str() != Some("pro") || !supports_reasoning_mode {
            return Err(pce("reasoning_mode_unrepresentable"));
        }
    }

    if selected.is_none() && is_gpt_56 && effort.as_deref().is_some_and(|s| !s.is_empty()) {
        if let Some(norm) = normalized_gpt56_effort {
            effort = Some(norm);
        }
    }
    if profile == "codex" && selected.is_none() && effort.as_deref().is_none_or(str::is_empty) {
        effort = Some("medium".to_owned());
    }
    if profile == "codex" && selected.is_none() {
        if let Some(eff) = effort.as_deref() {
            if matches!(eff, "off" | "minimal") {
                effort = Some("none".to_owned());
            } else if matches!(eff, "max" | "ultra") {
                effort = Some(if is_gpt_56 { "max" } else { "xhigh" }.to_owned());
            }
        }
    }

    if let Some(sel) = selected {
        let declared_reasoning = sel.get("reasoning").and_then(Value::as_object);
        let supported = declared_reasoning
            .and_then(|r| r.get("support"))
            .and_then(Value::as_str)
            == Some("supported");
        let disabled = declared_reasoning
            .and_then(|r| r.get("disabled_effort"))
            .and_then(Value::as_str)
            .unwrap_or("none");
        let eff_is_disabled = effort
            .as_deref()
            .is_some_and(|e| e == "none" || e == disabled);
        summary_enabled = summary_enabled && supported && !eff_is_disabled;
    } else if effort.as_deref() == Some("none") {
        summary_enabled = false;
    }

    let has_effort = effort.as_deref().is_some_and(|s| !s.is_empty());
    if has_effort || !native_reasoning.is_empty() || summary_enabled || replay_enabled {
        let mut r = native_reasoning;
        if let Some(eff) = effort.filter(|s| !s.is_empty()) {
            r.insert("effort".to_owned(), Value::String(eff));
        }
        if summary_enabled && !r.contains_key("summary") {
            let default_summary = prof
                .get("reasoning_summary")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("auto");
            r.insert(
                "summary".to_owned(),
                Value::String(default_summary.to_owned()),
            );
        }
        if replay_enabled && (selected.is_some() || is_gpt_56) {
            if let Some(ctx) = r.get("context") {
                if ctx.as_str() != Some("all_turns") {
                    return Err(pce("reasoning_context_conflict"));
                }
            }
            r.insert("context".to_owned(), Value::String("all_turns".to_owned()));
            let req_mode = body
                .get("_reasoning_mode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if supports_reasoning_mode && req_mode == "pro" {
                if let Some(m) = r.get("mode") {
                    if m.as_str() != Some("pro") {
                        return Err(pce("reasoning_mode_conflict"));
                    }
                }
                r.insert("mode".to_owned(), Value::String("pro".to_owned()));
            }
        }
        out.insert("reasoning".to_owned(), Value::Object(r));
    }

    if supports_safety_identifier || multi_agent_enabled {
        let safety_id = body
            .get("_safety_identifier")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !safety_id.is_empty() && supports_safety_identifier {
            let truncated: String = safety_id.chars().take(64).collect();
            out.insert("safety_identifier".to_owned(), Value::String(truncated));
        }
        if multi_agent_enabled {
            out.insert("multi_agent".to_owned(), json!({"enabled": true}));
        }
    }

    let mut includes: Vec<Value> = prof
        .get("include")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if replay_enabled
        && !includes
            .iter()
            .any(|v| v.as_str() == Some("reasoning.encrypted_content"))
    {
        includes.push(Value::String("reasoning.encrypted_content".to_owned()));
    }
    if !includes.is_empty() {
        out.insert("include".to_owned(), Value::Array(includes));
    }

    let mut omitted_report = Map::new();
    for key in [
        "temperature",
        "top_p",
        "top_k",
        "presence_penalty",
        "frequency_penalty",
        "max_tokens",
    ] {
        if body.contains_key(key)
            && (drop_params.contains(&key)
                || matches!(key, "top_k" | "presence_penalty" | "frequency_penalty"))
        {
            omitted_report.insert(format!("{key}_omitted"), Value::from(1));
        }
    }

    Ok(json!({
        "out": Value::Object(out),
        "omitted_report": Value::Object(omitted_report),
    }))
}

// ── Feature gates & profile normalization ────────────────────────────────

pub const PROGRAMMATIC_MAX_OUTPUT_BYTES: usize = 1_048_576;

pub fn programmatic_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": {"type": "string"},
            "truncated": {"type": "boolean"},
        },
        "required": ["content", "truncated"],
        "additionalProperties": false,
    })
}

fn extract_url_host(url: &str) -> String {
    let trimmed = url.trim();
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => return String::new(),
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.to_ascii_lowercase()
}

pub fn normalize_responses_feature_profile(
    value: &str,
    protocol: &str,
    base_url: &str,
    oauth: &str,
) -> String {
    if !protocol.trim().eq_ignore_ascii_case("responses") {
        return String::new();
    }
    if oauth.trim().eq_ignore_ascii_case("codex") {
        return "codex".to_owned();
    }
    let raw = value.trim().to_ascii_lowercase();
    if matches!(raw.as_str(), "compatible" | "openai" | "codex") {
        return if raw == "codex" {
            "compatible".to_owned()
        } else {
            raw
        };
    }
    if extract_url_host(base_url) == "api.openai.com" {
        "openai".to_owned()
    } else {
        "compatible".to_owned()
    }
}

pub fn responses_out_feature_gates(params: &Value) -> Value {
    let body = params.get("body").and_then(Value::as_object);
    let profile = params
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let is_gpt_56 = params
        .get("is_gpt_56")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let selected = params.get("selected").filter(|v| v.is_object());
    let oauth = if profile == "codex" { "codex" } else { "" };

    let feature_profile = body
        .and_then(|b| b.get("_responses_feature_profile"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let legacy_public = is_gpt_56 && profile != "codex" && feature_profile == "openai";
    let legacy_stateful =
        (is_gpt_56 && (legacy_public || feature_profile.is_empty())) || profile == "codex";

    let supports = |feature: &str, legacy: bool| -> bool {
        wire_utils::route_feature(selected, feature, "responses", oauth).unwrap_or(legacy)
    };

    let replay_enabled = supports("responses_reasoning_replay", legacy_stateful);
    let has_freeform_execute = body
        .and_then(|b| b.get("tools"))
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|t| {
                t.as_object().is_some_and(|tobj| {
                    tobj.get("type").and_then(Value::as_str) == Some("function")
                        && tobj
                            .get("function")
                            .and_then(Value::as_object)
                            .is_some_and(|f| {
                                f.get("name").and_then(Value::as_str) == Some("execute")
                                    && f.get("x-tofu-freeform").and_then(Value::as_bool)
                                        == Some(true)
                            })
                })
            })
        });
    let custom_execute = supports("responses_custom_tool", false) && has_freeform_execute;
    let summary_enabled = supports(
        "responses_reasoning_summary",
        profile == "codex" || legacy_public,
    );
    let cache_enabled = supports("responses_prompt_cache", legacy_stateful);
    let compaction_enabled = supports("responses_compaction", legacy_public);
    let breakpoint_mode = body
        .and_then(|b| b.get("_gpt56_breakpoint_mode"))
        .and_then(Value::as_str)
        .unwrap_or("implicit")
        .to_ascii_lowercase();
    let programmatic_mode = body
        .and_then(|b| b.get("_programmatic_tool_calling"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_ascii_lowercase();
    let resolved_ptc = body
        .and_then(|b| b.get("_resolved_programmatic_backend"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut programmatic_enabled = supports("responses_programmatic", legacy_public)
        && matches!(programmatic_mode.as_str(), "auto" | "on");
    if !resolved_ptc.is_empty() && resolved_ptc != "native_openai" {
        programmatic_enabled = false;
    }
    let multi_agent_mode = body
        .and_then(|b| b.get("_multi_agent_mode"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let resolved_ma = body
        .and_then(|b| b.get("_resolved_multi_agent_backend"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut multi_agent_enabled =
        supports("responses_multi_agent", legacy_public) && multi_agent_mode == "read_only";
    if !resolved_ma.is_empty() && resolved_ma != "native_openai" {
        multi_agent_enabled = false;
    }
    let default_image_detail = if supports("responses_image_detail", legacy_public)
        && body
            .and_then(|b| b.get("_image_detail"))
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("original"))
    {
        "original"
    } else {
        ""
    };

    json!({
        "legacy_public": legacy_public,
        "legacy_stateful": legacy_stateful,
        "replay_enabled": replay_enabled,
        "custom_execute": custom_execute,
        "summary_enabled": summary_enabled,
        "cache_enabled": cache_enabled,
        "compaction_enabled": compaction_enabled,
        "breakpoint_mode": breakpoint_mode,
        "programmatic_enabled": programmatic_enabled,
        "multi_agent_enabled": multi_agent_enabled,
        "supports_text_verbosity": supports("responses_text_verbosity", legacy_public),
        "supports_reasoning_mode": supports("responses_reasoning_mode", legacy_public),
        "supports_safety_identifier": supports("responses_safety_identifier", legacy_public),
        "supports_cache_breakpoints": supports("responses_cache_breakpoints", legacy_public),
        "default_image_detail": default_image_detail,
    })
}

pub fn enable_programmatic_tools(tools: &[Value], eligible: &HashSet<String>) -> Vec<Value> {
    let schema = programmatic_output_schema();
    let mut converted = Vec::with_capacity(tools.len() + 1);
    let mut enabled: usize = 0;
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            converted.push(tool.clone());
            continue;
        };
        let mut copied = obj.clone();
        if copied.get("type").and_then(Value::as_str) == Some("function")
            && copied
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| eligible.contains(n))
        {
            copied.insert(
                "allowed_callers".to_owned(),
                json!(["direct", "programmatic"]),
            );
            copied.insert("output_schema".to_owned(), schema.clone());
            enabled += 1;
        }
        converted.push(Value::Object(copied));
    }
    if enabled > 0 {
        converted.push(json!({"type": "programmatic_tool_calling"}));
    }
    converted
}

pub fn convert_tools(
    tools: &[Value],
    reverse: &mut Map<String, Value>,
) -> Result<Vec<Value>, RpcError> {
    let mut converted = Vec::with_capacity(tools.len());
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("function") {
            converted.push(tool.clone());
            continue;
        }
        let func = obj.get("function").and_then(Value::as_object);
        let raw_name = func
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = truncate_name(raw_name, reverse)?;
        let mut t = Map::new();
        t.insert("type".to_owned(), Value::String("function".to_owned()));
        t.insert("name".to_owned(), Value::String(name));
        if let Some(desc) = func
            .and_then(|f| f.get("description"))
            .filter(|v| value_is_truthy(v))
        {
            t.insert("description".to_owned(), desc.clone());
        }
        if let Some(params) = func.and_then(|f| f.get("parameters")) {
            t.insert("parameters".to_owned(), params.clone());
        }
        let strict = func
            .and_then(|f| f.get("strict"))
            .cloned()
            .unwrap_or(Value::Bool(false));
        t.insert("strict".to_owned(), strict);
        converted.push(Value::Object(t));
    }
    Ok(converted)
}

// ── Full messages_to_input ───────────────────────────────────────────────

fn val_to_trimmed_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string().trim().to_owned(),
    }
}

/// Occurrence-safe adjacent assistant-tool-call to tool-result pairing.
/// Returns `(assistant_msg_idx, tool_call_idx, tool_result_msg_idx)`.
fn adjacent_call_result_pairs(messages: &[Value]) -> Vec<(usize, usize, usize)> {
    let mut pairs = Vec::new();
    let mut pos = 0usize;
    while pos < messages.len() {
        let Some(msg) = messages[pos].as_object() else {
            pos += 1;
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            pos += 1;
            continue;
        }
        let calls = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if calls.is_empty() {
            pos += 1;
            continue;
        }
        let mut results_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
        let mut rpos = pos + 1;
        while rpos < messages.len() {
            let Some(rmsg) = messages[rpos].as_object() else {
                break;
            };
            if rmsg.get("role").and_then(Value::as_str) != Some("tool") {
                break;
            }
            if let Some(tid) = rmsg.get("tool_call_id").map(val_to_trimmed_str) {
                if !tid.is_empty() {
                    results_by_id.entry(tid).or_default().push_back(rpos);
                }
            }
            rpos += 1;
        }
        for (cidx, call) in calls.iter().enumerate() {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let cid = cobj.get("id").map(val_to_trimmed_str).unwrap_or_default();
            if !cid.is_empty() {
                if let Some(q) = results_by_id.get_mut(&cid) {
                    if let Some(result_idx) = q.pop_front() {
                        pairs.push((pos, cidx, result_idx));
                    }
                }
            }
        }
        pos = (pos + 1).max(rpos);
    }
    pairs
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    if max_bytes == 0 {
        return (String::new(), true);
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

fn text_lane_content(content: &Value) -> Value {
    if let Some(obj) = content.as_object() {
        if obj.get("__screenshot__").is_some_and(value_is_truthy) {
            let fb = obj
                .get("_text_fallback")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("[Image captured]");
            return Value::String(fb.to_owned());
        }
        if obj.get("__batch_images__").is_some_and(value_is_truthy) {
            let fb = obj
                .get("_text_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("[Images loaded]");
            return Value::String(fb.to_owned());
        }
    }
    content.clone()
}

fn encode_programmatic_output(content: &Value, max_bytes: Option<usize>) -> (String, usize, bool) {
    let degraded = text_lane_content(content);
    let raw_text = match &degraded {
        Value::String(s) => s.clone(),
        Value::Null => dumps_py_default(&Value::String(String::new())),
        other => dumps_py_default(other),
    };
    let (text, truncated) = match max_bytes {
        Some(limit) => truncate_utf8_bytes(&raw_text, limit),
        None => (raw_text, false),
    };
    let consumed = text.len();
    let envelope = json!({"content": text, "truncated": truncated});
    (dumps_py_default(&envelope), consumed, truncated)
}

#[allow(clippy::too_many_arguments)]
pub fn responses_out_messages_to_input(
    messages: &[Value],
    reverse: &mut Map<String, Value>,
    wire_ids: &Map<String, Value>,
    replay_response_items: bool,
    allow_compaction: bool,
    programmatic_tool_names: &HashSet<String>,
    custom_execute: bool,
    default_image_detail: &str,
) -> Result<Value, RpcError> {
    let mut custom_call_keys: HashSet<(usize, usize)> = HashSet::new();
    for (m_idx, message) in messages.iter().enumerate() {
        let Some(mobj) = message.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let indices = responses_replay::custom_call_indices(mobj).map_err(|e| {
            let code = e.code.unwrap_or(e.message);
            pce(&code)
        })?;
        if custom_execute {
            for c_idx in indices {
                custom_call_keys.insert((m_idx, c_idx));
            }
        }
    }

    let mut custom_results: HashSet<usize> = HashSet::new();
    let mut call_name_by_result: HashMap<usize, String> = HashMap::new();
    let mut call_caller_by_result: HashMap<usize, Map<String, Value>> = HashMap::new();
    for (m_idx, c_idx, r_idx) in adjacent_call_result_pairs(messages) {
        if custom_call_keys.contains(&(m_idx, c_idx)) {
            custom_results.insert(r_idx);
        }
        if let Some(call) = messages[m_idx]
            .get("tool_calls")
            .and_then(Value::as_array)
            .and_then(|arr| arr.get(c_idx))
            .and_then(Value::as_object)
        {
            if let Some(name) = call
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                if !name.is_empty() {
                    call_name_by_result.insert(r_idx, name.to_owned());
                }
            }
            if let Some(caller) = call.get("caller").and_then(Value::as_object) {
                call_caller_by_result.insert(r_idx, caller.clone());
            }
        }
    }

    let mut program_output_bytes: HashMap<String, usize> = HashMap::new();

    let mut compact_at: Option<usize> = None;
    if replay_response_items && allow_compaction {
        for (idx, msg) in messages.iter().enumerate() {
            if let Some(raw) = msg
                .as_object()
                .and_then(|m| m.get("_responses_items"))
                .and_then(Value::as_array)
            {
                let filtered = filter_response_items(raw, true);
                if filtered
                    .iter()
                    .any(|it| it.get("type").and_then(Value::as_str) == Some("compaction"))
                {
                    compact_at = Some(idx);
                }
            }
        }
    }

    let mut replay_allowed_types: HashSet<String> = HashSet::new();
    if replay_response_items {
        for &t in REPLAY_RESPONSE_ITEM_TYPES {
            replay_allowed_types.insert(t.to_owned());
        }
        if allow_compaction {
            replay_allowed_types.insert("compaction".to_owned());
        }
    }

    let mut items: Vec<Value> = Vec::new();
    let mut lineage_emits: Vec<Value> = Vec::new();

    for (index, msg) in messages.iter().enumerate() {
        let Some(msg_obj) = msg.as_object() else {
            continue;
        };
        let role = msg_obj.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg_obj
            .get("_anthropic_content_blocks")
            .filter(|v| value_is_truthy(v))
            .or_else(|| msg_obj.get("content"));

        if let Some(cat) = compact_at {
            if index < cat && !matches!(role, "system" | "developer") {
                continue;
            }
        }

        let function_calls = if role == "assistant" {
            build_function_call_items(msg, reverse, wire_ids, custom_execute)?
        } else {
            Vec::new()
        };

        if role == "assistant" {
            let has_custom = !responses_replay::custom_call_indices(msg_obj)
                .map_err(|e| {
                    let code = e.code.unwrap_or(e.message);
                    pce(&code)
                })?
                .is_empty();
            if replay_response_items || has_custom {
                let native_order = responses_replay::ordered_replay(
                    msg_obj,
                    &function_calls,
                    &replay_allowed_types,
                    !replay_response_items,
                )
                .map_err(|e| {
                    let code = e.code.unwrap_or(e.message);
                    pce(&code)
                })?;
                if let Some(ordered) = native_order {
                    items.extend(ordered);
                    continue;
                }
                if replay_response_items {
                    if let Some(raw) = msg_obj.get("_responses_items").and_then(Value::as_array) {
                        items.extend(filter_response_items(raw, allow_compaction));
                    }
                }
            }
        }

        if role == "tool" {
            let content_list = content.and_then(Value::as_array);
            let has_images = content_list.is_some_and(|arr| {
                arr.iter().any(|b| {
                    b.as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(Value::as_str)
                        == Some("image_url")
                })
            });
            let mut output = if has_images {
                let parts: Vec<Value> = content_list
                    .unwrap()
                    .iter()
                    .map(|block| {
                        let btype = block
                            .as_object()
                            .and_then(|o| o.get("type"))
                            .and_then(Value::as_str);
                        if btype == Some("image_url") {
                            input_image_part(block, default_image_detail)
                        } else {
                            let txt = block
                                .as_object()
                                .and_then(|o| o.get("text"))
                                .cloned()
                                .unwrap_or_else(|| Value::String(String::new()));
                            json!({"type": "input_text", "text": txt})
                        }
                    })
                    .collect();
                Value::Array(parts)
            } else {
                match content {
                    Some(Value::String(s)) => Value::String(s.clone()),
                    Some(other) if !other.is_null() => Value::String(dumps_py_default(other)),
                    _ => Value::String(dumps_py_default(&Value::String(String::new()))),
                }
            };

            let caller_present = msg_obj.contains_key("caller");
            let mut caller = msg_obj.get("caller").cloned();
            if !caller_present || caller.as_ref().is_none_or(Value::is_null) {
                if let Some(inferred) = call_caller_by_result.get(&index) {
                    caller = Some(Value::Object(inferred.clone()));
                }
            }
            let raw_call_id = msg_obj
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let call_id = wire_ids
                .get(raw_call_id)
                .and_then(Value::as_str)
                .unwrap_or(raw_call_id)
                .to_owned();
            let tool_name = call_name_by_result
                .get(&index)
                .map(String::as_str)
                .unwrap_or("");
            let is_program = caller
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|c| c.get("type"))
                .and_then(Value::as_str)
                == Some("program");
            if is_program && has_images {
                return Err(pce("programmatic_image_output_unrepresentable"));
            }
            if !has_images && (is_program || programmatic_tool_names.contains(tool_name)) {
                let mut max_bytes: Option<usize> = None;
                let mut caller_id = String::new();
                if is_program {
                    caller_id = caller
                        .as_ref()
                        .and_then(Value::as_object)
                        .and_then(|c| c.get("caller_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let used = program_output_bytes.get(&caller_id).copied().unwrap_or(0);
                    max_bytes = Some(PROGRAMMATIC_MAX_OUTPUT_BYTES.saturating_sub(used));
                }
                let (encoded, consumed, _truncated) =
                    encode_programmatic_output(&output, max_bytes);
                output = Value::String(encoded);
                if is_program {
                    *program_output_bytes.entry(caller_id).or_insert(0) += consumed;
                }
            }

            let out_type = if custom_results.contains(&index) {
                "custom_tool_call_output"
            } else {
                "function_call_output"
            };
            let mut tool_output = Map::new();
            tool_output.insert("type".to_owned(), Value::String(out_type.to_owned()));
            tool_output.insert("call_id".to_owned(), Value::String(call_id));
            tool_output.insert("output".to_owned(), output);
            if let Some(ref cval) = caller {
                if let Some(cobj) = cval.as_object() {
                    if cobj.get("type").and_then(Value::as_str) != Some("multi_agent") {
                        tool_output.insert("caller".to_owned(), Value::Object(cobj.clone()));
                    }
                } else if caller_present && !cval.is_null() {
                    tool_output.insert("caller".to_owned(), cval.clone());
                }
            }
            items.push(Value::Object(tool_output));
            continue;
        }

        let api_role = if role == "system" { "developer" } else { role };
        let mut content_parts: Vec<Value> = Vec::new();
        if let Some(Value::String(s)) = content {
            if !s.is_empty() {
                let part_type = if role == "assistant" {
                    "output_text"
                } else {
                    "input_text"
                };
                content_parts.push(json!({"type": part_type, "text": s}));
            }
        } else if let Some(Value::Array(arr)) = content {
            for block in arr {
                let Some(bobj) = block.as_object() else {
                    continue;
                };
                match bobj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let part_type = if role == "assistant" {
                            "output_text"
                        } else {
                            "input_text"
                        };
                        let txt = bobj
                            .get("text")
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new()));
                        content_parts.push(json!({"type": part_type, "text": txt}));
                    }
                    Some("image_url") if role == "user" => {
                        content_parts.push(input_image_part(block, default_image_detail));
                    }
                    _ => {}
                }
            }
        }

        let phase_messages = if role == "assistant" {
            responses_replay::replay_phase_messages(msg)
        } else {
            Vec::new()
        };
        if !phase_messages.is_empty() {
            items.extend(phase_messages);
        } else if role != "assistant" || !content_parts.is_empty() {
            let item_index = items.len();
            items.push(json!({
                "type": "message",
                "role": api_role,
                "content": content_parts,
            }));
            lineage_emits.push(json!({
                "source_index": index,
                "item_index": item_index,
                "content_parts": items[item_index]["content"],
            }));
        }

        items.extend(function_calls);
    }

    Ok(json!({
        "items": items,
        "reverse": Value::Object(reverse.clone()),
        "lineage_emits": lineage_emits,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_feature_gates_legacy_and_codex_profiles() {
        let public = responses_out_feature_gates(&json!({
            "body": {
                "model": "gpt-5.6",
                "_responses_feature_profile": "openai",
                "tools": [],
            },
            "profile": "default",
            "is_gpt_56": true,
        }));
        assert_eq!(public["legacy_public"], true);
        assert_eq!(public["legacy_stateful"], true);
        assert_eq!(public["replay_enabled"], true);
        assert_eq!(public["cache_enabled"], true);
        assert_eq!(public["compaction_enabled"], true);
        assert_eq!(public["programmatic_enabled"], false);

        let codex = responses_out_feature_gates(&json!({
            "body": {"model": "gpt-5.1-codex", "tools": []},
            "profile": "codex",
            "is_gpt_56": false,
        }));
        assert_eq!(codex["legacy_public"], false);
        assert_eq!(codex["legacy_stateful"], true);
        assert_eq!(codex["replay_enabled"], true);
        assert_eq!(codex["summary_enabled"], true);
        assert_eq!(codex["cache_enabled"], true);
        assert_eq!(codex["compaction_enabled"], false);
        assert_eq!(codex["programmatic_enabled"], false);
    }

    #[test]
    fn test_feature_gates_resolve_backend_narrowing() {
        let gated = responses_out_feature_gates(&json!({
            "body": {
                "_responses_feature_profile": "openai",
                "_programmatic_tool_calling": "on",
                "_resolved_programmatic_backend": "local",
                "_multi_agent_mode": "read_only",
                "_resolved_multi_agent_backend": "local",
                "tools": [],
            },
            "profile": "default",
            "is_gpt_56": true,
        }));
        assert_eq!(gated["legacy_public"], true);
        assert_eq!(gated["programmatic_enabled"], false);
        assert_eq!(gated["multi_agent_enabled"], false);
    }

    #[test]
    fn test_convert_tools_truncates_and_keeps_non_functions() {
        let long = "x".repeat(80);
        let mut reverse = Map::new();
        let tools = vec![
            json!({"type": "function", "function": {
                "name": long, "description": "d",
                "parameters": {"type": "object"}, "strict": true}}),
            json!({"type": "tool_search", "name": "search"}),
        ];
        let out = convert_tools(&tools, &mut reverse).unwrap();
        assert_eq!(out[0]["type"], "function");
        assert!(out[0]["name"].as_str().unwrap().len() <= MAX_TOOL_NAME);
        assert_eq!(out[0]["strict"], true);
        assert_eq!(out[1], json!({"type": "tool_search", "name": "search"}));
        assert_eq!(reverse.len(), 1);
    }

    #[test]
    fn test_messages_to_input_lineage_and_tool_pairing() {
        let messages = json!([
            {"role": "system", "content": "rules"},
            {"role": "assistant", "content": "", "tool_calls": [{
                "id": "call-1", "type": "function",
                "function": {"name": "read", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "call-1", "content": "result"},
        ]);
        let mut reverse = Map::new();
        let res = responses_out_messages_to_input(
            messages.as_array().unwrap(),
            &mut reverse,
            &Map::new(),
            false,
            false,
            &HashSet::new(),
            false,
            "",
        )
        .unwrap();
        let items = res["items"].as_array().unwrap();
        assert_eq!(items[0]["role"], "developer");
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[2]["type"], "function_call_output");
        assert_eq!(items[2]["call_id"], "call-1");
        assert_eq!(res["lineage_emits"].as_array().unwrap().len(), 1);
    }
}
