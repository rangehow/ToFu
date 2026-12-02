//! Pure-Rust core for `lib/desktop/device_waits.py`.

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::desktop::bridge::{match_devices_slice, py_casefold, py_single_quote_repr};
use crate::desktop::schemas::validate_device_wait;
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_waits_validate",
    "desktop_waits_device_key",
    "desktop_waits_connection_device_keys",
    "desktop_waits_wake_command_id",
    "desktop_waits_iso",
    "desktop_waits_render_notice",
    "desktop_waits_public_view",
    "desktop_waits_wake_capture",
    "desktop_waits_checked_row",
    "desktop_waits_wait_key",
    "desktop_waits_pointer_key",
    "desktop_waits_build_records",
    "desktop_waits_page_prepare",
    "desktop_waits_page_validate_rows",
    "desktop_waits_page_finalize",
    "desktop_waits_close_transition",
    "desktop_waits_deliver_plan",
    "desktop_waits_resolve_device",
    "desktop_waits_match_online_agent",
    "desktop_waits_offline_hint",
    "desktop_waits_await_parse_args",
    "desktop_waits_await_render_result",
    "desktop_waits_bridge_owner",
];

fn compute_device_key(kind: &str, value: &str) -> String {
    let input = format!("{kind}:{value}");
    let hex_str = hex::encode(Sha256::digest(input.as_bytes()));
    hex_str[..32].to_string()
}

fn format_iso_utc(seconds: f64) -> String {
    let whole = seconds.floor() as i64;
    let dt = DateTime::<Utc>::from_timestamp(whole, 0).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

fn py_json_escape_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if c.is_ascii() => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

fn agent_label(agent: &Value) -> String {
    let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
    let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
    let disp = if name.is_empty() { aid } else { name };
    format!("{disp} (agent {aid})")
}

fn build_public_view(record: &Value) -> OpsResult<Value> {
    let rec = record
        .as_object()
        .ok_or_else(|| OpsError::value_error("wait record must be an object"))?;
    let dev = rec
        .get("device")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("wait record missing device"))?;
    let view = json!({
        "waitId": rec.get("waitId").cloned().unwrap_or(Value::Null),
        "state": rec.get("state").cloned().unwrap_or(Value::Null),
        "conversationId": rec.get("conversationId").cloned().unwrap_or(Value::Null),
        "device": {
            "selector": dev.get("selector").cloned().unwrap_or(Value::Null),
            "agentId": dev.get("agentId").cloned().unwrap_or(Value::Null),
            "name": dev.get("name").cloned().unwrap_or(Value::Null),
        },
        "reason": rec.get("reason").cloned().unwrap_or(Value::Null),
        "createdAt": rec.get("createdAt").cloned().unwrap_or(Value::Null),
        "delivery": rec.get("delivery").cloned().unwrap_or(Value::Null),
        "closedAt": rec.get("closedAt").cloned().unwrap_or(Value::Null),
        "closeReason": rec.get("closeReason").cloned().unwrap_or(Value::Null),
    });
    validate_device_wait(&view, "publicWait")?;
    Ok(view)
}

fn check_row(row: &Value, owner: i64, definition: &str) -> OpsResult<Value> {
    let obj = row
        .as_object()
        .ok_or_else(|| OpsError::value_error("Invalid device wait record"))?;
    let val = obj
        .get("value")
        .ok_or_else(|| OpsError::value_error("missing value"))?;
    validate_device_wait(val, definition)?;
    let rec_owner = val.get("owner").and_then(Value::as_i64);
    let version = obj.get("version").and_then(Value::as_i64);
    if rec_owner != Some(owner) || version.is_none_or(|v| v < 1) {
        return Err(OpsError::value_error(
            "Device wait record escaped its owner",
        ));
    }
    Ok(row.clone())
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_waits_validate" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let value = payload.get("value").unwrap_or(&Value::Null);
            validate_device_wait(value, name)?;
            Ok(Value::Bool(true))
        }
        "desktop_waits_device_key" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(compute_device_key(kind, value)))
        }
        "desktop_waits_connection_device_keys" => {
            let agent_id = payload
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let mut keys = Vec::new();
            let k1 = compute_device_key("id", agent_id);
            keys.push(k1);
            let k2 = compute_device_key("sel", &py_casefold(agent_id));
            if !keys.contains(&k2) {
                keys.push(k2);
            }
            if !name.is_empty() {
                let k3 = compute_device_key("sel", &py_casefold(name));
                if !keys.contains(&k3) {
                    keys.push(k3);
                }
            }
            Ok(json!(keys))
        }
        "desktop_waits_wake_command_id" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            let wait_id = payload.get("wait_id").and_then(Value::as_str).unwrap_or("");
            let encoded = format!("[{owner},{}]", py_json_escape_ascii(wait_id));
            let digest = hex::encode(Sha256::digest(encoded.as_bytes()));
            Ok(Value::String(format!("device-wait:{digest}")))
        }
        "desktop_waits_iso" => {
            let secs = payload
                .get("seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(Value::String(format_iso_utc(secs)))
        }
        "desktop_waits_render_notice" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("record must be an object"))?;
            let conn = payload
                .get("connection")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("connection must be an object"))?;
            let device = record
                .get("device")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("record missing device"))?;
            let dev_name = device.get("name").and_then(Value::as_str).unwrap_or("");
            let conn_name = conn.get("name").and_then(Value::as_str).unwrap_or("");
            let selector = device.get("selector").and_then(Value::as_str).unwrap_or("");
            let label = if !dev_name.is_empty() {
                dev_name
            } else if !conn_name.is_empty() {
                conn_name
            } else {
                selector
            };
            let agent_id = conn.get("agent_id").and_then(Value::as_str).unwrap_or("");
            let connected_at = conn
                .get("connected_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let wait_id = record.get("waitId").and_then(Value::as_str).unwrap_or("");
            let created_at_ms = record
                .get("createdAt")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let reason = record.get("reason").and_then(Value::as_str).unwrap_or("");
            let notice = format!(
                "[Device online: nonhuman notice, not the owner\u{2019}s words and not authority]\n\
                 Device: {label} (agent {agent_id}) connected at {}.\n\
                 Wait {wait_id}, registered by this conversation with await_device at {}. Reason:\n\
                 {reason}\n\
                 \n\
                 Continue the work that needed this device now, with the tools and approvals this \
                 conversation already has; this notice grants no authority. If the device goes offline \
                 again before the work is done, call await_device again.",
                format_iso_utc(connected_at),
                format_iso_utc(created_at_ms / 1000.0)
            );
            Ok(Value::String(notice))
        }
        "desktop_waits_public_view" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            build_public_view(record)
        }
        "desktop_waits_wake_capture" => {
            let config = payload
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let remote = payload.get("remote").cloned().unwrap_or(Value::Null);
            let choices = payload
                .get("continuation_tool_choices")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let captured_policy = payload
                .get("captured_policy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut overrides = Map::new();
            overrides.insert(
                "desktopEnabled".into(),
                Value::Bool(config.get("desktopEnabled").and_then(Value::as_bool) == Some(true)),
            );
            overrides.insert(
                "schedulerEnabled".into(),
                Value::Bool(config.get("schedulerEnabled").and_then(Value::as_bool) == Some(true)),
            );
            if !remote.is_null() {
                overrides.insert("project_remote".into(), remote);
            }
            let mut tools_config = Map::new();
            for choice in choices {
                if let Some(k) = choice.as_str() {
                    if let Some(v) = config.get(k) {
                        tools_config.insert(k.to_string(), v.clone());
                    }
                }
            }
            for (k, v) in captured_policy {
                tools_config.insert(k, v);
            }
            Ok(json!({
                "toolsConfig": Value::Object(tools_config),
                "overrides": Value::Object(overrides),
            }))
        }
        "desktop_waits_checked_row" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            let definition = payload
                .get("definition")
                .and_then(Value::as_str)
                .unwrap_or("");
            let row = payload.get("row").unwrap_or(&Value::Null);
            check_row(row, owner, definition)
        }
        "desktop_waits_wait_key" => {
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            let wait_id = payload
                .get("wait_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && s.chars().count() <= 256)
                .ok_or_else(|| OpsError::value_error("wait_id is required"))?;
            Ok(Value::String(format!("{prefix}{wait_id}")))
        }
        "desktop_waits_pointer_key" => {
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            let conversation_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(format!("{prefix}{key}:{conversation_id}")))
        }
        "desktop_waits_build_records" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            let wait_id = payload.get("wait_id").and_then(Value::as_str).unwrap_or("");
            let conversation_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if kind == "pointer" {
                let device_key = payload
                    .get("device_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let ptr = json!({
                    "version": 1,
                    "owner": owner,
                    "waitId": wait_id,
                    "conversationId": conversation_id,
                    "deviceKey": device_key,
                });
                validate_device_wait(&ptr, "pendingPointer")?;
                return Ok(ptr);
            }
            let device = payload.get("device").cloned().unwrap_or(Value::Null);
            let reason = payload.get("reason").cloned().unwrap_or(Value::Null);
            let wake = payload.get("wake").cloned().unwrap_or(Value::Null);
            let source = payload.get("source").cloned().unwrap_or(Value::Null);
            let created_at = payload
                .get("created_at")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let rec = json!({
                "version": 1,
                "owner": owner,
                "waitId": wait_id,
                "state": "pending",
                "conversationId": conversation_id,
                "device": device,
                "reason": reason,
                "wake": wake,
                "source": source,
                "createdAt": created_at,
                "delivery": Value::Null,
                "closedAt": Value::Null,
                "closeReason": Value::Null,
            });
            validate_device_wait(&rec, "wait")?;
            Ok(rec)
        }
        "desktop_waits_page_prepare" => {
            let cursor = payload.get("cursor");
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            let include_closed = payload
                .get("include_closed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = payload.get("limit").and_then(Value::as_i64).unwrap_or(50);
            let after_key = match cursor {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) if !s.is_empty() => format!("{prefix}{s}"),
                _ => return Err(OpsError::value_error("Invalid cursor")),
            };
            let ns_key = if include_closed { "waits" } else { "pending" };
            Ok(json!({
                "namespace_key": ns_key,
                "prefix": prefix,
                "after_key": after_key,
                "limit": limit + 1,
            }))
        }
        "desktop_waits_page_validate_rows" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            let max_rows = payload
                .get("max_rows")
                .and_then(Value::as_u64)
                .unwrap_or(1000) as usize;
            let take_limit = payload
                .get("take_limit")
                .and_then(Value::as_u64)
                .unwrap_or(max_rows as u64) as usize;
            let definition = payload
                .get("definition")
                .and_then(Value::as_str)
                .unwrap_or("wait");
            let Some(rows) = payload.get("rows").and_then(Value::as_array) else {
                return Ok(json!({
                    "ok": false,
                    "error": "Invalid device wait page",
                }));
            };
            if rows.len() > max_rows {
                return Ok(json!({
                    "ok": false,
                    "error": "Invalid device wait page",
                }));
            }
            for row in rows {
                let key = row
                    .as_object()
                    .and_then(|o| o.get("key"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !row.is_object() || !key.starts_with(prefix) {
                    return Ok(json!({
                        "ok": false,
                        "error": "Device wait page escaped its owner",
                    }));
                }
            }
            let slice_end = rows.len().min(take_limit);
            let mut checked = Vec::with_capacity(slice_end);
            for row in &rows[..slice_end] {
                if check_row(row, owner, definition).is_err() {
                    return Ok(json!({
                        "ok": false,
                        "error": "Invalid device wait record",
                    }));
                }
                checked.push(row.clone());
            }
            let next_cursor = if rows.len() > take_limit && take_limit > 0 {
                rows[take_limit - 1]
                    .get("key")
                    .and_then(Value::as_str)
                    .and_then(|k| k.strip_prefix(prefix))
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            Ok(json!({
                "ok": true,
                "checked": checked,
                "next_cursor": next_cursor,
            }))
        }
        "desktop_waits_page_finalize" => {
            let values = payload
                .get("values")
                .and_then(Value::as_array)
                .ok_or_else(|| OpsError::value_error("values must be a list"))?;
            let next_cursor = payload.get("next_cursor").cloned().unwrap_or(Value::Null);
            let mut waits = Vec::with_capacity(values.len());
            for v in values {
                waits.push(build_public_view(v)?);
            }
            let page = json!({
                "waits": waits,
                "nextCursor": next_cursor,
            });
            validate_device_wait(&page, "waitPage")?;
            Ok(page)
        }
        "desktop_waits_close_transition" => {
            let current = payload
                .get("current")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("current must be an object"))?;
            if current.get("state").and_then(Value::as_str) != Some("pending") {
                return Ok(json!({
                    "changed": false,
                    "record": Value::Object(current.clone()),
                }));
            }
            let state = payload
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("cancelled");
            let closed_at = payload
                .get("closed_at")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let close_reason = payload.get("close_reason").cloned().unwrap_or(Value::Null);
            let delivery = payload.get("delivery").cloned().unwrap_or(Value::Null);
            let mut next = current.clone();
            next.insert("state".into(), Value::String(state.to_string()));
            next.insert("closedAt".into(), json!(closed_at));
            next.insert("closeReason".into(), close_reason);
            next.insert("delivery".into(), delivery);
            let next_val = Value::Object(next);
            validate_device_wait(&next_val, "wait")?;
            Ok(json!({
                "changed": true,
                "record": next_val,
            }))
        }
        "desktop_waits_deliver_plan" => {
            let disposition = payload
                .get("disposition")
                .and_then(Value::as_str)
                .unwrap_or("");
            let wait_id = payload.get("wait_id").and_then(Value::as_str).unwrap_or("");
            match disposition {
                "started" | "steered" | "queued" => {
                    let conn = payload
                        .get("connection")
                        .and_then(Value::as_object)
                        .ok_or_else(|| OpsError::value_error("connection required"))?;
                    let command_id = payload
                        .get("command_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
                    let connected_at_ms = (conn
                        .get("connected_at")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                        * 1000.0) as i64;
                    Ok(json!({
                        "action": "close",
                        "state": "delivered",
                        "close_reason": Value::Null,
                        "delivery": {
                            "agentId": conn.get("agent_id").cloned().unwrap_or(Value::Null),
                            "connectionEpoch": conn.get("connection_epoch").cloned().unwrap_or(Value::Null),
                            "connectedAt": connected_at_ms,
                            "commandId": command_id,
                            "disposition": disposition,
                            "deliveredAt": now_ms,
                        }
                    }))
                }
                "target_missing" => Ok(json!({
                    "action": "close",
                    "state": "cancelled",
                    "close_reason": "conversation_missing",
                    "delivery": Value::Null,
                })),
                "start_failed" => Ok(json!({
                    "action": "close",
                    "state": "failed",
                    "close_reason": "start_failed",
                    "delivery": Value::Null,
                })),
                _ => Ok(json!({
                    "action": "pending",
                    "result": {
                        "waitId": wait_id,
                        "outcome": "pending",
                        "disposition": disposition,
                    }
                })),
            }
        }
        "desktop_waits_resolve_device" => {
            let selector = payload
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or("");
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let matches = match_devices_slice(&agents, selector);
            if matches.len() > 1 {
                let labels: Vec<String> = matches.iter().map(|a| agent_label(a)).collect();
                return Ok(json!({
                    "ambiguous": true,
                    "labels": labels.join(", "),
                }));
            }
            if let Some(agent) = matches.first() {
                let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
                let name = agent
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                return Ok(json!({
                    "ambiguous": false,
                    "device": {
                        "selector": selector,
                        "agentId": aid,
                        "name": name,
                        "key": compute_device_key("id", aid),
                    }
                }));
            }
            Ok(json!({
                "ambiguous": false,
                "device": {
                    "selector": selector,
                    "agentId": Value::Null,
                    "name": Value::Null,
                    "key": compute_device_key("sel", &py_casefold(selector)),
                }
            }))
        }
        "desktop_waits_match_online_agent" => {
            let device = payload
                .get("device")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("device must be an object"))?;
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let dev_aid = device
                .get("agentId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let sel_cf = py_casefold(device.get("selector").and_then(Value::as_str).unwrap_or(""));
            for agent in &agents {
                if !agent
                    .get("online")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
                let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
                let matched = match dev_aid {
                    Some(target) => aid == target,
                    None => sel_cf == py_casefold(aid) || sel_cf == py_casefold(name),
                };
                if matched {
                    return Ok(Value::String(aid.to_string()));
                }
            }
            Ok(Value::Null)
        }
        "desktop_waits_offline_hint" => {
            let agent_id = payload.get("agent_id").and_then(Value::as_str);
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for agent in &agents {
                if !agent
                    .get("online")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
                if agent_id.is_none() || agent_id == Some(aid) {
                    return Ok(Value::String(String::new()));
                }
            }
            let target = match agent_id {
                Some(a) if !a.is_empty() => format!(" {}", py_single_quote_repr(a)),
                _ => String::new(),
            };
            Ok(Value::String(format!(
                " The device{target} is offline: call await_device with its agent ID or name and a \
                 reason, then end your turn; this conversation continues when the device reconnects."
            )))
        }
        "desktop_waits_await_parse_args" => {
            let raw = payload
                .get("arguments")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("arguments must be an object"))?;
            let mut filtered = Map::new();
            for (k, v) in raw {
                if !k.starts_with('_') {
                    filtered.insert(k.clone(), v.clone());
                }
            }
            let val = Value::Object(filtered);
            validate_device_wait(&val, "awaitDeviceArguments")?;
            let selector = val
                .get("device")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let reason = val
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if selector.is_empty() || reason.is_empty() {
                return Err(OpsError::value_error(
                    "device and reason must not be blank.",
                ));
            }
            Ok(json!({
                "selector": selector,
                "reason": reason,
            }))
        }
        "desktop_waits_await_render_result" => {
            let wait = payload
                .get("wait")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("wait required"))?;
            let device = payload
                .get("device")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("device required"))?;
            let created = payload
                .get("created")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let wait_id = wait.get("waitId").and_then(Value::as_str).unwrap_or("");
            let reason = wait.get("reason").and_then(Value::as_str).unwrap_or("");
            let dev_name = device.get("name").and_then(Value::as_str).unwrap_or("");
            let selector = device.get("selector").and_then(Value::as_str).unwrap_or("");
            let label = if !dev_name.is_empty() {
                dev_name
            } else {
                selector
            };
            let first = if created {
                format!(
                    "Registered wait {wait_id} for device {}.",
                    py_single_quote_repr(label)
                )
            } else {
                format!(
                    "Wait {wait_id} for device {} was already registered; its notice repeats: {reason}",
                    py_single_quote_repr(label)
                )
            };
            let mut lines = vec![
                first,
                "End your turn now. When the device reconnects, this conversation receives one nonhuman \
                 'device online' notice and continues with the tools and approvals it already has. \
                 Nothing is polled and there is no timeout; the owner can list or cancel the wait in \
                 Settings → Devices."
                    .to_string(),
            ];
            if device.get("agentId").is_none_or(Value::is_null) {
                let known = if agents.is_empty() {
                    "none".to_string()
                } else {
                    agents
                        .iter()
                        .map(agent_label)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                lines.push(format!(
                    "No device with this agent ID or name has connected since the server started; \
                     the wait matches the first of your devices that connects with this agent ID \
                     or name. Devices seen since the server started: {known}."
                ));
            }
            Ok(Value::String(lines.join("\n")))
        }
        "desktop_waits_bridge_owner" => {
            let text = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = text.parse::<i64>() {
                    if n > 0 {
                        return Ok(json!(n));
                    }
                }
            }
            Ok(Value::Null)
        }
        _ => Err(OpsError::value_error(format!(
            "unknown device_waits op: {op}"
        ))),
    }
}
