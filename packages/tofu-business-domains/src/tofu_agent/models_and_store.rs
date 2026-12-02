//! Pure-Rust capabilities, harness profile, model/request/result validation,
//! and encrypted store envelope helpers for `tofu_agent`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::as_strict_i64;

const HARNESS_PROFILES: &[&str] = &["auto", "off", "longcat_flash"];
const STORE_SCHEMA_VERSION: i64 = 2;

fn agent_config_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("AgentConfigurationError", msg)
}

fn store_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("ModelRoutingStoreError", msg)
}

fn contains_http_control(s: &str) -> bool {
    s.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
}

fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Some(other) => other.to_string(),
    }
}

// ── Capabilities (`capabilities.py`) ─────────────────────────────────────────

pub fn capabilities_op(payload: &Value) -> RpcResult<Value> {
    let version = payload
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let native_exec = payload
        .get("native_execution")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let native_repo = payload
        .get("native_repository")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model_routing_public = payload
        .get("model_routing_public")
        .cloned()
        .unwrap_or(Value::Null);
    let configured = !model_routing_public.is_null();
    let source = payload
        .get("model_routing_source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("runtime");
    let default_model = payload
        .get("default_model")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()));
    let models = match default_model {
        Some(m) => json!([{"ref": m, "default": true}]),
        None => json!([]),
    };
    let mut thinking: Vec<String> = payload
        .get("thinking_depths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    thinking.sort();
    let mut tool_tags: Vec<String> = payload
        .get("tool_tag_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "memory" && *t != "scheduler")
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    tool_tags.sort();
    let tools_all_defaults = payload
        .get("tools_all_defaults")
        .cloned()
        .unwrap_or_else(|| json!({}));

    Ok(json!({
        "tofu_version": version,
        "api_version": "v1",
        "runtime": "tofu-agent",
        "execution": {
            "backend": if native_exec { "rust" } else { "python" },
            "selection": "trusted runtime composition",
        },
        "repository_extraction": {
            "selection": if native_repo { "native" } else { "reference" },
            "authority": "trusted runtime composition",
            "default": "reference",
        },
        "features": {
            "agent_run": true,
            "streaming": true,
            "task_replay": true,
            "abort": true,
            "idempotency": true,
            "custom_tools": true,
            "custom_tools_modes": ["augment", "exclusive"],
            "trajectory_export": true,
            "database": false,
            "frontend": false,
            "durable_memory": false,
            "durable_scheduler": false,
            "cross_conversation_state": false,
            "model_routing_setup_ui": true,
        },
        "state": {
            "authority": "process-memory",
            "survives_restart": false,
            "resume_scope": "current process lifetime",
        },
        "model_routing": {
            "contract_version": "tofu.model-routing/v2",
            "modes": ["runtime-default", "request-override"],
            "required_fields": ["model_routing", "model", "credential_secrets"],
            "configured": configured,
            "source": source,
            "default": model_routing_public,
        },
        "models": models,
        "config_schema": {
            "thinking": thinking,
            "tool_tags": tool_tags,
            "durable_only_tool_tags": ["memory", "scheduler"],
            "tools_all_defaults": tools_all_defaults,
            "raw_orchestrator_keys": "pass-through",
        },
        "events": {
            "cursor": "absolute next sequence",
            "terminal": ["done", "error", "aborted"],
            "common": [
                "phase", "delta", "delta_reset", "tool_start", "tool_result",
                "tool_output", "retry", "done", "error", "aborted",
            ],
        },
    }))
}

// ── Harness profile (`harness_profile.py`) ───────────────────────────────────

fn validate_profile_str(val: Option<&Value>) -> RpcResult<&str> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(agent_config_err(
            "harnessProfile must be auto, off or longcat_flash",
        ));
    };
    if !HARNESS_PROFILES.contains(&s) {
        return Err(agent_config_err(
            "harnessProfile must be auto, off or longcat_flash",
        ));
    }
    Ok(s)
}

pub fn validate_harness_profile_op(payload: &Value) -> RpcResult<Value> {
    let p = validate_profile_str(payload.get("value"))?;
    Ok(Value::String(p.to_owned()))
}

pub fn apply_harness_profile_op(payload: &Value) -> RpcResult<Value> {
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| agent_config_err("config must be an object"))?;
    let default_val = payload.get("default");
    let raw_profile = cfg.get("harnessProfile").or(default_val);
    let profile = validate_profile_str(raw_profile)?.to_owned();
    let mut result = cfg.clone();
    if profile == "off" {
        return Ok(Value::Object(result));
    }
    result.insert("harnessProfile".to_owned(), Value::String(profile.clone()));
    if profile == "auto" {
        let has_flat = result.contains_key("tools.nativeExposure");
        let has_nested = result
            .get("tools")
            .and_then(Value::as_object)
            .is_some_and(|t| t.contains_key("nativeExposure"));
        if !has_flat && !has_nested {
            result.insert(
                "tools.nativeExposure".to_owned(),
                Value::String("full".to_owned()),
            );
        }
        return Ok(Value::Object(result));
    }
    let overrides = [
        ("nativeExposure", "full"),
        ("toolSearch", "off"),
        ("programmaticCalling", "off"),
    ];
    for (k, v) in overrides {
        result.insert(format!("tools.{k}"), Value::String(v.to_owned()));
    }
    if let Some(tools_obj) = result.get_mut("tools").and_then(Value::as_object_mut) {
        for (k, v) in overrides {
            tools_obj.insert(k.to_owned(), Value::String(v.to_owned()));
        }
    }
    Ok(Value::Object(result))
}

// ── Models (`models.py`) ─────────────────────────────────────────────────────

pub fn validate_secrets_op(payload: &Value) -> RpcResult<Value> {
    let document = payload
        .get("document")
        .and_then(Value::as_object)
        .ok_or_else(|| agent_config_err("model_routing document must be an object"))?;
    let Some(raw_secrets) = payload.get("credential_secrets").and_then(Value::as_object) else {
        return Err(agent_config_err(
            "credential_secrets must be an object keyed by secret_reference",
        ));
    };
    let mut secrets: Map<String, Value> = Map::new();
    for (reference, raw_val) in raw_secrets {
        let key = reference.trim();
        let val = py_str(Some(raw_val)).trim().to_owned();
        if key.is_empty() || key.chars().count() > 256 {
            return Err(agent_config_err(
                "credential_secrets contains an invalid secret_reference",
            ));
        }
        if val.len() > 8192 || contains_http_control(&val) {
            return Err(agent_config_err(
                "credential secret is oversized or contains control characters",
            ));
        }
        secrets.insert(key.to_owned(), Value::String(val));
    }
    let creds = document
        .get("credentials")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut required: BTreeSet<String> = BTreeSet::new();
    let mut all_refs: BTreeSet<String> = BTreeSet::new();
    for row in creds {
        if let Some(ro) = row.as_object() {
            let sref = ro
                .get("secret_reference")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            all_refs.insert(sref.clone());
            let enabled = ro.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let kind = ro.get("kind").and_then(Value::as_str).unwrap_or("");
            if enabled && kind != "local_identity" {
                required.insert(sref);
            }
        }
    }
    let missing: Vec<String> = required
        .into_iter()
        .filter(|r| !secrets.contains_key(r))
        .collect();
    if !missing.is_empty() {
        return Err(agent_config_err(format!(
            "credential_secrets is missing enabled references: {}",
            missing.join(", ")
        )));
    }
    let unknown: Vec<String> = secrets
        .keys()
        .filter(|k| !all_refs.contains(*k))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let mut sorted_unknown = unknown;
        sorted_unknown.sort();
        return Err(agent_config_err(format!(
            "credential_secrets contains unknown references: {}",
            sorted_unknown.join(", ")
        )));
    }
    Ok(Value::Object(secrets))
}

pub fn extract_routing_envelope_op(payload: &Value) -> RpcResult<Value> {
    let Some(obj) = payload.get("value").and_then(Value::as_object) else {
        return Err(agent_config_err("model_routing must be an object"));
    };
    let mut doc = obj.get("model_routing").or_else(|| obj.get("document"));
    if doc.is_none() || doc == Some(&Value::Null) {
        let has_cv = obj.get("contract_version").is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            _ => true,
        });
        if has_cv {
            doc = payload.get("value");
        }
    }
    let Some(doc_val) = doc.filter(|v| v.is_object()) else {
        return Err(agent_config_err(
            "model_routing must contain a full tofu.model-routing/v2 document",
        ));
    };
    let Some(model_val) = obj.get("model").filter(|v| v.is_object()) else {
        return Err(agent_config_err("model must be a structured object"));
    };
    let routing = match obj.get("routing") {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };
    let secrets = match obj.get("credential_secrets") {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };
    Ok(json!({
        "document": doc_val,
        "model": model_val,
        "routing": routing,
        "credential_secrets": secrets,
    }))
}

pub fn model_routing_public_dict_op(payload: &Value) -> RpcResult<Value> {
    let projection = payload
        .get("public_projection")
        .cloned()
        .unwrap_or(Value::Null);
    let model = payload.get("model").cloned().unwrap_or_else(|| json!({}));
    let routing = payload.get("routing").cloned().unwrap_or_else(|| json!({}));
    let mut hints = Map::new();
    if let Some(secs) = payload.get("credential_secrets").and_then(Value::as_object) {
        for (k, v) in secs {
            let non_empty = v.as_str().is_some_and(|s| !s.is_empty());
            hints.insert(
                k.clone(),
                Value::String(if non_empty { "configured" } else { "empty" }.to_owned()),
            );
        }
    }
    Ok(json!({
        "model_routing": projection,
        "model": model,
        "routing": routing,
        "credential_secret_hints": Value::Object(hints),
    }))
}

pub fn validate_request_op(payload: &Value) -> RpcResult<Value> {
    let Some(msgs) = payload.get("messages").and_then(Value::as_array) else {
        return Err(agent_config_err("messages must be a non-empty list"));
    };
    if msgs.is_empty() {
        return Err(agent_config_err("messages must be a non-empty list"));
    }
    for (idx, msg) in msgs.iter().enumerate() {
        let Some(mo) = msg.as_object() else {
            return Err(agent_config_err(format!(
                "messages[{idx}] must be an object"
            )));
        };
        let role = py_str(mo.get("role"));
        if role.trim().is_empty() {
            return Err(agent_config_err(format!(
                "messages[{idx}].role is required"
            )));
        }
    }
    let model = match payload.get("model") {
        None | Some(Value::Null) => Value::Null,
        Some(v) if v.is_object() => v.clone(),
        _ => return Err(agent_config_err("model must be a structured object")),
    };
    let Some(routing) = payload.get("routing").filter(|v| v.is_object()) else {
        return Err(agent_config_err("routing must be an object"));
    };
    let Some(config) = payload.get("config").filter(|v| v.is_object()) else {
        return Err(agent_config_err("config must be an object"));
    };
    let Some(capabilities) = payload.get("capabilities").filter(|v| v.is_object()) else {
        return Err(agent_config_err("capabilities must be an object"));
    };
    let Some(custom_tools) = payload.get("custom_tools").and_then(Value::as_array) else {
        return Err(agent_config_err("tools must be a list"));
    };
    if custom_tools.iter().any(|t| !t.is_object()) {
        return Err(agent_config_err("every tool must be an object"));
    }
    let raw_mode = py_str(payload.get("custom_tools_mode"));
    let mode = if raw_mode.trim().is_empty() {
        "augment".to_owned()
    } else {
        raw_mode.trim().to_ascii_lowercase()
    };
    if mode != "augment" && mode != "exclusive" {
        return Err(agent_config_err(
            "custom_tools_mode must be `augment` or `exclusive`",
        ));
    }
    if mode == "exclusive" && custom_tools.is_empty() {
        return Err(agent_config_err(
            "custom_tools_mode=`exclusive` requires at least one tool",
        ));
    }
    let traj_raw = py_str(payload.get("trajectory")).trim().to_owned();
    let trajectory = if traj_raw.is_empty() {
        Value::Null
    } else {
        Value::String(traj_raw)
    };
    let conversation_id = py_str(payload.get("conversation_id")).trim().to_owned();
    let request_id = py_str(payload.get("request_id")).trim().to_owned();
    let timeout_s = match payload.get("timeout_s") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => {
            let num = match v {
                Value::Number(n) => n.as_f64(),
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            };
            let Some(f) = num.filter(|x| !x.is_nan()) else {
                return Err(agent_config_err("timeout_s must be numeric"));
            };
            if f <= 0.0 {
                return Err(agent_config_err("timeout_s must be positive"));
            }
            json!(f)
        }
    };
    Ok(json!({
        "model": model,
        "routing": routing,
        "config": config,
        "capabilities": capabilities,
        "custom_tools": custom_tools,
        "custom_tools_mode": mode,
        "trajectory": trajectory,
        "conversation_id": conversation_id,
        "request_id": request_id,
        "timeout_s": timeout_s,
    }))
}

pub fn project_result_payload_op(payload: &Value) -> RpcResult<Value> {
    let obj = payload
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("payload must be a mapping"))?;
    let error = match obj.get("error") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(Value::Bool(false)) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(Value::Array(a)) if a.is_empty() => Value::Null,
        Some(other) => json!({
            "kind": "invalid_error",
            "message": py_str(Some(other)),
        }),
    };
    let n_rounds = match obj.get("n_tool_rounds") {
        None | Some(Value::Null) => 0i64,
        Some(v) => v
            .as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .unwrap_or(0),
    };
    let usage = match obj.get("usage") {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => json!({}),
    };
    let tool_calls = match obj.get("tool_calls") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    };
    Ok(json!({
        "id": py_str(obj.get("id")),
        "task_id": py_str(obj.get("task_id")),
        "model": py_str(obj.get("model")),
        "status": py_str(obj.get("status")),
        "finish_reason": py_str(obj.get("finish_reason")),
        "content": py_str(obj.get("content")),
        "thinking": py_str(obj.get("thinking")),
        "usage": usage,
        "n_tool_rounds": n_rounds,
        "error": error,
        "tool_calls": tool_calls,
        "provider_id": py_str(obj.get("provider_id")),
        "trajectory_format": py_str(obj.get("trajectory_format")),
        "trajectory": obj.get("trajectory").cloned().unwrap_or(Value::Null),
    }))
}

pub fn result_is_handoff_op(payload: &Value) -> RpcResult<Value> {
    let finish_reason = payload
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_handoff = matches!(finish_reason, "tool_calls" | "tool_use" | "function_call");
    Ok(Value::Bool(is_handoff))
}

// ── Provider store & setup (`provider_store.py`, `provider_setup.py`) ────────

pub fn secret_hint_op(payload: &Value) -> RpcResult<Value> {
    let raw = py_str(payload.get("value"));
    let normalized = raw.trim();
    if normalized.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= 16 {
        return Ok(Value::String("••••".to_owned()));
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    Ok(Value::String(format!("{prefix}…{suffix}")))
}

pub fn default_config_path_op(payload: &Value) -> RpcResult<Value> {
    let env = payload.get("environ").and_then(Value::as_object);
    let is_nt = payload
        .get("is_nt")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let get_env = |key: &str| -> String {
        env.and_then(|m| m.get(key))
            .map(|v| py_str(Some(v)).trim().to_owned())
            .unwrap_or_default()
    };
    let explicit = get_env("TOFU_AGENT_CONFIG_PATH");
    if !explicit.is_empty() {
        return Ok(json!({"kind": "explicit", "base": explicit}));
    }
    let xdg = get_env("XDG_CONFIG_HOME");
    if !xdg.is_empty() {
        return Ok(json!({"kind": "xdg", "base": xdg}));
    }
    let appdata = get_env("APPDATA");
    if is_nt && !appdata.is_empty() {
        return Ok(json!({"kind": "appdata", "base": appdata}));
    }
    Ok(json!({"kind": "home", "base": ""}))
}

pub fn validate_store_envelope_op(payload: &Value) -> RpcResult<Value> {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("outer");
    if stage == "outer" {
        let doc = payload.get("document").and_then(Value::as_object);
        let Some(d) = doc else {
            return Err(store_err("model-routing settings schema is unsupported"));
        };
        if d.get("schema_version").and_then(as_strict_i64) != Some(STORE_SCHEMA_VERSION) {
            return Err(store_err("model-routing settings schema is unsupported"));
        }
        let Some(stored) = d.get("model_routing").and_then(Value::as_object) else {
            return Err(store_err("model-routing settings payload is invalid"));
        };
        let Some(ct) = stored
            .get("secret_envelope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(store_err("model-routing secret envelope is missing"));
        };
        return Ok(json!({
            "ciphertext": ct,
            "document": stored.get("document").cloned().unwrap_or_else(|| json!({})),
            "model": stored.get("model").cloned().unwrap_or_else(|| json!({})),
            "routing": stored.get("routing").cloned().unwrap_or_else(|| json!({})),
        }));
    }
    let Some(secrets) = payload.get("secrets").and_then(Value::as_object) else {
        return Err(store_err("model-routing secret envelope is invalid"));
    };
    if secrets.get("schema_version").and_then(as_strict_i64) != Some(STORE_SCHEMA_VERSION) {
        return Err(store_err("model-routing secret envelope is invalid"));
    }
    Ok(json!({
        "credential_secrets": secrets
            .get("credential_secrets")
            .cloned()
            .unwrap_or_else(|| json!({})),
    }))
}

fn sort_json_keys(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), sort_json_keys(v)))
                .collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

pub fn build_store_document_op(payload: &Value) -> RpcResult<Value> {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("secret");
    if stage == "secret" {
        let secrets = payload
            .get("credential_secrets")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let sorted = sort_json_keys(&json!({
            "schema_version": STORE_SCHEMA_VERSION,
            "credential_secrets": secrets,
        }));
        let encoded = serde_json::to_string(&sorted).map_err(|e| store_err(e.to_string()))?;
        return Ok(Value::String(encoded));
    }
    let doc = sort_json_keys(&json!({
        "schema_version": STORE_SCHEMA_VERSION,
        "model_routing": {
            "document": payload.get("document").cloned().unwrap_or_else(|| json!({})),
            "model": payload.get("model").cloned().unwrap_or_else(|| json!({})),
            "routing": payload.get("routing").cloned().unwrap_or_else(|| json!({})),
            "secret_envelope": payload.get("ciphertext").cloned().unwrap_or(Value::Null),
        },
    }));
    let pretty = serde_json::to_string_pretty(&doc).map_err(|e| store_err(e.to_string()))?;
    Ok(Value::String(format!("{pretty}\n")))
}

pub fn setup_snapshot_op(payload: &Value) -> RpcResult<Value> {
    let model_routing = payload.get("model_routing").cloned().unwrap_or(Value::Null);
    let configured = !model_routing.is_null();
    let has_default_model = payload
        .get("has_default_model")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let editable = payload
        .get("editable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let load_error = payload
        .get("load_error")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!({
        "configured": configured,
        "ready": configured && has_default_model,
        "editable": editable,
        "source": source,
        "load_error": load_error,
        "model_routing": model_routing,
        "storage": {
            "kind": "encrypted-file",
            "secret_values_returned": false,
            "contract_version": "tofu.model-routing/v2",
        },
    }))
}
