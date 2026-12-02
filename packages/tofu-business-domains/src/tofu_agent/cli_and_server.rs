//! Pure-Rust CLI, headless HTTP/SSE server helpers, and native SDK
//! configuration validation for `tofu_agent`.

use std::collections::{BTreeSet, HashSet};
use std::net::IpAddr;

use serde_json::{json, Map, Value};
use url::Url;

use crate::error::{RpcError, RpcResult};
use crate::schema::{as_strict_i64, canonical_json_utf8, sha256_hex};

fn agent_config_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("AgentConfigurationError", msg)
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

// ── CLI helpers (`cli.py`) ───────────────────────────────────────────────────

pub fn cli_parse_timeout_op(payload: &Value) -> RpcResult<Value> {
    let raw = py_str(payload.get("value"));
    let text = raw.trim().to_ascii_lowercase();
    if text.is_empty() || text == "none" || text == "null" {
        return Ok(Value::Null);
    }
    let Ok(seconds) = text.parse::<f64>() else {
        return Err(RpcError::value_error(format!("invalid timeout '{raw}'")));
    };
    if seconds.is_nan() {
        return Err(RpcError::value_error(format!("invalid timeout '{raw}'")));
    }
    if seconds <= 0.0 {
        return Err(RpcError::value_error(
            "timeout must be positive; omit --timeout-s for no deadline",
        ));
    }
    Ok(json!(seconds))
}

fn no_proxy_entry_matches(entry: &str, host: &str) -> bool {
    let e = entry.trim().to_ascii_lowercase();
    if e.is_empty() {
        return false;
    }
    if e == "*" {
        return true;
    }
    let h = host.to_ascii_lowercase();
    if let Some(stripped) = e.strip_prefix('.') {
        return h.ends_with(&e) || h == stripped;
    }
    h == e || h.ends_with(&format!(".{e}"))
}

pub fn cli_no_proxy_entry_matches_op(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").and_then(Value::as_str).unwrap_or("");
    let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(no_proxy_entry_matches(entry, host)))
}

fn collect_base_url_hosts(val: &Value, hosts: &mut BTreeSet<String>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if (kl == "base_url" || kl == "baseurl") && v.is_string() {
                    let s = v.as_str().unwrap_or("");
                    if let Ok(u) = Url::parse(s) {
                        if let Some(h) = u.host_str() {
                            let clean = h.trim_start_matches('[').trim_end_matches(']');
                            if !clean.is_empty() {
                                hosts.insert(clean.to_ascii_lowercase());
                            }
                        }
                    }
                } else {
                    collect_base_url_hosts(v, hosts);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_base_url_hosts(item, hosts);
            }
        }
        _ => {}
    }
}

pub fn cli_compute_no_proxy_patch_op(payload: &Value) -> RpcResult<Value> {
    let doc = payload.get("document").unwrap_or(&Value::Null);
    let cur_lower = payload
        .get("no_proxy")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cur_upper = payload
        .get("NO_PROXY")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut hosts = BTreeSet::new();
    collect_base_url_hosts(doc, &mut hosts);
    if hosts.is_empty() {
        return Ok(json!({"changed": false}));
    }
    let mut existing: Vec<&str> = Vec::new();
    for raw in [cur_lower, cur_upper] {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                existing.push(trimmed);
            }
        }
    }
    let missing: Vec<String> = hosts
        .into_iter()
        .filter(|h| !existing.iter().any(|e| no_proxy_entry_matches(e, h)))
        .collect();
    if missing.is_empty() {
        return Ok(json!({"changed": false}));
    }
    let suffix = missing.join(",");
    let next_lower = {
        let c = cur_lower.trim_matches(',');
        if c.is_empty() {
            suffix.clone()
        } else {
            format!("{c},{suffix}")
        }
    };
    let next_upper = {
        let c = cur_upper.trim_matches(',');
        if c.is_empty() {
            suffix.clone()
        } else {
            format!("{c},{suffix}")
        }
    };
    Ok(json!({
        "changed": true,
        "suffix": suffix,
        "no_proxy": next_lower,
        "NO_PROXY": next_upper,
    }))
}

pub fn cli_prepare_run_config_op(payload: &Value) -> RpcResult<Value> {
    let project = payload.get("project").and_then(Value::as_str).unwrap_or("");
    let tools_raw = payload.get("tools").and_then(Value::as_str).unwrap_or("*");
    let tool_specs_raw = payload
        .get("tool_specs")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thinking = payload
        .get("thinking")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let native_exposure_raw = payload
        .get("native_exposure")
        .and_then(Value::as_str)
        .unwrap_or("full")
        .trim();
    let native_exposure = if native_exposure_raw.is_empty() {
        "full"
    } else {
        native_exposure_raw
    };
    let delegate_mode = payload
        .get("delegate_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut cfg = Map::new();
    cfg.insert("project".to_owned(), Value::String(project.to_owned()));
    if let Some(th) = thinking {
        cfg.insert("thinking".to_owned(), Value::String(th.to_owned()));
    }
    let tools: Vec<Value> = tools_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .collect();
    cfg.insert("tools".to_owned(), Value::Array(tools));
    if !tool_specs_raw.is_empty() {
        let specs: Vec<Value> = tool_specs_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .collect();
        cfg.insert("toolSpecAllowlist".to_owned(), Value::Array(specs));
    }
    cfg.insert(
        "tools.nativeExposure".to_owned(),
        Value::String(native_exposure.to_owned()),
    );
    if delegate_mode {
        cfg.insert("delegateMode".to_owned(), Value::Bool(true));
    }
    Ok(Value::Object(cfg))
}

pub fn cli_timeout_document_op(payload: &Value) -> RpcResult<Value> {
    let mut doc = payload
        .get("base_document")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let timeout_str = py_str(payload.get("timeout_s"));
    doc.insert("ok".to_owned(), Value::Bool(false));
    doc.insert("status".to_owned(), Value::String("timeout".to_owned()));
    doc.insert(
        "error".to_owned(),
        json!({
            "kind": "timeout",
            "message": format!("run exceeded {timeout_str}s"),
        }),
    );
    Ok(Value::Object(doc))
}

pub fn cli_run_document_op(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_object);
    let mut doc = Map::new();
    for key in [
        "ok",
        "id",
        "task_id",
        "model",
        "status",
        "finish_reason",
        "content",
        "thinking",
        "usage",
        "n_tool_rounds",
        "error",
        "provider_id",
    ] {
        doc.insert(
            key.to_owned(),
            payload.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    if let Some(r) = raw {
        for field in ["stream_state", "stream_diagnostics"] {
            if let Some(v) = r.get(field) {
                doc.insert(field.to_owned(), v.clone());
            }
        }
    }
    if let Some(tf) = payload
        .get("trajectory_format")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        doc.insert("trajectory_format".to_owned(), Value::String(tf.to_owned()));
        doc.insert(
            "trajectory".to_owned(),
            payload.get("trajectory").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(Value::Object(doc))
}

pub fn cli_exit_code_op(payload: &Value) -> RpcResult<Value> {
    let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if ok {
        return Ok(json!(0));
    }
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "aborted" {
        return Ok(json!(5));
    }
    let retryable = payload
        .get("error")
        .and_then(Value::as_object)
        .and_then(|e| e.get("retryable"))
        == Some(&Value::Bool(true));
    if retryable {
        return Ok(json!(6));
    }
    Ok(json!(4))
}

pub fn cli_format_failure_op(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let finish_reason = payload
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let err = payload.get("error").and_then(Value::as_object);
    let mut parts = vec![
        format!("status={status}"),
        format!("finish_reason={finish_reason}"),
    ];
    if let Some(eo) = err {
        for key in ["kind", "message", "detail", "raw"] {
            let val = py_str(eo.get(key));
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let truncated: String = trimmed.chars().take(400).collect();
                parts.push(format!("{key}={truncated}"));
            }
        }
    }
    Ok(Value::String(format!("run failed: {}", parts.join(" "))))
}

pub fn cli_doctor_document_op(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").cloned().unwrap_or(Value::Null);
    let ready = match &model {
        Value::Object(m) => !m.is_empty(),
        Value::String(s) => !s.is_empty(),
        Value::Null | Value::Bool(false) => false,
        _ => true,
    };
    let native_exec = payload
        .get("native_execution")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!({
        "ok": true,
        "ready": ready,
        "model": model,
        "model_routing": payload.get("model_routing").cloned().unwrap_or(Value::Null),
        "capacity": payload.get("capacity").cloned().unwrap_or(json!(0)),
        "database": false,
        "frontend": false,
        "model_routing_setup_ui": true,
        "execution": {
            "backend": if native_exec { "rust" } else { "python" },
        },
        "model_routing_setup": {
            "url_path": "/setup",
            "source": payload.get("setup_source").cloned().unwrap_or(json!("none")),
            "editable": payload.get("setup_editable").cloned().unwrap_or(json!(true)),
            "load_error": payload.get("setup_load_error").cloned().unwrap_or(json!("")),
        },
    }))
}

// ── Headless Server helpers (`server.py`) ────────────────────────────────────

fn is_loopback_host(value: &str) -> bool {
    let host = value.trim().split('%').next().unwrap_or("");
    if host == "localhost" {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn server_is_loopback_op(payload: &Value) -> RpcResult<Value> {
    let val = py_str(payload.get("value"));
    Ok(Value::Bool(is_loopback_host(&val)))
}

fn authority_hostname(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Reject obvious control/whitespace/userinfo/path smuggling cleanly
    if trimmed.contains('/') || trimmed.contains('?') || trimmed.contains('#') {
        return String::new();
    }
    let Ok(parsed) = Url::parse(&format!("http://{trimmed}")) else {
        return String::new();
    };
    match parsed.host_str() {
        Some(h) => h.trim_start_matches('[').trim_end_matches(']').to_owned(),
        None => String::new(),
    }
}

pub fn server_authority_hostname_op(payload: &Value) -> RpcResult<Value> {
    let val = py_str(payload.get("value"));
    Ok(Value::String(authority_hostname(&val)))
}

pub fn server_validate_config_op(payload: &Value) -> RpcResult<Value> {
    let raw_mode = py_str(payload.get("auth_mode"));
    let mode = if raw_mode.trim().is_empty() {
        "auto".to_owned()
    } else {
        raw_mode.trim().to_ascii_lowercase()
    };
    if !matches!(mode.as_str(), "auto" | "token" | "open") {
        return Err(agent_config_err(
            "headless auth_mode must be auto, token, or open",
        ));
    }
    let token = py_str(payload.get("token")).trim().to_owned();
    if mode == "token" && token.is_empty() {
        return Err(agent_config_err(
            "headless token auth requires TOFU_AGENT_TOKEN",
        ));
    }
    let bind_host = py_str(payload.get("bind_host")).trim().to_owned();
    if bind_host.is_empty() {
        return Err(agent_config_err("headless bind_host must not be empty"));
    }
    let max_body = payload
        .get("max_body_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(2 * 1024 * 1024)
        .max(1024);
    let ttl_s = payload
        .get("idempotency_ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(86400.0)
        .max(60.0);
    let max_entries = payload
        .get("idempotency_max_entries")
        .and_then(Value::as_i64)
        .unwrap_or(4096)
        .max(16);
    let setup_enabled = payload
        .get("setup_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let requires_token = mode == "token" || !token.is_empty();
    Ok(json!({
        "auth_mode": mode,
        "bind_host": bind_host,
        "token": token,
        "max_body_bytes": max_body,
        "idempotency_ttl_s": ttl_s,
        "idempotency_max_entries": max_entries,
        "setup_enabled": setup_enabled,
        "public_dict": {
            "bind_host": bind_host,
            "auth_mode": if requires_token { "token" } else { mode.as_str() },
            "token_configured": !token.is_empty(),
            "max_body_bytes": max_body,
            "idempotency_ttl_s": ttl_s,
            "setup_enabled": setup_enabled,
        },
    }))
}

pub fn server_canonical_fingerprint_op(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("body").unwrap_or(&Value::Null);
    let encoded = canonical_json_utf8(body).map_err(RpcError::value_error)?;
    Ok(Value::String(sha256_hex(encoded.as_bytes())))
}

pub fn server_parse_bearer_op(payload: &Value) -> RpcResult<Value> {
    let auth = py_str(payload.get("authorization"));
    if let Some((scheme, cred)) = auth.split_once(' ') {
        if scheme.eq_ignore_ascii_case("bearer") {
            return Ok(Value::String(cred.trim().to_owned()));
        }
    }
    Ok(Value::String(String::new()))
}

pub fn server_same_origin_op(payload: &Value) -> RpcResult<Value> {
    let fetch_site = py_str(payload.get("sec_fetch_site")).to_ascii_lowercase();
    if fetch_site == "cross-site" {
        return Ok(Value::Bool(false));
    }
    let origin = py_str(payload.get("origin")).trim().to_owned();
    if origin.is_empty() {
        return Ok(Value::Bool(true));
    }
    let host = py_str(payload.get("host"));
    let Ok(parsed) = Url::parse(&origin) else {
        return Ok(Value::Bool(false));
    };
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Ok(Value::Bool(false));
    }
    // Extract exact netloc from origin string (preserving explicit default ports like :80/:443 just like Python urlparse.netloc)
    let after_scheme = origin.strip_prefix(&format!("{scheme}://")).unwrap_or("");
    let netloc = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    Ok(Value::Bool(netloc == host))
}

pub fn server_parse_cursor_op(payload: &Value) -> RpcResult<Value> {
    if let Some(raw) = payload.get("cursor").filter(|v| !v.is_null()) {
        let s = py_str(Some(raw));
        if !s.is_empty() {
            let n = s.trim().parse::<i64>().unwrap_or(0).max(0);
            return Ok(json!(n));
        }
    }
    if let Some(last_id) = payload.get("last_event_id").filter(|v| !v.is_null()) {
        let s = py_str(Some(last_id));
        if let Ok(n) = s.trim().parse::<i64>() {
            return Ok(json!((n + 1).max(0)));
        }
    }
    Ok(json!(0))
}

pub fn server_format_sse_chunk_op(payload: &Value) -> RpcResult<Value> {
    let event = payload
        .get("event")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("event object required"))?;
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let created = payload.get("created").and_then(Value::as_i64).unwrap_or(0);
    let event_type = py_str(event.get("type"));
    let mut data_map = Map::new();
    for (k, v) in event {
        if k != "type" {
            data_map.insert(k.clone(), v.clone());
        }
    }
    let mut chunk = Map::new();
    chunk.insert("id".to_owned(), Value::String(request_id.to_owned()));
    chunk.insert(
        "object".to_owned(),
        Value::String("agent.run.chunk".to_owned()),
    );
    chunk.insert("created".to_owned(), json!(created));
    chunk.insert("model".to_owned(), Value::String(model.to_owned()));
    chunk.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    chunk.insert("event".to_owned(), Value::String(event_type.clone()));
    chunk.insert("data".to_owned(), Value::Object(data_map));
    if event_type == "delta" {
        let mut delta = Map::new();
        delta.insert(
            "content".to_owned(),
            event
                .get("content")
                .filter(|v| !v.is_null() && **v != Value::String(String::new()))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        if let Some(th) = event.get("thinking").filter(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            _ => true,
        }) {
            delta.insert("reasoning_content".to_owned(), th.clone());
        }
        chunk.insert("delta".to_owned(), Value::Object(delta));
    }
    let mut lines: Vec<String> = Vec::with_capacity(3);
    if let Some(seq) = event.get("seq").filter(|v| !v.is_null()) {
        if let Some(n) = seq.as_i64().or_else(|| seq.as_f64().map(|f| f as i64)) {
            lines.push(format!("id: {n}\n"));
        }
    }
    let json_chunk = serde_json::to_string(&Value::Object(chunk))
        .map_err(|e| RpcError::value_error(e.to_string()))?;
    lines.push(format!("data: {json_chunk}\n\n"));
    let terminal = matches!(event_type.as_str(), "done" | "error" | "aborted");
    if terminal {
        lines.push("data: [DONE]\n\n".to_owned());
    }
    Ok(json!({
        "lines": lines,
        "terminal": terminal,
    }))
}

// ── Native runtime helpers (`native_runtime.py`) ─────────────────────────────

pub fn native_validate_config_op(payload: &Value) -> RpcResult<Value> {
    let Some(cfg) = payload.get("configuration").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native SDK requires explicit live storage-free owners",
        ));
    };
    let mut reserved: HashSet<&str> = [
        "version",
        "type",
        "owner_user_id",
        "task_id",
        "messages",
        "tools",
        "wire_tools",
        "wire_tool_preparation",
        "epoch",
    ]
    .into_iter()
    .collect();
    if let Some(extra) = payload
        .get("route_override_fields")
        .and_then(Value::as_array)
    {
        for item in extra {
            if let Some(s) = item.as_str() {
                reserved.insert(s);
            }
        }
    }
    let has_reserved = cfg.keys().any(|k| reserved.contains(k.as_str()));
    let has_checkpoint = cfg.keys().any(|k| k.starts_with("checkpoint_"));
    let terminal = cfg.get("terminal_persistence").and_then(Value::as_object);
    let pending_calls = payload.get("pending_calls").and_then(as_strict_i64);
    let pending_bytes = payload.get("pending_bytes").and_then(as_strict_i64);
    let model_control = cfg.get("model_control").and_then(Value::as_object);
    let pricing_ok =
        model_control.is_some_and(|mc| mc.get("pricing").is_none_or(|v| v == &Value::Bool(false)));
    let model_counter_ok = cfg.get("model_counter").is_some_and(Value::is_object);
    let policy_ok = cfg.get("policy").is_some_and(Value::is_object);

    if has_reserved
        || has_checkpoint
        || terminal.is_none()
        || terminal.is_some_and(|t| t.contains_key("operation_id"))
        || pending_calls.is_none_or(|n| n <= 0)
        || pending_bytes.is_none_or(|n| n <= 0)
        || !pricing_ok
        || !model_counter_ok
        || !policy_ok
    {
        return Err(RpcError::value_error(
            "native SDK requires explicit live storage-free owners",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn native_bind_profile_op(payload: &Value) -> RpcResult<Value> {
    let profile_str = payload
        .get("profile_json")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("profile_json required"))?;
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("task_id required"))?;
    let frame_bytes = payload
        .get("frame_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut profile: Map<String, Value> = serde_json::from_str(profile_str)
        .map_err(|e| RpcError::value_error(format!("invalid profile json: {e}")))?;
    profile.insert("epoch".to_owned(), Value::String(task_id.to_owned()));
    let mut tp = profile
        .get("terminal_persistence")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    tp.insert(
        "operation_id".to_owned(),
        Value::String(format!("native-sdk:{task_id}")),
    );
    tp.entry("frame_bytes".to_owned())
        .or_insert_with(|| json!(frame_bytes));
    profile.insert("terminal_persistence".to_owned(), Value::Object(tp));
    profile
        .entry("approval_control".to_owned())
        .or_insert_with(|| {
            json!({
                "receipts": frame_bytes,
                "identity_bytes": frame_bytes,
            })
        });
    Ok(Value::Object(profile))
}
