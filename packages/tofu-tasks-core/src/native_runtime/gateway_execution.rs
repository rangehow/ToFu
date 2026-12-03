//! Pure-Rust ops for `lib/tasks_pkg/native_gateway.py` and
//! `lib/tasks_pkg/native_execution.py`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{
    nonempty_str, opt_str, py_json_dumps, strict_bool, strict_i64, strict_u64,
};

const VALID_PERMISSIONS: &[&str] = &["read", "write", "approval"];
const COUNTER_ENCODINGS: &[&str] = &["cl100k_base", "o200k_base"];
const COUNTER_OUTPUT_FIELDS: &[&str] = &["max_tokens", "max_completion_tokens"];
const COUNTER_REQUIRED_KEYS: &[&str] = &[
    "encoding",
    "output_field",
    "input_bytes",
    "text_bytes",
    "tool_json_bytes",
    "depth",
    "worker_stack_bytes",
];

fn valid_ack_budget_internal(profile: &Map<String, Value>) -> bool {
    if !profile.contains_key("ack_ms") {
        return false;
    }
    match profile.get("ack_ms") {
        Some(Value::Null) => true,
        Some(v) => strict_u64(Some(v)).is_some_and(|ms| ms >= 1),
        None => false,
    }
}

fn gateway_serialize_tool_catalog(payload: &Value) -> RpcResult<Value> {
    let Some(tool_list) = payload.get("tool_list").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "Native tool catalog requires prepared function definitions",
        ));
    };
    let explicit_permissions = payload.get("permissions").and_then(Value::as_object);
    let writes: HashSet<&str> = payload
        .get("writes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let confirmations: HashSet<&str> = payload
        .get("confirmations")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let projected_descriptions = payload
        .get("projected_descriptions")
        .and_then(Value::as_object);

    let mut catalog = Map::new();
    let mut declared: HashSet<String> = HashSet::new();

    for definition in tool_list {
        let Some(def_obj) = definition.as_object() else {
            return Err(RpcError::value_error(
                "Native tool catalog cannot represent this prepared tool",
            ));
        };
        let allowed_def_keys =
            |k: &String| matches!(k.as_str(), "type" | "function" | "decoded_result_schema");
        let Some(func_obj) = def_obj.get("function").and_then(Value::as_object) else {
            return Err(RpcError::value_error(
                "Native tool catalog cannot represent this prepared tool",
            ));
        };
        if def_obj.get("type").and_then(Value::as_str) != Some("function")
            || !def_obj.keys().all(allowed_def_keys)
        {
            return Err(RpcError::value_error(
                "Native tool catalog cannot represent this prepared tool",
            ));
        }

        let name = nonempty_str(func_obj.get("name"));
        let allowed_fn_keys =
            |k: &String| matches!(k.as_str(), "name" | "description" | "parameters");
        let desc_valid = matches!(func_obj.get("description"), None | Some(Value::String(_)));
        if name.is_none()
            || declared.contains(name.unwrap())
            || !func_obj.keys().all(allowed_fn_keys)
            || !func_obj.get("parameters").is_some_and(Value::is_object)
            || !desc_valid
        {
            return Err(RpcError::value_error(
                "Native tool catalog definition is invalid or duplicated",
            ));
        }
        let name = name.unwrap();
        let description = if def_obj.contains_key("decoded_result_schema") {
            projected_descriptions
                .and_then(|m| m.get(name))
                .and_then(Value::as_str)
                .unwrap_or_else(|| opt_str(func_obj.get("description")))
        } else {
            opt_str(func_obj.get("description"))
        };
        declared.insert(name.to_string());

        let permission = if let Some(perms) = explicit_permissions {
            let Some(p_val) = perms.get(name) else {
                continue;
            };
            p_val.as_str().unwrap_or("")
        } else if confirmations.contains(name) {
            "approval"
        } else if writes.contains(name) {
            "write"
        } else {
            "read"
        };
        if !VALID_PERMISSIONS.contains(&permission) {
            return Err(RpcError::value_error(
                "Native tool catalog permission is invalid",
            ));
        }

        catalog.insert(
            name.to_string(),
            json!({
                "name": name,
                "description": description,
                "contractVersion": "tofu.tool-contract/v2",
                "permission": permission,
                "arguments_schema": func_obj.get("parameters").cloned().unwrap_or(json!({})),
            }),
        );
    }

    if let Some(perms) = explicit_permissions {
        if perms.keys().any(|k| !declared.contains(k)) {
            return Err(RpcError::value_error(
                "Native tool permissions are outside the prepared catalog",
            ));
        }
    }

    let catalog_val = Value::Object(catalog);
    let encoded = py_json_dumps(&catalog_val, true, false, false)?;
    Ok(json!({
        "catalog": catalog_val,
        "encoded": encoded,
    }))
}

fn gateway_init_validate(payload: &Value) -> RpcResult<Value> {
    let Some(_multimodal) = strict_bool(payload.get("multimodal")) else {
        return Err(RpcError::value_error(
            "native gateway media admission must be explicit",
        ));
    };
    if payload.get("search_results_valid") != Some(&Value::Bool(true)) {
        return Err(RpcError::value_error(
            "native gateway search evidence must be a borrowed list",
        ));
    }
    let owner = strict_i64(payload.get("owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_id = nonempty_str(payload.get("task_id"));
    let executor_valid = payload
        .get("executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_source_valid = payload
        .get("round_source_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_calls = strict_i64(payload.get("pending_calls"));
    let pending_bytes = strict_i64(payload.get("pending_bytes"));

    if owner.is_none()
        || task_user_id != owner
        || task_id.is_none()
        || !executor_valid
        || !round_source_valid
        || pending_calls.is_none_or(|n| n <= 0)
        || pending_bytes.is_none_or(|n| n <= 0)
    {
        return Err(RpcError::value_error(
            "native gateway requires explicit owned bounded composition",
        ));
    }

    let Some(perms) = payload.get("permissions").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native gateway permission is not declared",
        ));
    };
    if perms
        .values()
        .any(|v| v.as_str().is_none_or(|s| !VALID_PERMISSIONS.contains(&s)))
    {
        return Err(RpcError::value_error(
            "native gateway permission is not declared",
        ));
    }

    let declared: HashSet<String> = payload
        .get("tool_list")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    let target = obj
                        .get("function")
                        .and_then(Value::as_object)
                        .unwrap_or(obj);
                    target
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();

    if perms.keys().any(|k| !declared.contains(k)) {
        return Err(RpcError::value_error(
            "native gateway names are not in the prepared application catalog",
        ));
    }
    Ok(json!({"ok": true}))
}

fn gateway_check_identity(payload: &Value) -> RpcResult<Value> {
    let closed = payload
        .get("closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_status = payload.get("task_status").and_then(Value::as_str);
    let req_name = payload.get("req_name").and_then(Value::as_str);
    let perm_names: HashSet<&str> = payload
        .get("permission_names")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let ok = !closed
        && owner.is_some()
        && req_owner == owner
        && task_id.is_some()
        && req_task_id == task_id
        && task_actual_id == task_id
        && task_user_id == owner
        && matches!(task_status, Some("pending" | "running"))
        && req_name.is_some_and(|n| perm_names.contains(n));
    if !ok {
        return Err(RpcError::value_error(
            "native application tool ownership changed",
        ));
    }
    Ok(json!({"ok": true}))
}

fn gateway_proof(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").unwrap_or(&Value::Null);
    let arguments = payload.get("arguments").unwrap_or(&Value::Null);
    let caller = payload.get("caller").unwrap_or(&Value::Null);
    let proof = py_json_dumps(&json!([name, arguments, caller]), false, true, true)?;
    let byte_len = proof.len();
    Ok(json!({
        "proof": proof,
        "byte_len": byte_len,
    }))
}

fn gateway_prepare_effects_match(payload: &Value) -> RpcResult<Value> {
    let closed = payload
        .get("closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let response_round = strict_i64(payload.get("response_round"));
    let round_num = strict_i64(payload.get("round_num"));
    let has_pending = payload
        .get("has_pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if closed || response_round.is_none() || response_round != round_num || has_pending {
        return Err(RpcError::value_error(
            "native recovery has no settled unentered tool batch",
        ));
    }

    let prepared_entries = payload
        .get("prepared_entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let calls = payload
        .get("calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut entries: HashMap<&str, (&Value, usize)> = HashMap::new();
    for (idx, item) in prepared_entries.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(RpcError::value_error(
                "native recovery occurrence is ambiguous",
            ));
        };
        let Some(identity) = obj.get("identity").and_then(Value::as_str) else {
            return Err(RpcError::value_error(
                "native recovery occurrence is ambiguous",
            ));
        };
        if entries.contains_key(identity) {
            return Err(RpcError::value_error(
                "native recovery occurrence is ambiguous",
            ));
        }
        let expected_call = obj.get("expected_call").unwrap_or(&Value::Null);
        entries.insert(identity, (expected_call, idx));
    }

    if entries.len() != calls.len() {
        return Err(RpcError::value_error(
            "native recovery requires the complete prepared batch",
        ));
    }
    for call in calls {
        let cid = call.get("id").and_then(Value::as_str);
        if cid.is_none_or(|id| !entries.contains_key(id)) {
            return Err(RpcError::value_error(
                "native recovery requires the complete prepared batch",
            ));
        }
    }

    let mut ordered_indices = Vec::with_capacity(calls.len());
    for call in calls {
        let cid = call.get("id").and_then(Value::as_str).unwrap();
        let (expected_call, idx) = entries[cid];
        if call != expected_call {
            return Err(RpcError::value_error(
                "native recovery tool identity changed",
            ));
        }
        ordered_indices.push(idx);
    }

    Ok(json!({"ordered_indices": ordered_indices}))
}

fn gateway_prepare_response_plan(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("preflight");
    if phase == "preflight" {
        let closed = payload
            .get("closed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let owner = strict_i64(payload.get("owner"));
        let req_owner = strict_i64(payload.get("req_owner"));
        let task_id = payload.get("task_id").and_then(Value::as_str);
        let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
        let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
        let task_user_id = strict_i64(payload.get("task_user_id"));

        if owner.is_none()
            || req_owner != owner
            || task_id.is_none()
            || req_task_id != task_id
            || task_actual_id != task_id
            || task_user_id != owner
            || closed
        {
            return Err(RpcError::value_error(
                "native sibling declaration ownership changed",
            ));
        }
        let Some(calls) = payload.get("calls").and_then(Value::as_array) else {
            return Err(RpcError::value_error(
                "native sibling declaration is missing",
            ));
        };
        let tool_order_present = payload
            .get("tool_order_present")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let concurrent = payload
            .get("concurrent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if tool_order_present != concurrent {
            return Err(RpcError::value_error(
                "native call order composition differs",
            ));
        }
        if payload.get("aborted") == Some(&Value::Bool(true)) {
            return Ok(json!({"aborted": true, "candidates": []}));
        }
        let permissions: HashSet<&str> = payload
            .get("permission_names")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        // Validate finite JSON on calls and pre-filter calls whose function.name is in permissions.
        let _ = py_json_dumps(&Value::Array(calls.clone()), true, false, false)?;
        let mut candidates = Vec::new();
        for (idx, call) in calls.iter().enumerate() {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let Some(func_obj) = call_obj.get("function").and_then(Value::as_object) else {
                continue;
            };
            let Some(name) = func_obj.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !permissions.contains(name) {
                continue;
            }
            let raw_args = func_obj.get("arguments").and_then(Value::as_str);
            let parsed_args = match raw_args.and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                Some(v) => v,
                None => continue,
            };
            candidates.push(json!({
                "index": idx,
                "name": name,
                "arguments": parsed_args,
                "caller": call_obj.get("caller").cloned().unwrap_or(Value::Null),
                "call": call,
            }));
        }
        return Ok(json!({
            "aborted": false,
            "candidates": candidates,
        }));
    }

    // phase == "finalize"
    let parsed_items = payload
        .get("parsed_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let model_ids = payload
        .get("model_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let proofs_len = strict_u64(payload.get("proofs_len")).unwrap_or(0) as usize;
    if parsed_items.len() != proofs_len {
        return Err(RpcError::value_error(
            "native sibling parser lost an occurrence",
        ));
    }
    let charge = strict_u64(payload.get("charge")).unwrap_or(0);
    let pending_bytes = strict_u64(payload.get("pending_bytes")).unwrap_or(0);
    if charge > pending_bytes {
        return Err(RpcError::value_error(
            "native sibling declaration exceeds the owned pending-byte bound",
        ));
    }

    let concurrent = payload
        .get("concurrent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut remapped_order = Map::new();
    if concurrent {
        let mut model_of: HashMap<&str, Value> = HashMap::new();
        for (item, mid) in parsed_items.iter().zip(model_ids.iter()) {
            if let Some(pid) = item.get("parsed_id").and_then(Value::as_str) {
                model_of.insert(pid, mid.clone());
            }
        }
        if let Some(raw_order) = payload.get("raw_order").and_then(Value::as_object) {
            for (call_id, before_val) in raw_order {
                let mapped_key = model_of
                    .get(call_id.as_str())
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::key_error(call_id.clone()))?;
                let before_arr = before_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
                let mut mapped_before = Vec::with_capacity(before_arr.len());
                for earlier in before_arr {
                    let eid = earlier.as_str().unwrap_or("");
                    let mapped_earlier = model_of
                        .get(eid)
                        .cloned()
                        .ok_or_else(|| RpcError::key_error(eid.to_string()))?;
                    mapped_before.push(mapped_earlier);
                }
                remapped_order.insert(mapped_key.to_string(), Value::Array(mapped_before));
            }
        }
    }

    let permissions = payload.get("permissions").and_then(Value::as_object);
    let mut dispatched_indices = Vec::new();
    for (idx, item) in parsed_items.iter().enumerate() {
        let tool_name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if permissions
            .and_then(|p| p.get(tool_name))
            .and_then(Value::as_str)
            == Some("read")
        {
            dispatched_indices.push(idx);
        }
    }

    Ok(json!({
        "order": Value::Object(remapped_order),
        "dispatched_indices": dispatched_indices,
    }))
}

fn gateway_validate_execute_result(payload: &Value) -> RpcResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let parsed_id = payload.get("parsed_id").and_then(Value::as_str);
    let multimodal = payload
        .get("multimodal")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let tool_results: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .collect();
    if tool_results.len() != 1
        || tool_results[0].get("tool_call_id").and_then(Value::as_str) != parsed_id
    {
        return Err(RpcError::runtime_error(
            "canonical gateway did not settle one exact tool result",
        ));
    }
    let content = tool_results[0]
        .get("content")
        .cloned()
        .unwrap_or(Value::Null);
    let needs_multimodal_validation = if content.is_string() {
        false
    } else if !multimodal {
        return Err(RpcError::value_error(
            "native feedback requires a declared multimodal adapter",
        ));
    } else {
        true
    };
    Ok(json!({
        "content": content,
        "needs_multimodal_validation": needs_multimodal_validation,
    }))
}

fn execution_rounds_check(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let live = payload.get("live").and_then(Value::as_bool).unwrap_or(true);
    let task_status = payload.get("task_status").and_then(Value::as_str);

    let ok = task_id.is_some()
        && req_task_id == task_id
        && task_actual_id == task_id
        && owner.is_some()
        && req_owner == owner
        && task_user_id == owner
        && (!live || matches!(task_status, Some("pending" | "running")));
    if !ok {
        return Err(RpcError::value_error(
            "native round delivery requires an owned live task",
        ));
    }
    Ok(json!({"ok": true}))
}

fn execution_project_text_validate(payload: &Value) -> RpcResult<Value> {
    let delta_task_id = payload.get("delta_task_id").and_then(Value::as_str);
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let delta_owner = strict_i64(payload.get("delta_owner"));
    let task_status = payload.get("task_status").and_then(Value::as_str);

    if task_id.is_none()
        || delta_task_id != task_id
        || task_user_id.is_none()
        || delta_owner != task_user_id
        || !matches!(task_status, Some("pending" | "running"))
    {
        return Err(RpcError::value_error(
            "native text projection requires an owned live task",
        ));
    }
    let channel = payload.get("channel").and_then(Value::as_str);
    let text = nonempty_str(payload.get("text"));
    if !matches!(channel, Some("content" | "reasoning")) || text.is_none() {
        return Err(RpcError::value_error(
            "native text projection requires a nonempty text channel",
        ));
    }
    let field = if channel == Some("content") {
        "content"
    } else {
        "thinking"
    };

    if let Some(prev) = payload.get("previous") {
        if !prev.is_string() {
            return Err(RpcError::value_error(
                "native text projection task text invalid",
            ));
        }
    }
    Ok(json!({
        "field": field,
        "text": text.unwrap(),
    }))
}

fn execution_prepare_template_validate(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("preflight");
    if phase == "preflight" {
        let task_user_id = strict_i64(payload.get("task_user_id"));
        let meta = payload.get("metadata").and_then(Value::as_object);
        let meta_owner = meta.and_then(|m| strict_i64(m.get("owner_user_id")));
        let task_id = nonempty_str(payload.get("task_id"));
        let logical_model = meta.and_then(|m| nonempty_str(m.get("logical_model")));
        let wire_model = meta.and_then(|m| nonempty_str(m.get("wire_model")));
        let has_profile =
            meta.is_some_and(|m| m.get("inference_profile").is_some_and(Value::is_object));
        if task_user_id.is_none()
            || meta_owner != task_user_id
            || task_id.is_none()
            || logical_model.is_none()
            || wire_model.is_none()
            || !has_profile
        {
            return Err(RpcError::value_error(
                "native generation template requires an owned selected route",
            ));
        }
        let config_val = payload.get("config").unwrap_or(&Value::Null);
        let config_obj = if config_val.is_null() {
            Map::new()
        } else if let Some(obj) = config_val.as_object() {
            obj.clone()
        } else {
            return Err(RpcError::value_error(
                "native generation task configuration invalid",
            ));
        };
        let mut config_with_model = config_obj;
        config_with_model.insert(
            "model".to_string(),
            Value::String(logical_model.unwrap().to_string()),
        );
        return Ok(json!({
            "config_with_model": Value::Object(config_with_model),
            "logical_model": logical_model.unwrap(),
            "wire_model": wire_model.unwrap(),
        }));
    }

    if phase == "clamp" {
        let logical_model = payload
            .get("logical_model")
            .and_then(Value::as_str)
            .unwrap_or("");
        let resolved_model = payload
            .get("resolved_model")
            .and_then(Value::as_str)
            .unwrap_or("");
        if resolved_model != logical_model {
            return Err(RpcError::value_error(
                "native generation configuration changes the selected model",
            ));
        }
        let mut output = strict_i64(payload.get("max_tokens")).unwrap_or(0);
        if let Some(cap_val) = payload.get("max_output_tokens") {
            if !cap_val.is_null() {
                let Some(cap) = strict_i64(Some(cap_val)) else {
                    return Err(RpcError::value_error(
                        "native generation route output limit invalid",
                    ));
                };
                if cap < 0 {
                    return Err(RpcError::value_error(
                        "native generation route output limit invalid",
                    ));
                }
                if cap > 0 {
                    output = output.min(cap);
                }
            }
        }
        return Ok(json!({"output": output}));
    }

    // phase == "finalize"
    let Some(body) = payload.get("body").and_then(Value::as_object) else {
        return Err(RpcError::value_error("native generation body invalid"));
    };
    let wire_model = payload
        .get("wire_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut template = Map::new();
    for (k, v) in body {
        if !k.starts_with('_') {
            template.insert(k.clone(), v.clone());
        }
    }
    template.insert("model".to_string(), Value::String(wire_model.to_string()));
    Ok(Value::Object(template))
}

fn execution_prepare_counter(payload: &Value) -> RpcResult<Value> {
    let profile = payload.get("profile").and_then(Value::as_object);
    let logical_model = payload
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| nonempty_str(m.get("logical_model")));
    if profile.is_none() || logical_model.is_none() {
        return Err(RpcError::value_error(
            "native application counter requires a selected model and bounds",
        ));
    }
    let template = payload
        .get("template")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let fields: Vec<&str> = COUNTER_OUTPUT_FIELDS
        .iter()
        .copied()
        .filter(|k| template.contains_key(*k))
        .collect();
    if fields.len() != 1 {
        return Err(RpcError::value_error(
            "native application counter requires one output field",
        ));
    }
    let output_field = fields[0];
    let default_encoding = payload
        .get("default_encoding")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut counter = profile.unwrap().clone();
    counter
        .entry("encoding".to_string())
        .or_insert_with(|| Value::String(default_encoding.to_string()));
    counter
        .entry("output_field".to_string())
        .or_insert_with(|| Value::String(output_field.to_string()));

    let required_set: HashSet<&str> = COUNTER_REQUIRED_KEYS.iter().copied().collect();
    let actual_set: HashSet<&str> = counter.keys().map(String::as_str).collect();
    if actual_set != required_set
        || counter.get("output_field").and_then(Value::as_str) != Some(output_field)
    {
        return Err(RpcError::value_error(
            "native application counter fields differ from generation",
        ));
    }

    // Validate each field per MODEL_COUNTER_SCHEMA
    let encoding_ok = counter
        .get("encoding")
        .and_then(Value::as_str)
        .is_some_and(|e| COUNTER_ENCODINGS.contains(&e));
    if !encoding_ok {
        return Err(RpcError::value_error(
            "native application counter bound invalid: encoding",
        ));
    }
    let output_ok = counter
        .get("output_field")
        .and_then(Value::as_str)
        .is_some_and(|f| COUNTER_OUTPUT_FIELDS.contains(&f));
    if !output_ok {
        return Err(RpcError::value_error(
            "native application counter bound invalid: output_field",
        ));
    }

    let int_bounds: &[(&str, u64, u64)] = &[
        ("input_bytes", 1, u64::MAX),
        ("text_bytes", 1, u64::MAX),
        ("tool_json_bytes", 1, u64::MAX),
        ("depth", 1, 128),
        ("worker_stack_bytes", 262_144, u64::MAX),
    ];
    for &(name, min_v, max_v) in int_bounds {
        let Some(val) = strict_u64(counter.get(name)) else {
            return Err(RpcError::value_error(format!(
                "native application counter bound invalid: {name}"
            )));
        };
        if val < min_v || val > max_v {
            return Err(RpcError::value_error(format!(
                "native application counter bound invalid: {name}"
            )));
        }
    }

    Ok(Value::Object(counter))
}

fn execution_run_task_validate(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("preflight");

    if phase == "preflight" {
        if payload.get("lifetime_ok") != Some(&Value::Bool(true)) {
            return Err(RpcError::value_error(
                "native task requires its declared lifetime without durable transient ports",
            ));
        }
        if payload.get("project_terminal_callable") != Some(&Value::Bool(true)) {
            return Err(RpcError::value_error(
                "native application terminal projector must be callable",
            ));
        }
        if payload.get("after_terminal_present") == Some(&Value::Bool(true))
            && payload.get("after_terminal_callable") != Some(&Value::Bool(true))
        {
            return Err(RpcError::value_error(
                "native application completion callback must be callable",
            ));
        }
        if payload.get("prepare_template_present") == Some(&Value::Bool(true))
            && payload.get("prepare_template_callable") != Some(&Value::Bool(true))
        {
            return Err(RpcError::value_error(
                "native application generation template must be callable",
            ));
        }

        let Some(cfg) = payload.get("configuration").and_then(Value::as_object) else {
            return Err(RpcError::value_error(
                "native application execution requires owned terminal admission",
            ));
        };
        let profile = cfg.get("terminal_persistence").and_then(Value::as_object);
        let task_id = payload.get("task_id").and_then(Value::as_str);
        let client_owner = strict_i64(payload.get("client_owner"));
        let client_frame_bytes = strict_i64(payload.get("client_frame_bytes")).unwrap_or(0);
        let profile_valid = profile.is_some_and(|p| {
            let fb = strict_i64(p.get("frame_bytes"));
            let attempts = strict_i64(p.get("attempts"));
            fb.is_some_and(|v| v > 0 && v <= client_frame_bytes)
                && attempts.is_some_and(|v| v > 0)
                && valid_ack_budget_internal(p)
        });
        if !profile_valid
            || task_id.is_none()
            || cfg.get("task_id").and_then(Value::as_str) != task_id
            || client_owner.is_none()
            || strict_i64(cfg.get("owner_user_id")) != client_owner
        {
            return Err(RpcError::value_error(
                "native application execution requires owned terminal admission",
            ));
        }
        if payload.get("has_abort_signal") != Some(&Value::Bool(true)) {
            return Err(RpcError::value_error(
                "native task requires the owned task notification signal",
            ));
        }

        let mut next_cfg = cfg.clone();
        let provided_deadline = if cfg.contains_key("deadline_unix_ms") {
            let Some(v) = strict_u64(cfg.get("deadline_unix_ms")) else {
                return Err(RpcError::value_error(
                    "native application absolute deadline invalid",
                ));
            };
            Some(v)
        } else {
            None
        };
        if let Some(task_deadline) = strict_u64(payload.get("task_deadline_unix_ms")) {
            let effective = match provided_deadline {
                Some(pd) => task_deadline.min(pd),
                None => task_deadline,
            };
            next_cfg.insert("deadline_unix_ms".to_string(), json!(effective));
        }

        // Default model_control unpriced check when pricing_resolver is None & model_policy is None
        let has_pricing_resolver = payload
            .get("has_pricing_resolver")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_model_policy = payload
            .get("has_model_policy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut create_default_model_account = false;
        if !has_pricing_resolver && !has_model_policy && next_cfg.contains_key("model_control") {
            let control = next_cfg.get("model_control").and_then(Value::as_object);
            let pricing_flag = control.and_then(|c| c.get("pricing"));
            let pricing_is_false = matches!(pricing_flag, None | Some(Value::Bool(false)));
            if control.is_none()
                || !pricing_is_false
                || !next_cfg.get("model_counter").is_some_and(Value::is_object)
                || next_cfg.contains_key("token_admission")
            {
                return Err(RpcError::value_error(
                    "native default model account requires one unpriced counter authority",
                ));
            }
            create_default_model_account = true;
        }

        return Ok(json!({
            "configuration": Value::Object(next_cfg),
            "create_default_model_account": create_default_model_account,
        }));
    }

    // phase == "gateway": validates gateway composition, concurrency, parallel_tool_names, progress, siblings, approval
    let Some(cfg) = payload.get("configuration").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native application gateway composition differs",
        ));
    };
    let mut next_cfg = cfg.clone();

    let gw_valid_type_and_owners = payload
        .get("gw_owners_match")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let gw_multimodal = payload
        .get("gw_multimodal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let gw_perms = payload.get("gw_permissions").and_then(Value::as_object);
    let cfg_tools = next_cfg.get("tools").and_then(Value::as_object);
    let expected_multimodal =
        next_cfg.get("tool_feedback").and_then(Value::as_str) == Some("multimodal");

    let tools_match = match (gw_perms, cfg_tools) {
        (Some(gp), Some(ct)) => {
            gp.len() == ct.len()
                && gp.iter().all(|(name, perm)| {
                    ct.get(name)
                        .and_then(Value::as_object)
                        .and_then(|t| t.get("permission"))
                        == Some(perm)
                })
        }
        (Some(gp), None) => gp.is_empty(),
        _ => false,
    };

    if !gw_valid_type_and_owners || gw_multimodal != expected_multimodal || !tools_match {
        return Err(RpcError::value_error(
            "native application gateway composition differs",
        ));
    }
    if payload.get("has_callbacks_or_policies") == Some(&Value::Bool(true)) {
        return Err(RpcError::value_error(
            "native application gateway has one callback/policy owner",
        ));
    }

    let has_parallel_key = next_cfg.contains_key("parallel_tool_names");
    let concurrent_val = next_cfg.get("concurrent_tool_dispatch");
    let concurrent = match concurrent_val {
        None => !has_parallel_key,
        Some(v) => strict_bool(Some(v)).ok_or_else(|| {
            RpcError::value_error(
                "native application concurrent dispatch excludes read qualification",
            )
        })?,
    };
    if concurrent && has_parallel_key {
        return Err(RpcError::value_error(
            "native application concurrent dispatch excludes read qualification",
        ));
    }

    let mut parallel_names: Vec<String> = Vec::new();
    if concurrent {
        next_cfg.insert("concurrent_tool_dispatch".to_string(), Value::Bool(true));
    } else {
        let gw_parallel: HashSet<String> = payload
            .get("gw_parallel_names")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(provided) = next_cfg.get("parallel_tool_names") {
            let Some(arr) = provided.as_array() else {
                return Err(RpcError::value_error(
                    "native application parallel tools differ from canonical scheduling policy",
                ));
            };
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(RpcError::value_error(
                        "native application parallel tools differ from canonical scheduling policy",
                    ));
                };
                if !gw_parallel.contains(s) || !seen.insert(s) {
                    return Err(RpcError::value_error(
                        "native application parallel tools differ from canonical scheduling policy",
                    ));
                }
                parallel_names.push(s.to_string());
            }
        } else {
            let mut sorted: Vec<String> = gw_parallel.into_iter().collect();
            sorted.sort();
            parallel_names = sorted;
        }
        next_cfg.remove("concurrent_tool_dispatch");
        next_cfg.insert("parallel_tool_names".to_string(), json!(parallel_names));
    }

    let no_progress = next_cfg
        .get("no_progress_rounds")
        .cloned()
        .unwrap_or(json!(0));
    let terminal_failures = next_cfg
        .get("nonretryable_failure_rounds")
        .cloned()
        .unwrap_or(json!(0));
    let enable_progress = next_cfg.get("progress_control") == Some(&Value::Bool(true))
        || no_progress != json!(0)
        || terminal_failures != json!(0);
    if enable_progress && payload.get("has_rounds_policy") != Some(&Value::Bool(true)) {
        return Err(RpcError::value_error(
            "native gateway progress requires round settlement",
        ));
    }

    let has_wire_or_file = payload
        .get("has_wire_or_file_recovery")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enable_siblings = has_wire_or_file || !parallel_names.is_empty() || concurrent;
    if enable_siblings {
        next_cfg.insert("tool_sibling_control".to_string(), Value::Bool(true));
    }

    let needs_approval_policy = next_cfg.contains_key("approval_control")
        || gw_perms.is_some_and(|gp| gp.values().any(|v| v.as_str().is_some_and(|p| p != "read")));

    Ok(json!({
        "configuration": Value::Object(next_cfg),
        "concurrent": concurrent,
        "enable_progress": enable_progress,
        "no_progress": no_progress,
        "terminal_failures": terminal_failures,
        "enable_siblings": enable_siblings,
        "needs_approval_policy": needs_approval_policy,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "native_runtime.gateway_serialize_tool_catalog" => gateway_serialize_tool_catalog(payload),
        "native_runtime.gateway_init_validate" => gateway_init_validate(payload),
        "native_runtime.gateway_check_identity" => gateway_check_identity(payload),
        "native_runtime.gateway_proof" => gateway_proof(payload),
        "native_runtime.gateway_prepare_effects_match" => gateway_prepare_effects_match(payload),
        "native_runtime.gateway_prepare_response_plan" => gateway_prepare_response_plan(payload),
        "native_runtime.gateway_validate_execute_result" => {
            gateway_validate_execute_result(payload)
        }
        "native_runtime.execution_rounds_check" => execution_rounds_check(payload),
        "native_runtime.execution_project_text_validate" => {
            execution_project_text_validate(payload)
        }
        "native_runtime.execution_prepare_template_validate" => {
            execution_prepare_template_validate(payload)
        }
        "native_runtime.execution_prepare_counter" => execution_prepare_counter(payload),
        "native_runtime.execution_run_task_validate" => execution_run_task_validate(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown native_runtime gateway/execution op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_catalog_assigns_permissions_and_rejects_duplicates() {
        let res = dispatch(
            "native_runtime.gateway_serialize_tool_catalog",
            &json!({
                "tool_list": [
                    {"type": "function", "function": {"name": "read_file", "description": "Read", "parameters": {"type": "object"}}},
                    {"type": "function", "function": {"name": "write_file", "description": "Write", "parameters": {"type": "object"}}},
                    {"type": "function", "function": {"name": "run_cmd", "description": "Run", "parameters": {"type": "object"}}},
                ],
                "writes": ["write_file", "run_cmd"],
                "confirmations": ["run_cmd"],
            }),
        )
        .unwrap();
        assert_eq!(res["catalog"]["read_file"]["permission"], "read");
        assert_eq!(res["catalog"]["write_file"]["permission"], "write");
        assert_eq!(res["catalog"]["run_cmd"]["permission"], "approval");

        let dup = dispatch(
            "native_runtime.gateway_serialize_tool_catalog",
            &json!({
                "tool_list": [
                    {"type": "function", "function": {"name": "dup", "parameters": {}}},
                    {"type": "function", "function": {"name": "dup", "parameters": {}}},
                ]
            }),
        )
        .unwrap_err();
        assert_eq!(
            dup.message,
            "Native tool catalog definition is invalid or duplicated"
        );
    }

    #[test]
    fn gateway_proof_is_utf8_sorted_compact() {
        let res = dispatch(
            "native_runtime.gateway_proof",
            &json!({"name": "write_file", "arguments": {"b": 1, "a": "测试"}, "caller": null}),
        )
        .unwrap();
        assert_eq!(res["proof"], r#"["write_file",{"a":"测试","b":1},null]"#);
    }

    #[test]
    fn prepare_counter_validates_bounds() {
        let ok = dispatch(
            "native_runtime.execution_prepare_counter",
            &json!({
                "metadata": {"logical_model": "gpt-4o"},
                "template": {"max_tokens": 1000},
                "default_encoding": "o200k_base",
                "profile": {
                    "input_bytes": 1024,
                    "text_bytes": 512,
                    "tool_json_bytes": 256,
                    "depth": 64,
                    "worker_stack_bytes": 2097152,
                }
            }),
        )
        .unwrap();
        assert_eq!(ok["encoding"], "o200k_base");
        assert_eq!(ok["output_field"], "max_tokens");

        let bad = dispatch(
            "native_runtime.execution_prepare_counter",
            &json!({
                "metadata": {"logical_model": "gpt-4o"},
                "template": {"max_tokens": 1000},
                "default_encoding": "o200k_base",
                "profile": {
                    "input_bytes": 1024,
                    "text_bytes": 512,
                    "tool_json_bytes": 256,
                    "depth": 999,
                    "worker_stack_bytes": 2097152,
                }
            }),
        )
        .unwrap_err();
        assert_eq!(
            bad.message,
            "native application counter bound invalid: depth"
        );
    }

    #[test]
    fn run_task_validate_gateway_concurrent_and_parallel_modes() {
        let res = dispatch(
            "native_runtime.execution_run_task_validate",
            &json!({
                "phase": "gateway",
                "configuration": {
                    "tools": {"read_file": {"permission": "read"}},
                    "tool_feedback": "text",
                },
                "gw_owners_match": true,
                "gw_multimodal": false,
                "gw_permissions": {"read_file": "read"},
                "gw_parallel_names": ["read_file"],
                "has_callbacks_or_policies": false,
                "has_rounds_policy": true,
                "has_wire_or_file_recovery": false,
            }),
        )
        .unwrap();
        assert_eq!(res["concurrent"], true);
        assert_eq!(res["enable_siblings"], true);
        assert_eq!(res["needs_approval_policy"], false);
        assert_eq!(res["configuration"]["concurrent_tool_dispatch"], true);
        assert_eq!(res["configuration"]["tool_sibling_control"], true);
    }
}
