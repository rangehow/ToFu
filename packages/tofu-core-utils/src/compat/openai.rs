//! OpenAI Chat Completions translator, client-tool validation, wire projection,
//! and `/v1/models` projection (Rust port of `lib/compat/openai.py` + `openai_projection.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::compat::common::{
    apply_thinking_cfg_to_map, apply_tools_defaults_to_map, common_cfg_updates, responding_models,
};
use crate::compat::json_fmt::{
    bad_request, payload_object, py_int_or_chain, py_json_dumps, py_repr_str, py_str, py_to_float,
    py_truthy, short_id,
};
use crate::error::{CoreUtilsError, CoreUtilsResult};

// ── Pure OpenAI wire projections (`openai_projection.py`) ──────────

/// Map one validated Tofu finish reason onto OpenAI's closed finish enum.
pub fn openai_finish_reason(raw_finish: &str, aborted: bool) -> CoreUtilsResult<&'static str> {
    if aborted {
        return Ok("length");
    }
    match raw_finish {
        "stop" | "done" | "completed" | "end_turn" => Ok("stop"),
        "length" | "max_tokens" | "context_length" | "budget_exceeded" | "incomplete"
        | "max_turns" | "aborted" | "interrupted" => Ok("length"),
        "tool_calls" | "tool_use" => Ok("tool_calls"),
        "function_call" => Ok("function_call"),
        "content_filter" => Ok("content_filter"),
        other => Err(CoreUtilsError::value_error(format!(
            "unsupported verified finish reason: {}",
            py_repr_str(other)
        ))),
    }
}

/// Preserve provider counters without exporting private `_`-prefixed dispatch metadata.
pub fn project_completion_usage(usage: &Map<String, Value>) -> CoreUtilsResult<Value> {
    let prompt = py_int_or_chain(&[usage.get("prompt_tokens"), usage.get("input_tokens")], 0)?;
    let completion = py_int_or_chain(
        &[usage.get("completion_tokens"), usage.get("output_tokens")],
        0,
    )?;
    let total = py_int_or_chain(&[usage.get("total_tokens")], prompt + completion)?;
    let mut public_usage = Map::new();
    for (k, v) in usage {
        if !k.starts_with('_') {
            public_usage.insert(k.clone(), v.clone());
        }
    }
    public_usage.insert("prompt_tokens".into(), json!(prompt));
    public_usage.insert("completion_tokens".into(), json!(completion));
    public_usage.insert("total_tokens".into(), json!(total));
    Ok(Value::Object(public_usage))
}

/// Build one fresh `chat.completion.chunk` wire object.
pub fn openai_completion_chunk(
    completion_id: &str,
    model: &str,
    created: i64,
    delta: Option<Value>,
    finish_reason: Option<Value>,
) -> Value {
    let delta_val = match delta {
        Some(Value::Null) | None => json!({}),
        Some(other) => other,
    };
    let finish_val = finish_reason.unwrap_or(Value::Null);
    json!({
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta_val,
            "finish_reason": finish_val,
        }],
    })
}

// ── Request translation & client-tool validation ───────────────────

/// Translate an OpenAI Chat Completions request body into `(messages, cfg, options)`.
pub fn translate_openai_request(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    let is_opus47 = payload
        .get("is_claude_opus_47")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_cl = payload
        .get("is_claude")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let messages: Vec<Value> = match body.get("messages") {
        Some(v) if py_truthy(v) => match v.as_array() {
            Some(arr) => arr.clone(),
            None => return Err(bad_request("messages must be an array", "messages")),
        },
        _ => Vec::new(),
    };

    let timeout_s = match body.get("timeout_s") {
        Some(v) if py_truthy(v) => {
            py_to_float(v).ok_or_else(|| bad_request("timeout_s must be a number", "timeout_s"))?
        }
        _ => 600.0,
    };

    let mut cfg = common_cfg_updates(body);
    if let Some(v) = body.get("stop") {
        cfg.insert("stop".into(), v.clone());
    }
    if let Some(v) = body.get("seed") {
        cfg.insert("seed".into(), v.clone());
    }
    if let Some(v) = body.get("response_format") {
        cfg.insert("responseFormat".into(), v.clone());
    }
    if let Some(v) = body.get("user") {
        cfg.insert("user".into(), v.clone());
    }
    if let Some(v) = body.get("parallel_tool_calls") {
        cfg.insert("parallelToolCalls".into(), v.clone());
    }

    apply_tools_defaults_to_map(&mut cfg, body);
    let ignored_effort = apply_thinking_cfg_to_map(&mut cfg, body, is_opus47, is_cl);

    let opt_id = match body.get("id") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let options = json!({
        "id": opt_id,
        "stream": body.get("stream").is_some_and(py_truthy),
        "timeout_s": timeout_s,
    });

    Ok(json!({
        "messages": messages,
        "cfg": cfg,
        "options": options,
        "ignored_effort": ignored_effort,
    }))
}

fn is_py_eq_one(val: &Value) -> bool {
    match val {
        Value::Bool(true) => true,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i == 1
            } else if let Some(u) = n.as_u64() {
                u == 1
            } else if let Some(f) = n.as_f64() {
                f == 1.0
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Validate client-owned OpenAI function tool declarations and `tool_choice`.
pub fn validate_client_tools(body: &Map<String, Value>) -> CoreUtilsResult<Value> {
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return Err(bad_request("tools must be an array", "tools"));
    };
    let mut names: HashSet<String> = HashSet::with_capacity(tools.len());
    for tool in tools {
        let Some(tool_obj) = tool.as_object() else {
            return Err(bad_request(
                "client tools must be function declarations",
                "tools",
            ));
        };
        let Some(function) = tool_obj.get("function").and_then(Value::as_object) else {
            return Err(bad_request(
                "client tools must be function declarations",
                "tools",
            ));
        };
        if tool_obj.get("type").and_then(Value::as_str) != Some("function") {
            return Err(bad_request(
                "client tools must be function declarations",
                "tools",
            ));
        }
        let Some(name) = function.get("name").and_then(Value::as_str) else {
            return Err(bad_request(
                "client tool names must be nonempty and unique",
                "tools",
            ));
        };
        if name.is_empty() || names.contains(name) {
            return Err(bad_request(
                "client tool names must be nonempty and unique",
                "tools",
            ));
        }
        if let Some(params) = function.get("parameters") {
            if !params.is_null() && !params.is_object() {
                return Err(bad_request(
                    "client tool parameters must be a schema object",
                    "tools",
                ));
            }
        }
        names.insert(name.to_string());
    }

    let choice = body.get("tool_choice").cloned().unwrap_or(Value::Null);
    let is_standard_choice = matches!(choice.as_str(), Some("auto" | "none" | "required"));
    if !choice.is_null() && !is_standard_choice {
        let valid_named = choice.as_object().is_some_and(|c_obj| {
            c_obj.get("type").and_then(Value::as_str) == Some("function")
                && c_obj
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .is_some_and(|n| names.contains(n))
        });
        if !valid_named {
            return Err(bad_request(
                "tool_choice must name a declared client tool",
                "tool_choice",
            ));
        }
    }

    if tools.is_empty()
        && !choice.is_null()
        && choice.as_str() != Some("auto")
        && choice.as_str() != Some("none")
    {
        return Err(bad_request(
            "tool_choice requires declared client tools",
            "tool_choice",
        ));
    }

    if let Some(n_val) = body.get("n") {
        if !is_py_eq_one(n_val) {
            return Err(bad_request("only n=1 is supported", "n"));
        }
    }

    Ok(json!({
        "tools": tools,
        "tool_choice": choice,
    }))
}

// ── Response & streaming builders ──────────────────────────────────

fn last_round_tool_calls(tool_rounds: Option<&Value>) -> Option<&[Value]> {
    let arr = tool_rounds?.as_array()?;
    let last = arr.last()?.as_object()?;
    let tcs = last.get("tool_calls")?.as_array()?;
    if tcs.is_empty() {
        None
    } else {
        Some(tcs.as_slice())
    }
}

/// Build an OpenAI `assistant` message dict from deliverable text + final tool round.
pub fn assistant_message(answer: &str, tool_rounds: Option<&Value>) -> Value {
    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("assistant".into()));
    msg.insert("content".into(), Value::String(answer.to_string()));
    if let Some(tcs) = last_round_tool_calls(tool_rounds) {
        msg.insert("tool_calls".into(), Value::Array(tcs.to_vec()));
    }
    Value::Object(msg)
}

/// Compute OpenAI `(served_model, tofu_attribution_or_null)`.
pub fn model_attribution(payload: &Value) -> CoreUtilsResult<Value> {
    let requested_model = payload
        .get("requested_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (model, served) = responding_models(payload)?;
    let attribution = if served.len() == 1 && served[0] == requested_model {
        Value::Null
    } else {
        json!({
            "requested_model": requested_model,
            "served_models": served,
        })
    };
    Ok(json!({
        "model": model,
        "attribution": attribution,
    }))
}

/// Project one verified direct provider response into an OpenAI `chat.completion`.
pub fn build_direct_openai_response(payload: &Value) -> CoreUtilsResult<Value> {
    let raw_msg = payload_object(payload, "message")?;
    let mut message = Map::new();
    for key in ["role", "content", "tool_calls", "reasoning_content"] {
        if let Some(val) = raw_msg.get(key) {
            message.insert(key.into(), val.clone());
        }
    }
    message
        .entry("role".to_string())
        .or_insert_with(|| Value::String("assistant".into()));
    message.entry("content".to_string()).or_insert(Value::Null);

    let finish_raw = payload
        .get("provider_finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish = openai_finish_reason(finish_raw, false)?;
    let empty_usage = Map::new();
    let usage_map = payload
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_usage);
    let usage = project_completion_usage(usage_map)?;

    let completion_id = payload
        .get("completion_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let created = payload.get("created").and_then(Value::as_i64).unwrap_or(0);

    Ok(json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish,
        }],
        "usage": usage,
    }))
}

/// Build an OpenAI `chat.completion` response from a finished task snapshot.
pub fn build_openai_response(payload: &Value) -> CoreUtilsResult<Value> {
    let requested_id = payload
        .get("requested_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = if requested_id.is_empty() {
        short_id("chatcmpl-", 24)
    } else {
        requested_id.to_string()
    };
    let created = payload.get("created").and_then(Value::as_i64).unwrap_or(0);
    let served_model = payload
        .get("served_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let answer = payload.get("answer").and_then(Value::as_str).unwrap_or("");
    let finish_raw = payload
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let finish = openai_finish_reason(finish_raw, aborted)?;

    let empty_usage = Map::new();
    let usage = payload
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_usage);
    let prompt_tokens =
        py_int_or_chain(&[usage.get("input_tokens"), usage.get("prompt_tokens")], 0)?;
    let completion_tokens = py_int_or_chain(
        &[usage.get("output_tokens"), usage.get("completion_tokens")],
        0,
    )?;
    let total_tokens = py_int_or_chain(&[usage.get("total_tokens")], 0)?;

    let mut body = Map::new();
    body.insert("id".into(), Value::String(id));
    body.insert("object".into(), Value::String("chat.completion".into()));
    body.insert("created".into(), json!(created));
    body.insert("model".into(), Value::String(served_model.to_string()));
    body.insert(
        "choices".into(),
        json!([{
            "index": 0,
            "message": assistant_message(answer, payload.get("tool_rounds")),
            "finish_reason": finish,
        }]),
    );
    body.insert(
        "usage".into(),
        json!({
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": total_tokens,
        }),
    );
    if let Some(attr) = payload.get("attribution") {
        if !attr.is_null() {
            body.insert("tofu".into(), attr.clone());
        }
    }
    Ok(Value::Object(body))
}

/// Build the OpenAI SSE error frame pair (`data: {...}\n\n`, `data: [DONE]\n\n`).
pub fn build_openai_error_frames(message: &str, code: &str) -> CoreUtilsResult<Vec<String>> {
    let err_body = py_json_dumps(&json!({
        "error": {
            "message": message,
            "type": "server_error",
            "code": code,
        },
    }))?;
    Ok(vec![
        format!("data: {err_body}\n\n"),
        "data: [DONE]\n\n".to_string(),
    ])
}

/// Build the verified terminal sequence of OpenAI SSE frames.
pub fn build_openai_terminal_frames(payload: &Value) -> CoreUtilsResult<Vec<String>> {
    let completion_id = payload
        .get("completion_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let created = payload.get("created").and_then(Value::as_i64).unwrap_or(0);
    let mut emitted_role = payload
        .get("emitted_role")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let answer = payload.get("answer").and_then(Value::as_str).unwrap_or("");
    let raw_finish = match payload.get("raw_finish") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let finish = openai_finish_reason(&raw_finish, aborted)?;

    let mut frames = Vec::new();

    if !answer.is_empty() {
        let mut delta = Map::new();
        if !emitted_role {
            delta.insert("role".into(), Value::String("assistant".into()));
            emitted_role = true;
        }
        delta.insert("content".into(), Value::String(answer.to_string()));
        let chunk = openai_completion_chunk(
            completion_id,
            model,
            created,
            Some(Value::Object(delta)),
            None,
        );
        frames.push(format!("data: {}\n\n", py_json_dumps(&chunk)?));
    }

    if let Some(tcs) = last_round_tool_calls(payload.get("tool_rounds")) {
        let mut delta = Map::new();
        if !emitted_role {
            delta.insert("role".into(), Value::String("assistant".into()));
        }
        let indexed: Vec<Value> = tcs
            .iter()
            .enumerate()
            .map(|(i, tc)| {
                let mut item = Map::new();
                item.insert("index".into(), json!(i));
                if let Some(obj) = tc.as_object() {
                    for (k, v) in obj {
                        item.insert(k.clone(), v.clone());
                    }
                }
                Value::Object(item)
            })
            .collect();
        delta.insert("tool_calls".into(), Value::Array(indexed));
        let chunk = openai_completion_chunk(
            completion_id,
            model,
            created,
            Some(Value::Object(delta)),
            None,
        );
        frames.push(format!("data: {}\n\n", py_json_dumps(&chunk)?));
    }

    let mut final_chunk = openai_completion_chunk(
        completion_id,
        model,
        created,
        None,
        Some(Value::String(finish.to_string())),
    );
    if let Some(obj) = final_chunk.as_object_mut() {
        if let Some(usage) = payload.get("usage") {
            if py_truthy(usage) {
                obj.insert("usage".into(), usage.clone());
            }
        }
        if let Some(attr) = payload.get("attribution") {
            if !attr.is_null() {
                obj.insert("tofu".into(), attr.clone());
            }
        }
    }
    frames.push(format!("data: {}\n\n", py_json_dumps(&final_chunk)?));
    frames.push("data: [DONE]\n\n".to_string());
    Ok(frames)
}

/// Build one OpenAI SSE frame carrying a `tofu` native event envelope.
pub fn build_openai_native_event_frame(payload: &Value) -> CoreUtilsResult<String> {
    let completion_id = payload
        .get("completion_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created = payload.get("created").and_then(Value::as_i64).unwrap_or(0);
    let event = payload.get("event").cloned().unwrap_or(Value::Null);
    let chunk = json!({
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": created,
        "choices": [{"index": 0, "delta": {}, "finish_reason": Value::Null}],
        "tofu": event,
    });
    Ok(format!("data: {}\n\n", py_json_dumps(&chunk)?))
}

// ── /v1/models projection ──────────────────────────────────────────

fn req_str<'a>(map: &'a Map<String, Value>, key: &str) -> CoreUtilsResult<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::key_error(key))
}

/// Project an owner's model routing document into the OpenAI `/v1/models` list payload.
pub fn project_models_payload(document: &Map<String, Value>) -> CoreUtilsResult<Value> {
    let accesses_arr = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::key_error("provider_accesses"))?;
    let offerings_arr = document
        .get("offerings")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::key_error("offerings"))?;
    let deployments_arr = document
        .get("deployments")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::key_error("deployments"))?;

    let mut enabled_accesses: HashMap<String, String> = HashMap::new();
    for row in accesses_arr {
        let obj = row
            .as_object()
            .ok_or_else(|| CoreUtilsError::type_error("provider_access row must be an object"))?;
        if obj.get("enabled").is_some_and(py_truthy) {
            let access_id = req_str(obj, "provider_access_id")?.to_string();
            let provider_id = req_str(obj, "provider_id")?.to_string();
            enabled_accesses.insert(access_id, provider_id);
        }
    }

    let mut offerings: HashMap<String, &Map<String, Value>> = HashMap::new();
    for row in offerings_arr {
        let obj = row
            .as_object()
            .ok_or_else(|| CoreUtilsError::type_error("offering row must be an object"))?;
        let enabled = obj.get("enabled").is_some_and(py_truthy);
        let stale = obj.get("stale").is_some_and(py_truthy);
        let access_id = req_str(obj, "provider_access_id")?;
        if enabled && !stale && enabled_accesses.contains_key(access_id) {
            let offering_id = req_str(obj, "offering_id")?.to_string();
            offerings.insert(offering_id, obj);
        }
    }

    let mut deployments: Vec<(&str, &str)> = Vec::new();
    for row in deployments_arr {
        let obj = row
            .as_object()
            .ok_or_else(|| CoreUtilsError::type_error("deployment row must be an object"))?;
        let offering_id = req_str(obj, "offering_id")?;
        if offerings.contains_key(offering_id) {
            let wire_model_id = req_str(obj, "wire_model_id")?;
            deployments.push((offering_id, wire_model_id));
        }
    }
    deployments.sort_unstable();

    let mut official: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut pending: Vec<Value> = Vec::new();

    for (offering_id, wire_model_id) in deployments {
        let offering = offerings[offering_id];
        let access_id = req_str(offering, "provider_access_id")?;
        let provider_id = &enabled_accesses[access_id];
        if req_str(offering, "identity_state")? == "confirmed" {
            let model_ref = offering
                .get("model")
                .and_then(Value::as_object)
                .ok_or_else(|| CoreUtilsError::key_error("model"))?;
            let creator_id = req_str(model_ref, "creator_id")?.to_string();
            let model_id = req_str(model_ref, "model_id")?.to_string();
            official
                .entry((creator_id, model_id))
                .or_default()
                .insert(provider_id.clone());
        } else {
            pending.push(json!({
                "id": wire_model_id,
                "object": "model",
                "owned_by": provider_id,
                "tofu": {
                    "preferred_provider_id": provider_id,
                    "offering_id": offering_id,
                    "pending_identity": true,
                },
            }));
        }
    }

    let mut data: Vec<Value> = official
        .into_iter()
        .map(|((creator_id, model_id), provider_ids)| {
            let providers: Vec<String> = provider_ids.into_iter().collect();
            json!({
                "id": model_id,
                "object": "model",
                "owned_by": creator_id,
                "tofu": {
                    "creator_id": creator_id,
                    "provider_ids": providers,
                },
            })
        })
        .collect();
    data.extend(pending);
    Ok(json!({
        "object": "list",
        "data": data,
    }))
}

// ── RPC entry points ────────────────────────────────────────────────

pub fn op_finish_reason(payload: &Value) -> CoreUtilsResult<Value> {
    let raw_finish = match payload.get("raw_finish") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => py_str(v),
        None => String::new(),
    };
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Value::String(
        openai_finish_reason(&raw_finish, aborted)?.to_string(),
    ))
}

pub fn op_project_completion_usage(payload: &Value) -> CoreUtilsResult<Value> {
    let usage = payload_object(payload, "usage")?;
    project_completion_usage(usage)
}

pub fn op_completion_chunk(payload: &Value) -> CoreUtilsResult<Value> {
    let completion_id = payload
        .get("completion_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let created = payload.get("created").and_then(Value::as_i64).unwrap_or(0);
    let delta = payload.get("delta").cloned();
    let finish_reason = payload.get("finish_reason").cloned();
    Ok(openai_completion_chunk(
        completion_id,
        model,
        created,
        delta,
        finish_reason,
    ))
}

pub fn op_validate_client_tools(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    validate_client_tools(body)
}

pub fn op_assistant_message(payload: &Value) -> CoreUtilsResult<Value> {
    let answer = payload.get("answer").and_then(Value::as_str).unwrap_or("");
    Ok(assistant_message(answer, payload.get("tool_rounds")))
}

pub fn op_error_frames(payload: &Value) -> CoreUtilsResult<Value> {
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    Ok(json!(build_openai_error_frames(message, code)?))
}

pub fn op_terminal_frames(payload: &Value) -> CoreUtilsResult<Value> {
    Ok(json!(build_openai_terminal_frames(payload)?))
}

pub fn op_native_event_frame(payload: &Value) -> CoreUtilsResult<Value> {
    Ok(Value::String(build_openai_native_event_frame(payload)?))
}

pub fn op_models_payload(payload: &Value) -> CoreUtilsResult<Value> {
    let document = payload_object(payload, "document")?;
    project_models_payload(document)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reason_and_usage_projection() {
        assert_eq!(openai_finish_reason("stop", false).unwrap(), "stop");
        assert_eq!(
            openai_finish_reason("tool_use", false).unwrap(),
            "tool_calls"
        );
        assert_eq!(openai_finish_reason("stop", true).unwrap(), "length");
        let err = openai_finish_reason("bad_reason", false).unwrap_err();
        assert_eq!(
            err.message,
            "unsupported verified finish reason: 'bad_reason'"
        );

        let usage_map: Map<String, Value> = serde_json::from_value(json!({
            "input_tokens": 11,
            "output_tokens": 7,
            "_dispatch": {"model": "secret"},
            "prompt_tokens_details": {"cached_tokens": 3}
        }))
        .unwrap();
        let projected = project_completion_usage(&usage_map).unwrap();
        assert_eq!(projected["prompt_tokens"], 11);
        assert_eq!(projected["completion_tokens"], 7);
        assert_eq!(projected["total_tokens"], 18);
        assert!(projected.get("_dispatch").is_none());
        assert_eq!(projected["prompt_tokens_details"]["cached_tokens"], 3);
    }

    #[test]
    fn validate_client_tools_enforces_all_rules() {
        let ok_body: Map<String, Value> = serde_json::from_value(json!({
            "tools": [{"type": "function", "function": {"name": "a", "parameters": {"type": "object"}}}],
            "tool_choice": {"type": "function", "function": {"name": "a"}},
            "n": 1
        }))
        .unwrap();
        assert!(validate_client_tools(&ok_body).is_ok());

        for bad in [
            json!({"tools": null}),
            json!({"tools": {}}),
            json!({"tools": [{"type": "function", "function": {"name": ["bad"]}}]}),
            json!({"tools": [{"type": "function", "function": {"name": "a"}}], "tool_choice": {"type": "function", "function": {"name": []}}}),
            json!({"tools": [], "tool_choice": "required"}),
            json!({"tools": [], "n": 2}),
        ] {
            let map = bad.as_object().unwrap();
            let err = validate_client_tools(map).unwrap_err();
            assert_eq!(err.error_type, "BadRequest");
        }
    }

    #[test]
    fn models_payload_projects_confirmed_and_pending_sorted() {
        let doc: Map<String, Value> = serde_json::from_value(json!({
            "provider_accesses": [
                {"provider_access_id": "acc-a", "provider_id": "provider-a", "enabled": true},
                {"provider_access_id": "acc-b", "provider_id": "provider-b", "enabled": true},
                {"provider_access_id": "acc-off", "provider_id": "provider-off", "enabled": false}
            ],
            "offerings": [
                {
                    "offering_id": "off-1",
                    "provider_access_id": "acc-a",
                    "identity_state": "confirmed",
                    "enabled": true,
                    "stale": false,
                    "model": {"creator_id": "creator-a", "model_id": "alpha"}
                },
                {
                    "offering_id": "off-2",
                    "provider_access_id": "acc-b",
                    "identity_state": "confirmed",
                    "enabled": true,
                    "stale": false,
                    "model": {"creator_id": "creator-a", "model_id": "alpha"}
                },
                {
                    "offering_id": "pending-b",
                    "provider_access_id": "acc-b",
                    "identity_state": "pending_identity",
                    "enabled": true,
                    "stale": false
                }
            ],
            "deployments": [
                {"offering_id": "off-2", "wire_model_id": "alpha-b"},
                {"offering_id": "off-1", "wire_model_id": "alpha-a"},
                {"offering_id": "pending-b", "wire_model_id": "preview-wire"}
            ]
        }))
        .unwrap();
        let res = project_models_payload(&doc).unwrap();
        assert_eq!(res["object"], "list");
        let data = res["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0]["id"], "alpha");
        assert_eq!(
            data[0]["tofu"]["provider_ids"],
            json!(["provider-a", "provider-b"])
        );
        assert_eq!(data[1]["id"], "preview-wire");
        assert_eq!(
            data[1]["tofu"],
            json!({
                "preferred_provider_id": "provider-b",
                "offering_id": "pending-b",
                "pending_identity": true
            })
        );
    }

    #[test]
    fn terminal_frames_carry_indexed_tool_calls_usage_and_attribution() {
        let frames = build_openai_terminal_frames(&json!({
            "completion_id": "chatcmpl-1",
            "model": "fb-model",
            "created": 123,
            "emitted_role": false,
            "answer": "Hello",
            "tool_rounds": [{"tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "w", "arguments": "{}"}}]}],
            "raw_finish": "tool_calls",
            "aborted": false,
            "usage": {"prompt_tokens": 1, "completion_tokens": 2},
            "attribution": {"requested_model": "req", "served_models": ["fb-model"]}
        }))
        .unwrap();
        assert_eq!(frames.len(), 4);
        assert!(frames[0].contains("\"content\": \"Hello\""));
        assert!(frames[1].contains("\"index\": 0"));
        assert!(frames[2].contains("\"finish_reason\": \"tool_calls\""));
        assert!(frames[2].contains("\"tofu\""));
        assert_eq!(frames[3], "data: [DONE]\n\n");
    }
}
