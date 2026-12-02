//! Pure-Rust core for `lib/desktop/routing.py`.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::desktop::bridge::{match_devices_slice, py_single_quote_repr};
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_routing_device_kind",
    "desktop_routing_call_idempotency_key",
    "desktop_routing_route_call",
];

fn agent_label(agent: &Value) -> String {
    let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
    let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
    let disp = if name.is_empty() { aid } else { name };
    format!("{disp} (agent {aid})")
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_routing_device_kind" => {
            let kind = payload
                .get("agent")
                .and_then(|a| a.get("kind"))
                .and_then(Value::as_str);
            let resolved = match kind {
                Some("computer") => "computer",
                Some("server") => "server",
                _ => "computer",
            };
            Ok(Value::String(resolved.to_string()))
        }
        "desktop_routing_call_idempotency_key" => {
            let identity = vec![
                payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                payload
                    .get("round_num")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                payload
                    .get("fn_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ];
            let encoded = serde_json::to_string(&identity)
                .map_err(|e| OpsError::value_error(format!("json encode failed: {e}")))?;
            let digest = hex::encode(Sha256::digest(encoded.as_bytes()));
            Ok(Value::String(format!("call-{}", &digest[..40])))
        }
        "desktop_routing_route_call" => route_call(payload),
        _ => Err(OpsError::value_error(format!("unknown routing op: {op}"))),
    }
}

fn route_call(payload: &Value) -> OpsResult<Value> {
    let agents = payload
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("computer");
    let selector = payload.get("selector").and_then(Value::as_str);
    let listing = payload.get("listing").and_then(Value::as_str).unwrap_or("");
    let default_id = payload.get("default_id").and_then(Value::as_str);
    let policy_error = payload.get("policy_error").and_then(Value::as_str);

    let online: Vec<&Value> = agents
        .iter()
        .filter(|a| a.get("online").and_then(Value::as_bool).unwrap_or(false))
        .collect();

    if let Some(sel) = selector {
        let trimmed = sel.trim();
        if !trimmed.is_empty() {
            let matches = match_devices_slice(&agents, trimmed);
            if matches.len() > 1 {
                let labels: Vec<String> = matches.iter().map(|a| agent_label(a)).collect();
                let msg = format!(
                    "Several of your devices match {}: {}. Retry with device set to one agent ID.",
                    py_single_quote_repr(trimmed),
                    labels.join(", ")
                );
                return Ok(json!({
                    "routed": false,
                    "code": "device_ambiguous",
                    "message": msg,
                    "agent": Value::Null,
                }));
            }
            if matches.is_empty() {
                let msg = format!(
                    "None of your devices has the agent ID or name {}. {}",
                    py_single_quote_repr(trimmed),
                    listing
                );
                return Ok(json!({
                    "routed": false,
                    "code": "device_not_found",
                    "message": msg,
                    "agent": Value::Null,
                }));
            }
            let agent = matches[0];
            if !agent
                .get("online")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let msg = format!("Device {} is offline. {}", agent_label(agent), listing);
                return Ok(json!({
                    "routed": false,
                    "code": "device_offline",
                    "message": msg,
                    "agent": agent,
                }));
            }
            return Ok(json!({
                "routed": true,
                "agent": agent,
                "reason": "named",
            }));
        }
    }

    if let Some(err) = policy_error {
        return Ok(json!({
            "routed": false,
            "code": "device_unavailable",
            "message": format!("The device policy is unavailable ({err}); name the device explicitly."),
            "agent": Value::Null,
        }));
    }

    if let Some(def_id) = default_id {
        if !def_id.is_empty() {
            let agent = agents
                .iter()
                .find(|a| a.get("agent_id").and_then(Value::as_str) == Some(def_id));
            let is_online = agent
                .and_then(|a| a.get("online"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if agent.is_none() || !is_online {
                let fallback = json!({"agent_id": def_id, "name": ""});
                let known = agent.unwrap_or(&fallback);
                let msg = format!(
                    "Your default {kind} {} is offline. It is not replaced by another device; name one explicitly or wait for it. {listing}",
                    agent_label(known)
                );
                return Ok(json!({
                    "routed": false,
                    "code": "device_offline",
                    "message": msg,
                    "agent": known,
                }));
            }
            return Ok(json!({
                "routed": true,
                "agent": agent.unwrap(),
                "reason": "default",
            }));
        }
    }

    if online.len() == 1 {
        return Ok(json!({
            "routed": true,
            "agent": online[0],
            "reason": "only_online",
        }));
    }
    if online.is_empty() {
        return Ok(json!({
            "routed": false,
            "code": "device_none",
            "message": "None of your devices is online; nothing was sent.",
            "agent": Value::Null,
        }));
    }
    Ok(json!({
        "routed": false,
        "code": "device_ambiguous",
        "message": format!(
            "{} of your devices are online, the call names none and no default {kind} is marked, so it was not sent. Retry with device set to one agent ID or name, or ask the owner to mark a default on the Devices page. {listing}",
            online.len()
        ),
        "agent": Value::Null,
    }))
}
