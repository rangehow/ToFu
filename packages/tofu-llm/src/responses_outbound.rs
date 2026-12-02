//! Pure-Rust outbound OpenAI Chat Completions → OpenAI Responses API helpers.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::conversion;
use crate::reasoning;
use crate::responses_replay;
use crate::rpc::RpcError;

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
                let mode = obj
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("auto");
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
                            eobj.get("type").and_then(Value::as_str).unwrap_or("function")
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
