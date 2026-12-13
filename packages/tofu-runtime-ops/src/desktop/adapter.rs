//! Pure-Rust core for `packages/tofu-front-rs/host/src/desktop_domain`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use url::form_urlencoded;

use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_adapter_provider_id",
    "desktop_adapter_stable_resource_id",
    "desktop_adapter_provider_bundle",
    "desktop_adapter_provider_status",
    "desktop_adapter_account_provider",
    "desktop_adapter_normalize_accounts",
    "desktop_adapter_management_prepare",
    "desktop_adapter_management_parse",
    "desktop_adapter_oauth_start_path",
    "desktop_adapter_oauth_start_parse",
    "desktop_adapter_oauth_status_url",
    "desktop_adapter_oauth_status_parse",
    "desktop_adapter_oauth_callback_payload",
    "desktop_adapter_delete_account_plan",
    "desktop_adapter_parse_models",
    "desktop_adapter_status_summary",
    "desktop_adapter_quota_sync_diff",
    "desktop_adapter_policy_public",
    "desktop_adapter_is_provider",
    "desktop_adapter_ensure_params",
];

const DEFAULT_PORT: i64 = 8317;

fn provider_id(agent_id: &str) -> String {
    let prefix: String = agent_id.chars().take(8).collect();
    format!("adapter_{prefix}")
}

fn stable_resource_id(kind: &str, pid: &str, value: &str) -> String {
    let input = format!("{pid}\0{value}");
    let digest = hex::encode(Sha256::digest(input.as_bytes()));
    format!("adapter-{kind}-{}", &digest[..20])
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn account_provider(item: &Map<String, Value>) -> String {
    let raw = if is_truthy(item.get("provider")) {
        val_str(item.get("provider"))
    } else {
        val_str(item.get("type"))
    }
    .trim()
    .to_lowercase();
    if matches!(raw.as_str(), "anthropic" | "claude") || raw.starts_with("claude") {
        "claude".to_string()
    } else if matches!(raw.as_str(), "codex" | "openai" | "chatgpt") || raw.starts_with("codex") {
        "codex".to_string()
    } else if raw.is_empty() {
        "other".to_string()
    } else {
        raw
    }
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_adapter_provider_id" => {
            let aid = val_str(payload.get("agent_id"));
            Ok(Value::String(provider_id(&aid)))
        }
        "desktop_adapter_stable_resource_id" => {
            let kind = val_str(payload.get("kind"));
            let pid = val_str(payload.get("provider_id"));
            let val = val_str(payload.get("value"));
            Ok(Value::String(stable_resource_id(&kind, &pid, &val)))
        }
        "desktop_adapter_provider_bundle" => build_provider_bundle(payload),
        "desktop_adapter_provider_status" => eval_provider_status(payload),
        "desktop_adapter_account_provider" => {
            let item = payload
                .get("item")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(account_provider(&item)))
        }
        "desktop_adapter_normalize_accounts" => normalize_accounts(payload),
        "desktop_adapter_management_prepare" => management_prepare(payload),
        "desktop_adapter_management_parse" => management_parse(payload),
        "desktop_adapter_oauth_start_path" => {
            let prov = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            match prov {
                "claude" => Ok(Value::String(
                    "/v0/management/anthropic-auth-url?is_webui=true".into(),
                )),
                "codex" => Ok(Value::String(
                    "/v0/management/codex-auth-url?is_webui=true".into(),
                )),
                _ => Err(OpsError::value_error("unsupported adapter OAuth provider")),
            }
        }
        "desktop_adapter_oauth_start_parse" => {
            let prov = val_str(payload.get("provider"));
            let data = payload
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let ok = data.get("status").and_then(Value::as_str) == Some("ok")
                && is_truthy(data.get("url"))
                && is_truthy(data.get("state"));
            if !ok {
                let err = if is_truthy(data.get("error")) {
                    val_str(data.get("error"))
                } else {
                    "adapter returned an invalid OAuth flow".to_string()
                };
                return Err(OpsError::runtime_error(err));
            }
            Ok(json!({
                "provider": prov,
                "status": "started",
                "auth_url": data.get("url").cloned().unwrap_or(Value::Null),
                "state": data.get("state").cloned().unwrap_or(Value::Null),
            }))
        }
        "desktop_adapter_oauth_status_url" => {
            let state = val_str(payload.get("state"));
            let query: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("state", &state)
                .finish();
            Ok(Value::String(format!(
                "/v0/management/get-auth-status?{query}"
            )))
        }
        "desktop_adapter_oauth_status_parse" => {
            let data = payload
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let raw_status = val_str(data.get("status"));
            let status = if raw_status.is_empty() {
                "wait".to_string()
            } else {
                raw_status.to_lowercase()
            };
            let error: String = val_str(data.get("error")).chars().take(300).collect();
            Ok(json!({ "status": status, "error": error }))
        }
        "desktop_adapter_oauth_callback_payload" => {
            let prov = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let canonical = match prov {
                "claude" => "anthropic",
                "codex" => "codex",
                _ => return Err(OpsError::value_error("unsupported adapter OAuth provider")),
            };
            let mut body = Map::new();
            body.insert("provider".into(), Value::String(canonical.to_string()));
            body.insert("state".into(), Value::String(val_str(payload.get("state"))));
            for field in ["code", "redirect_url", "error"] {
                let s = val_str(payload.get(field));
                if !s.is_empty() {
                    body.insert(field.into(), Value::String(s));
                }
            }
            Ok(Value::Object(body))
        }
        "desktop_adapter_delete_account_plan" => {
            let accounts = payload
                .get("accounts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let name = val_str(payload.get("name"));
            let auth_index = payload.get("auth_index").filter(|v| !v.is_null());
            let found = accounts.iter().any(|a| {
                a.get("name").and_then(Value::as_str) == Some(name.as_str())
                    && (auth_index.is_none() || a.get("auth_index") == auth_index)
            });
            if !found {
                return Ok(json!({ "found": false }));
            }
            let mut ser = form_urlencoded::Serializer::new(String::new());
            ser.append_pair("name", &name);
            if let Some(ai) = auth_index {
                ser.append_pair("auth_index", &val_str(Some(ai)));
            }
            let path = format!("/v0/management/auth-files?{}", ser.finish());
            Ok(json!({ "found": true, "path": path }))
        }
        "desktop_adapter_parse_models" => parse_models(payload),
        "desktop_adapter_status_summary" => status_summary(payload),
        "desktop_adapter_quota_sync_diff" => quota_sync_diff(payload),
        "desktop_adapter_policy_public" => {
            let Some(p) = payload.get("policy").and_then(Value::as_object) else {
                return Ok(json!({}));
            };
            if p.is_empty() {
                return Ok(json!({}));
            }
            Ok(json!({
                "port": p.get("port").cloned().unwrap_or(Value::Null),
                "desired_version": p.get("desired_version").cloned().unwrap_or(Value::Null),
                "auto_update": p.get("auto_update").cloned().unwrap_or(Value::Null),
                "created_at": p.get("created_at").cloned().unwrap_or(Value::Null),
            }))
        }
        "desktop_adapter_is_provider" => {
            let marker = payload
                .get("provider")
                .and_then(Value::as_object)
                .and_then(|p| p.get("adapter"))
                .and_then(Value::as_object);
            Ok(match marker {
                Some(m) => Value::Object(m.clone()),
                None => json!({}),
            })
        }
        "desktop_adapter_ensure_params" => {
            let p = payload
                .get("policy")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("policy required"))?;
            let desired = val_str(p.get("desired_version"));
            let auto_update = match p.get("auto_update") {
                Some(v) => is_truthy(Some(v)),
                None => true,
            };
            Ok(json!({
                "port": p.get("port").cloned().unwrap_or(json!(DEFAULT_PORT)),
                "api_key": p.get("api_key").cloned().unwrap_or(Value::Null),
                "mgmt_secret": p.get("mgmt_secret").cloned().unwrap_or(Value::Null),
                "version": if desired.is_empty() { "latest".to_string() } else { desired },
                "auto_update": auto_update,
            }))
        }
        _ => Err(OpsError::value_error(format!("unknown adapter op: {op}"))),
    }
}

fn build_provider_bundle(payload: &Value) -> OpsResult<Value> {
    let agent_id = val_str(payload.get("agent_id"));
    let agent_name = val_str(payload.get("agent_name"));
    let port = payload
        .get("port")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_PORT);
    let model_ids = payload
        .get("model_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let unknown_budget = payload
        .get("unknown_context_budget")
        .cloned()
        .unwrap_or(json!(128000));

    let pid = provider_id(&agent_id);
    let access_id = stable_resource_id("access", &pid, "");
    let connection_id = stable_resource_id("connection", &pid, &port.to_string());
    let credential_id = stable_resource_id("credential", &pid, "");

    let mut normalized = BTreeSet::new();
    for m in &model_ids {
        let s = val_str(Some(m)).trim().to_string();
        if !s.is_empty() {
            normalized.insert(s);
        }
    }

    let mut offerings = Vec::with_capacity(normalized.len());
    let mut deployments = Vec::with_capacity(normalized.len());
    for (priority, model_id) in normalized.into_iter().enumerate() {
        let offering_id = stable_resource_id("offering", &pid, &model_id);
        offerings.push(json!({
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "identity_state": "pending_identity",
            "pending_model_id": model_id,
            "enabled": true,
            "stale": false,
            "capabilities": ["text"],
            "context_window": unknown_budget,
            "inherited_model_fields": ["capabilities", "context_window"],
            "priority": priority,
        }));
        deployments.push(json!({
            "deployment_id": stable_resource_id("deployment", &pid, &format!("{port}\0{model_id}")),
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": model_id,
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": priority,
        }));
    }

    let label = if !agent_name.is_empty() {
        agent_name
    } else {
        agent_id.chars().take(8).collect()
    };
    let display = format!("订阅适配器 · {label}");

    let bundle = json!({
        "providers": [{
            "provider_id": pid,
            "name": display,
            "scope": "owner",
            "brand": "adapter",
        }],
        "provider_accesses": [{
            "provider_access_id": access_id,
            "provider_id": pid,
            "display_name": display,
            "enabled": true,
            "quota_policy": {},
        }],
        "connections": [{
            "connection_id": connection_id,
            "provider_access_id": access_id,
            "base_url": format!("http://127.0.0.1:{port}/v1"),
            "protocol": "openai",
            "enabled": true,
            "priority": 0,
            "extra_headers": {},
            "adapter": {
                "agent_id": agent_id,
                "port": port,
            },
        }],
        "credentials": [{
            "credential_id": credential_id,
            "provider_access_id": access_id,
            "kind": "api_key",
            "secret_reference": "",
            "key_hint": "",
            "enabled": true,
            "authorization": {
                "connection_ids": [connection_id],
                "models": [],
            },
            "quota_policy": {},
        }],
        "offerings": offerings,
        "deployments": deployments,
    });

    Ok(json!({
        "bundle": bundle,
        "credential_id": credential_id,
    }))
}

fn eval_provider_status(payload: &Value) -> OpsResult<Value> {
    let agent_id = val_str(payload.get("agent_id"));
    let doc = payload
        .get("document")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("document required"))?;
    let pid = provider_id(&agent_id);

    let access_ids: HashSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|r| {
            r.get("provider_id").and_then(Value::as_str) == Some(pid.as_str())
                && is_truthy(r.get("enabled"))
        })
        .filter_map(|r| r.get("provider_access_id").and_then(Value::as_str))
        .map(String::from)
        .collect();

    let connections: Vec<&Value> = doc
        .get("connections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|r| {
            r.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|aid| access_ids.contains(aid))
                && is_truthy(r.get("enabled"))
                && r.get("adapter")
                    .and_then(|a| a.get("agent_id"))
                    .and_then(Value::as_str)
                    == Some(agent_id.as_str())
        })
        .collect();
    let connection_ids: HashSet<&str> = connections
        .iter()
        .filter_map(|r| r["connection_id"].as_str())
        .collect();
    let access_ids: HashSet<&str> = connections
        .iter()
        .filter_map(|r| r["provider_access_id"].as_str())
        .collect();

    let credential_ready = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .any(|r| {
            r.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|aid| access_ids.contains(aid))
                && is_truthy(r.get("enabled"))
                && r.get("kind").and_then(Value::as_str) == Some("api_key")
                && r.get("authorization")
                    .and_then(|a| a.get("connection_ids"))
                    .and_then(Value::as_array)
                    .is_some_and(|cids| {
                        cids.iter()
                            .filter_map(Value::as_str)
                            .any(|cid| connection_ids.contains(cid))
                    })
        });

    let offerings: Vec<&Value> = doc
        .get("offerings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|r| {
            r.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|aid| access_ids.contains(aid))
                && is_truthy(r.get("enabled"))
        })
        .collect();

    let offering_ids: HashSet<String> = offerings
        .iter()
        .filter_map(|r| r.get("offering_id").and_then(Value::as_str))
        .map(String::from)
        .collect();
    let model_count = offerings.len();

    let deployment_ready = doc
        .get("deployments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .any(|r| {
            r.get("offering_id")
                .and_then(Value::as_str)
                .is_some_and(|oid| offering_ids.contains(oid))
                && r.get("connection_id")
                    .and_then(Value::as_str)
                    .is_some_and(|cid| connection_ids.contains(cid))
        });

    Ok(json!({
        "provider_id": pid,
        "provider_ready": !access_ids.is_empty() && model_count > 0 && credential_ready && deployment_ready,
        "model_count": model_count,
    }))
}

fn normalize_accounts(payload: &Value) -> OpsResult<Value> {
    let files = payload
        .get("data")
        .and_then(|d| d.get("files"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for item in files {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_name = if is_truthy(obj.get("name")) {
            val_str(obj.get("name"))
        } else {
            val_str(obj.get("id"))
        };
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        out.push(json!({
            "name": name,
            "auth_index": obj.get("auth_index").cloned().unwrap_or(Value::Null),
            "provider": account_provider(obj),
            "email": val_str(obj.get("email")).trim(),
            "label": val_str(obj.get("label")).trim(),
            "status": val_str(obj.get("status")).trim(),
            "status_message": val_str(obj.get("status_message")).trim(),
            "disabled": is_truthy(obj.get("disabled")),
            "unavailable": is_truthy(obj.get("unavailable")),
        }));
    }
    Ok(Value::Array(out))
}

fn management_prepare(payload: &Value) -> OpsResult<Value> {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    if !path.starts_with("/v0/management/") {
        return Err(OpsError::value_error(
            "adapter management path is not allowed",
        ));
    }
    let policy = payload.get("policy").and_then(Value::as_object);
    let mgmt_secret = policy
        .and_then(|p| p.get("mgmt_secret"))
        .filter(|v| is_truthy(Some(v)))
        .map(|v| val_str(Some(v)));
    let Some(secret) = mgmt_secret else {
        return Err(OpsError::runtime_error(
            "subscription adapter is not configured for this agent",
        ));
    };
    let port = policy
        .and_then(|p| p.get("port"))
        .and_then(Value::as_i64)
        .filter(|&p| p != 0)
        .unwrap_or(DEFAULT_PORT);
    let body_payload = payload.get("payload").filter(|v| !v.is_null());
    let mut headers = Map::new();
    headers.insert(
        "Authorization".into(),
        Value::String(format!("Bearer {secret}")),
    );
    let body_b64 = if let Some(bp) = body_payload {
        headers.insert(
            "Content-Type".into(),
            Value::String("application/json".into()),
        );
        let bytes = serde_json::to_vec(bp)
            .map_err(|e| OpsError::value_error(format!("json encode failed: {e}")))?;
        B64.encode(bytes)
    } else {
        String::new()
    };
    Ok(json!({
        "port": port,
        "headers": Value::Object(headers),
        "body_b64": body_b64,
    }))
}

fn management_parse(payload: &Value) -> OpsResult<Value> {
    let status = payload
        .get("status_code")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let body_b64 = payload
        .get("body_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = B64
        .decode(body_b64)
        .map_err(|e| OpsError::runtime_error(format!("invalid base64 body: {e}")))?;
    let text = String::from_utf8_lossy(&raw);
    if !(200..300).contains(&status) {
        let mut detail: String = text.chars().take(300).collect();
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            if let Some(obj) = parsed.as_object() {
                if is_truthy(obj.get("error")) {
                    detail = val_str(obj.get("error"));
                } else if is_truthy(obj.get("message")) {
                    detail = val_str(obj.get("message"));
                }
            }
        }
        return Err(OpsError::runtime_error(format!(
            "adapter management API answered HTTP {status}: {detail}"
        )));
    }
    if raw.is_empty() {
        return Ok(json!({}));
    }
    let data: Value = serde_json::from_str(&text)
        .map_err(|_| OpsError::runtime_error("adapter management API returned invalid JSON"))?;
    if data.is_object() {
        Ok(data)
    } else {
        Ok(json!({}))
    }
}

fn parse_models(payload: &Value) -> OpsResult<Value> {
    let status = payload
        .get("status_code")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let body_b64 = payload
        .get("body_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = B64
        .decode(body_b64)
        .map_err(|e| OpsError::runtime_error(format!("invalid base64 body: {e}")))?;
    let text = String::from_utf8_lossy(&raw);
    if status != 200 {
        let snippet: String = text.chars().take(200).collect();
        return Err(OpsError::runtime_error(format!(
            "adapter /v1/models answered HTTP {status}: {snippet}"
        )));
    }
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| OpsError::value_error(format!("invalid json from /v1/models: {e}")))?;
    let items = data
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ids: Vec<Value> = items
        .iter()
        .filter_map(|m| m.as_object())
        .filter_map(|m| m.get("id").filter(|v| is_truthy(Some(v))).cloned())
        .collect();
    if ids.is_empty() {
        return Err(OpsError::runtime_error(
            "adapter /v1/models returned an empty list — no subscription account configured on it yet",
        ));
    }
    Ok(Value::Array(ids))
}

fn status_summary(payload: &Value) -> OpsResult<Value> {
    let accounts = payload
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut claude = 0usize;
    let mut codex = 0usize;
    let mut other = 0usize;
    let mut has_usable = false;
    for acc in accounts {
        match acc.get("provider").and_then(Value::as_str) {
            Some("claude") => claude += 1,
            Some("codex") => codex += 1,
            _ => other += 1,
        }
        if !is_truthy(acc.get("disabled")) && !is_truthy(acc.get("unavailable")) {
            has_usable = true;
        }
    }
    Ok(json!({
        "provider_counts": {
            "claude": claude,
            "codex": codex,
            "other": other,
        },
        "has_usable_accounts": has_usable,
    }))
}

fn quota_sync_diff(payload: &Value) -> OpsResult<Value> {
    let agent_id = val_str(payload.get("agent_id"));
    let doc = payload
        .get("document")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("document required"))?;
    let models = payload
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let pid = provider_id(&agent_id);
    let prefix = "订阅适配器 · ";
    let mut agent_name = String::new();
    if let Some(providers) = doc.get("providers").and_then(Value::as_array) {
        for row in providers {
            if row.get("provider_id").and_then(Value::as_str) == Some(pid.as_str()) {
                let display = val_str(row.get("name"));
                if let Some(rest) = display.strip_prefix(prefix) {
                    agent_name = rest.to_string();
                }
            }
        }
    }
    let access_ids: HashSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some(pid.as_str()))
        .filter_map(|r| r.get("provider_access_id").and_then(Value::as_str))
        .map(String::from)
        .collect();
    let mut current: HashSet<String> = HashSet::new();
    if let Some(offerings) = doc.get("offerings").and_then(Value::as_array) {
        for row in offerings {
            if row
                .get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|aid| access_ids.contains(aid))
            {
                let mid = if is_truthy(row.get("model_id")) {
                    val_str(row.get("model_id"))
                } else {
                    val_str(row.get("pending_model_id"))
                };
                if !mid.is_empty() {
                    current.insert(mid);
                }
            }
        }
    }
    let incoming: HashSet<String> = models.iter().map(|m| val_str(Some(m))).collect();
    let unchanged = !current.is_empty() && incoming == current;
    Ok(json!({
        "should_provision": !unchanged,
        "agent_name": agent_name,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_bundle_dedup_sorting_and_status_readiness_matrix() {
        assert_eq!(
            dispatch(
                "desktop_adapter_provider_id",
                &json!({"agent_id": "abcdefgh1234"})
            )
            .unwrap(),
            json!("adapter_abcdefgh")
        );
        let r1 = dispatch(
            "desktop_adapter_stable_resource_id",
            &json!({"kind": "offering", "provider_id": "adapter_abcdefgh", "value": "gpt-5"}),
        )
        .unwrap();
        let r2 = dispatch(
            "desktop_adapter_stable_resource_id",
            &json!({"kind": "offering", "provider_id": "adapter_abcdefgh", "value": "claude"}),
        )
        .unwrap();
        assert_ne!(r1, r2);
        assert!(r1.as_str().unwrap().starts_with("adapter-offering-"));
        assert_eq!(r1.as_str().unwrap().len(), "adapter-offering-".len() + 20);

        // Bundle deduplicates, trims, drops blanks, and sorts model IDs canonically.
        let res = dispatch(
            "desktop_adapter_provider_bundle",
            &json!({
                "agent_id": "agent-99999999",
                "agent_name": "",
                "port": 9001,
                "model_ids": [" gpt-5 ", "", "claude-opus", "gpt-5", "   "],
                "unknown_context_budget": 200000,
            }),
        )
        .unwrap();
        let bundle = res["bundle"].clone();
        assert_eq!(
            bundle["providers"][0]["name"],
            json!("订阅适配器 · agent-99")
        );
        assert_eq!(bundle["offerings"].as_array().unwrap().len(), 2);
        assert_eq!(
            bundle["offerings"][0]["pending_model_id"],
            json!("claude-opus")
        );
        assert_eq!(bundle["offerings"][0]["priority"], json!(0));
        assert_eq!(bundle["offerings"][1]["pending_model_id"], json!("gpt-5"));
        assert_eq!(bundle["offerings"][1]["priority"], json!(1));
        assert_eq!(
            bundle["connections"][0]["base_url"],
            json!("http://127.0.0.1:9001/v1")
        );

        // Full bundle is ready.
        let ready = dispatch(
            "desktop_adapter_provider_status",
            &json!({"agent_id": "agent-99999999", "document": bundle}),
        )
        .unwrap();
        assert_eq!(ready["provider_ready"], json!(true));
        assert_eq!(ready["model_count"], json!(2));

        // Disabling credential marks provider not ready.
        let mut no_cred = bundle.clone();
        no_cred["credentials"][0]["enabled"] = json!(false);
        let status_no_cred = dispatch(
            "desktop_adapter_provider_status",
            &json!({"agent_id": "agent-99999999", "document": no_cred}),
        )
        .unwrap();
        assert_eq!(status_no_cred["provider_ready"], json!(false));

        // Clearing deployments marks provider not ready.
        let mut no_deploy = bundle.clone();
        no_deploy["deployments"] = json!([]);
        let status_no_deploy = dispatch(
            "desktop_adapter_provider_status",
            &json!({"agent_id": "agent-99999999", "document": no_deploy}),
        )
        .unwrap();
        assert_eq!(status_no_deploy["provider_ready"], json!(false));

        // Quota sync diff detects unchanged vs drifted model lists.
        let same = dispatch(
            "desktop_adapter_quota_sync_diff",
            &json!({"agent_id": "agent-99999999", "document": bundle, "models": ["gpt-5", "claude-opus"]}),
        )
        .unwrap();
        assert_eq!(same["should_provision"], json!(false));
        assert_eq!(same["agent_name"], json!("agent-99"));

        let drifted = dispatch(
            "desktop_adapter_quota_sync_diff",
            &json!({"agent_id": "agent-99999999", "document": bundle, "models": ["gpt-5"]}),
        )
        .unwrap();
        assert_eq!(drifted["should_provision"], json!(true));
    }

    #[test]
    fn accounts_models_management_and_oauth_flows_filter_and_validate_errors() {
        // Account provider canonicalization and normalization.
        for (raw, expected) in [
            (json!({"provider": "Anthropic"}), "claude"),
            (json!({"type": "claude-code"}), "claude"),
            (json!({"provider": "OpenAI"}), "codex"),
            (json!({"type": "chatgpt"}), "codex"),
            (json!({"provider": "gemini"}), "gemini"),
            (json!({}), "other"),
        ] {
            assert_eq!(
                dispatch("desktop_adapter_account_provider", &json!({"item": raw})).unwrap(),
                json!(expected)
            );
        }

        let normalized = dispatch(
            "desktop_adapter_normalize_accounts",
            &json!({
                "data": {
                    "files": [
                        {"name": " a1 ", "provider": "anthropic", "email": " a@x.com ", "disabled": false, "unavailable": false, "auth_index": 0},
                        {"id": "a2", "type": "codex-cli", "disabled": true, "unavailable": false},
                        {"name": "   ", "provider": "other"},
                        "not-an-object",
                    ]
                }
            }),
        )
        .unwrap();
        assert_eq!(normalized.as_array().unwrap().len(), 2);
        assert_eq!(normalized[0]["name"], json!("a1"));
        assert_eq!(normalized[0]["provider"], json!("claude"));
        assert_eq!(normalized[1]["name"], json!("a2"));
        assert_eq!(normalized[1]["provider"], json!("codex"));

        let summary = dispatch(
            "desktop_adapter_status_summary",
            &json!({"accounts": normalized}),
        )
        .unwrap();
        assert_eq!(
            summary["provider_counts"],
            json!({"claude": 1, "codex": 1, "other": 0})
        );
        assert_eq!(summary["has_usable_accounts"], json!(true));

        let del_found = dispatch(
            "desktop_adapter_delete_account_plan",
            &json!({"accounts": normalized, "name": "a1", "auth_index": 0}),
        )
        .unwrap();
        assert_eq!(
            del_found,
            json!({"found": true, "path": "/v0/management/auth-files?name=a1&auth_index=0"})
        );
        let del_miss = dispatch(
            "desktop_adapter_delete_account_plan",
            &json!({"accounts": normalized, "name": "a1", "auth_index": 99}),
        )
        .unwrap();
        assert_eq!(del_miss, json!({"found": false}));

        // Management prepare & parse enforce path prefix, secret presence, and HTTP status codes.
        assert_eq!(
            dispatch(
                "desktop_adapter_management_prepare",
                &json!({"path": "/v1/evil", "policy": {"mgmt_secret": "s"}})
            )
            .unwrap_err()
            .message,
            "adapter management path is not allowed"
        );
        assert_eq!(
            dispatch(
                "desktop_adapter_management_prepare",
                &json!({"path": "/v0/management/status", "policy": {}})
            )
            .unwrap_err()
            .message,
            "subscription adapter is not configured for this agent"
        );
        let prep = dispatch(
            "desktop_adapter_management_prepare",
            &json!({"path": "/v0/management/status", "policy": {"mgmt_secret": "tok", "port": 9999}, "payload": {"a": 1}}),
        )
        .unwrap();
        assert_eq!(prep["port"], json!(9999));
        assert_eq!(prep["headers"]["Authorization"], json!("Bearer tok"));
        assert_eq!(prep["headers"]["Content-Type"], json!("application/json"));
        assert_eq!(
            B64.decode(prep["body_b64"].as_str().unwrap()).unwrap(),
            br#"{"a":1}"#
        );

        assert_eq!(
            dispatch(
                "desktop_adapter_management_parse",
                &json!({"status_code": 204, "body_b64": ""})
            )
            .unwrap(),
            json!({})
        );
        let http_err = dispatch(
            "desktop_adapter_management_parse",
            &json!({"status_code": 502, "body_b64": B64.encode(r#"{"message":"upstream down"}"#)}),
        )
        .expect_err("non-2xx must fail");
        assert_eq!(
            http_err.message,
            "adapter management API answered HTTP 502: upstream down"
        );

        // Model parsing filters truthy IDs and rejects empty lists or non-200 HTTP.
        let models = dispatch(
            "desktop_adapter_parse_models",
            &json!({"status_code": 200, "body_b64": B64.encode(r#"{"data":[{"id":"m1"},{"id":""},{"id":"m2"}]}"#)}),
        )
        .unwrap();
        assert_eq!(models, json!(["m1", "m2"]));
        let empty_models = dispatch(
            "desktop_adapter_parse_models",
            &json!({"status_code": 200, "body_b64": B64.encode(r#"{"data":[]}"#)}),
        )
        .expect_err("empty models must fail");
        assert!(empty_models.message.contains("returned an empty list"));

        // OAuth start/status/callback and policy helpers.
        assert_eq!(
            dispatch(
                "desktop_adapter_oauth_start_path",
                &json!({"provider": "claude"})
            )
            .unwrap(),
            json!("/v0/management/anthropic-auth-url?is_webui=true")
        );
        assert_eq!(
            dispatch(
                "desktop_adapter_oauth_start_path",
                &json!({"provider": "codex"})
            )
            .unwrap(),
            json!("/v0/management/codex-auth-url?is_webui=true")
        );
        assert_eq!(
            dispatch(
                "desktop_adapter_oauth_start_path",
                &json!({"provider": "bad"})
            )
            .unwrap_err()
            .message,
            "unsupported adapter OAuth provider"
        );

        let started = dispatch(
            "desktop_adapter_oauth_start_parse",
            &json!({"provider": "claude", "data": {"status": "ok", "url": "https://auth.example", "state": "s1"}}),
        )
        .unwrap();
        assert_eq!(started["status"], json!("started"));
        assert_eq!(started["state"], json!("s1"));
        assert_eq!(
            dispatch(
                "desktop_adapter_oauth_start_parse",
                &json!({"provider": "claude", "data": {"status": "err", "error": "rate_limited"}})
            )
            .unwrap_err()
            .message,
            "rate_limited"
        );
        assert_eq!(
            dispatch("desktop_adapter_oauth_status_url", &json!({"state": "a b"})).unwrap(),
            json!("/v0/management/get-auth-status?state=a+b")
        );
        assert_eq!(
            dispatch("desktop_adapter_oauth_status_parse", &json!({"data": {}})).unwrap(),
            json!({"status": "wait", "error": ""})
        );
        let cb = dispatch(
            "desktop_adapter_oauth_callback_payload",
            &json!({"provider": "claude", "state": "s1", "code": "c1", "error": ""}),
        )
        .unwrap();
        assert_eq!(
            cb,
            json!({"provider": "anthropic", "state": "s1", "code": "c1"})
        );

        let pub_pol = dispatch(
            "desktop_adapter_policy_public",
            &json!({"policy": {"port": 8317, "api_key": "secret", "desired_version": "1.2", "auto_update": false, "created_at": 10}}),
        )
        .unwrap();
        assert!(pub_pol.get("api_key").is_none());
        assert_eq!(pub_pol["port"], json!(8317));

        let ensure = dispatch(
            "desktop_adapter_ensure_params",
            &json!({"policy": {"api_key": "k", "mgmt_secret": "m"}}),
        )
        .unwrap();
        assert_eq!(ensure["port"], json!(8317));
        assert_eq!(ensure["version"], json!("latest"));
        assert_eq!(ensure["auto_update"], json!(true));
        assert_eq!(
            dispatch(
                "desktop_adapter_is_provider",
                &json!({"provider": {"adapter": {"port": 8317}}})
            )
            .unwrap(),
            json!({"port": 8317})
        );
    }
}
