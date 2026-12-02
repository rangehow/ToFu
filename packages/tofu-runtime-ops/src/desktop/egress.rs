//! Pure-Rust core for `lib/desktop/egress.py`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use url::Url;

use crate::desktop::bridge::py_single_quote_repr;
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_egress_host_allowed",
    "desktop_egress_loopback_allowed",
    "desktop_egress_check_target",
    "desktop_egress_filter_online_agents",
    "desktop_egress_note_failure",
    "desktop_egress_order_agents",
    "desktop_egress_route_verdict",
    "desktop_egress_decode_frames",
    "desktop_egress_split_line",
    "desktop_egress_clamp_chunk_size",
    "desktop_egress_status_eval",
    "desktop_egress_build_http_params",
    "desktop_egress_decode_http_response",
    "desktop_egress_build_stream_params",
    "desktop_egress_validate_pin",
    "desktop_egress_build_relay_request",
];

fn egress_unavailable(msg: impl Into<String>, reason: &str) -> OpsError {
    OpsError::new("EgressUnavailable", msg).with_extra("reason", Value::String(reason.to_string()))
}

fn parse_url_host_port(raw: &str) -> Option<(String, Option<String>, Option<u16>)> {
    let parsed = Url::parse(raw).ok()?;
    let scheme = parsed.scheme().to_string();
    let host = parsed.host_str().map(|h| {
        let stripped = h
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(h);
        stripped.to_lowercase()
    });
    let port = parsed.port();
    Some((scheme, host, port))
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

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn host_allowed(url_str: &str, allowed: &HashSet<String>) -> bool {
    let Some((_, Some(host), _)) = parse_url_host_port(url_str) else {
        return false;
    };
    allowed.contains(&host)
}

fn loopback_allowed(url_str: &str, port: i64) -> bool {
    if port <= 0 {
        return false;
    }
    let Some((_, Some(host), parsed_port)) = parse_url_host_port(url_str) else {
        return false;
    };
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1")
        && parsed_port.map(i64::from).unwrap_or(0) == port
}

fn decode_b64_lenient(input: &str) -> Result<Vec<u8>, base64::DecodeError> {
    if !input.bytes().any(|b| b.is_ascii_whitespace()) {
        return B64.decode(input);
    }
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    B64.decode(cleaned)
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_egress_host_allowed" => {
            let url_str = payload.get("url").and_then(Value::as_str).unwrap_or("");
            let allowed: HashSet<String> = payload
                .get("allowed_hosts")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.to_lowercase())
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Bool(host_allowed(url_str, &allowed)))
        }
        "desktop_egress_loopback_allowed" => {
            let url_str = payload.get("url").and_then(Value::as_str).unwrap_or("");
            let port = payload.get("port").and_then(Value::as_i64).unwrap_or(0);
            Ok(Value::Bool(loopback_allowed(url_str, port)))
        }
        "desktop_egress_check_target" => check_target(payload),
        "desktop_egress_filter_online_agents" => {
            let owner_scope = payload
                .get("owner_scope")
                .and_then(Value::as_str)
                .unwrap_or("");
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let out: Vec<Value> = agents
                .into_iter()
                .filter(|a| {
                    let has_egress = a
                        .get("capabilities")
                        .and_then(Value::as_object)
                        .is_some_and(|c| is_truthy(c.get("egress")));
                    let uid = val_str(a.get("user_id"));
                    has_egress && uid == owner_scope
                })
                .collect();
            Ok(Value::Array(out))
        }
        "desktop_egress_note_failure" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let base_s = payload.get("base_s").and_then(Value::as_f64).unwrap_or(5.0);
            let cap_s = payload
                .get("cap_s")
                .and_then(Value::as_f64)
                .unwrap_or(120.0);
            let previous = payload.get("previous").and_then(Value::as_array);
            if let Some(prev) = previous {
                let prev_until = prev.first().and_then(Value::as_f64).unwrap_or(0.0);
                if prev_until > now {
                    return Ok(json!({ "changed": false }));
                }
                let prev_streak = prev.get(1).and_then(Value::as_i64).unwrap_or(0);
                let streak = (prev_streak + 1).min(8);
                let cooldown = (base_s * (1i64 << (streak - 1)) as f64).min(cap_s);
                return Ok(json!({
                    "changed": true,
                    "until": now + cooldown,
                    "streak": streak,
                }));
            }
            let cooldown = base_s.min(cap_s);
            Ok(json!({
                "changed": true,
                "until": now + cooldown,
                "streak": 1,
            }))
        }
        "desktop_egress_order_agents" => order_agents(payload),
        "desktop_egress_route_verdict" => route_verdict(payload),
        "desktop_egress_decode_frames" => decode_frames(payload),
        "desktop_egress_split_line" => split_line(payload),
        "desktop_egress_clamp_chunk_size" => {
            let raw = payload.get("chunk_size");
            let limit = match raw {
                None | Some(Value::Null) => 65536i64,
                Some(Value::Number(n)) => {
                    let v = n
                        .as_i64()
                        .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
                        .unwrap_or(65536);
                    if v == 0 {
                        65536
                    } else {
                        v.max(1)
                    }
                }
                Some(Value::String(s)) => s
                    .trim()
                    .parse::<i64>()
                    .map(|v| if v == 0 { 65536 } else { v.max(1) })
                    .unwrap_or(65536),
                Some(Value::Bool(true)) => 1,
                Some(Value::Bool(false)) => 65536,
                _ => 65536,
            };
            Ok(json!(limit))
        }
        "desktop_egress_status_eval" => status_eval(payload),
        "desktop_egress_build_http_params" => build_http_params(payload),
        "desktop_egress_decode_http_response" => decode_http_response(payload),
        "desktop_egress_build_stream_params" => build_stream_params(payload),
        "desktop_egress_validate_pin" => validate_pin(payload),
        "desktop_egress_build_relay_request" => build_relay_request(payload),
        _ => Err(OpsError::value_error(format!("unknown egress op: {op}"))),
    }
}

fn check_target(payload: &Value) -> OpsResult<Value> {
    let url_str = payload.get("url").and_then(Value::as_str).unwrap_or("");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("subscription");
    let loopback_port = payload
        .get("loopback_port")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let allowed: HashSet<String> = payload
        .get("allowed_hosts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_lowercase())
                .collect()
        })
        .unwrap_or_default();

    if target == "loopback" {
        if !loopback_allowed(url_str, loopback_port) {
            return Err(egress_unavailable(
                format!(
                    "loopback relay target not allowed: {} (declared adapter port {loopback_port})",
                    py_single_quote_repr(url_str)
                ),
                "egress_unavailable",
            ));
        }
    } else if target == "node_service" {
        let ok = parse_url_host_port(url_str).is_some_and(|(scheme, host, _)| {
            matches!(scheme.as_str(), "http" | "https") && host.is_some_and(|h| !h.is_empty())
        });
        if !ok {
            return Err(egress_unavailable(
                format!(
                    "invalid node_service target URL: {}",
                    py_single_quote_repr(url_str)
                ),
                "egress_unavailable",
            ));
        }
    } else if !host_allowed(url_str, &allowed) {
        let host_display = parse_url_host_port(url_str)
            .and_then(|(_, h, _)| h)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| py_single_quote_repr(url_str));
        return Err(egress_unavailable(
            format!("egress host not in whitelist: {host_display}"),
            "egress_unavailable",
        ));
    }
    Ok(Value::Bool(true))
}

fn order_agents(payload: &Value) -> OpsResult<Value> {
    let mut agents = payload
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let pinned = payload.get("pinned").and_then(Value::as_str).unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let last_success = payload
        .get("last_success")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cooled: HashSet<String> = payload
        .get("last_failure")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(aid, pair)| {
                    let until = pair.as_array()?.first()?.as_f64()?;
                    if until > now {
                        Some(aid.clone())
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    agents.sort_by(|a, b| {
        let ka = sort_key(a, &cooled, pinned, &last_success);
        let kb = sort_key(b, &cooled, pinned, &last_success);
        ka.0.cmp(&kb.0)
            .then_with(|| ka.1.cmp(&kb.1))
            .then_with(|| ka.2.total_cmp(&kb.2))
            .then_with(|| ka.3.total_cmp(&kb.3))
    });
    Ok(Value::Array(agents))
}

fn sort_key(
    agent: &Value,
    cooled: &HashSet<String>,
    pinned: &str,
    last_success: &Map<String, Value>,
) -> (u8, u8, f64, f64) {
    let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
    let is_cooled = u8::from(cooled.contains(aid));
    let not_pinned = u8::from(aid != pinned);
    let succ = last_success.get(aid).and_then(Value::as_f64).unwrap_or(0.0);
    let seen = agent
        .get("last_seen")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    (is_cooled, not_pinned, -succ, -seen)
}

fn route_verdict(payload: &Value) -> OpsResult<Value> {
    let verdict = payload.get("verdict").and_then(Value::as_str).unwrap_or("");
    let ordered_ids = payload
        .get("ordered_agent_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !ordered_ids.is_empty() {
        return Ok(json!({
            "action": "candidates",
            "candidates": ordered_ids,
        }));
    }
    if verdict == "network_fail" {
        if let Some(delay) = payload.get("recovery_delay").and_then(Value::as_f64) {
            return Ok(json!({
                "action": "recovery_pending",
                "retry_after_s": delay,
            }));
        }
        return Err(egress_unavailable(
            "subscription egress is temporarily unreachable through the \
             configured server proxy paths and no egress-capable desktop \
             agent is online — every route will be re-probed after its \
             short circuit cooldown; for an independent fallback, start the desktop \
             agent with --allow-egress",
            "egress_network",
        ));
    }
    Err(egress_unavailable(
        "server egress to this provider is blocked and no egress-capable \
         desktop agent is online — start the desktop agent with \
         --allow-egress on a machine whose network can reach the provider",
        "egress_blocked",
    ))
}

fn decode_frames(payload: &Value) -> OpsResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let done = payload
        .get("done")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut seq = payload.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let mut status_code = payload.get("status_code").and_then(Value::as_i64);
    let mut headers: Option<Value> = None;
    let mut buf: Vec<u8> = Vec::new();
    let mut had_frames = false;
    let mut bad_meta_count = 0usize;
    let mut bad_body_count = 0usize;

    for frame in &frames {
        let Some(arr) = frame.as_array() else {
            continue;
        };
        let fseq = arr.first().and_then(Value::as_i64).unwrap_or(0);
        let stream = arr.get(1).and_then(Value::as_str).unwrap_or("");
        let data = arr.get(2).and_then(Value::as_str).unwrap_or("");
        had_frames = true;
        if fseq > seq {
            seq = fseq;
        }
        if stream == "meta" && !data.is_empty() {
            match serde_json::from_str::<Value>(data) {
                Ok(Value::Object(meta)) => {
                    status_code = Some(meta.get("status").and_then(Value::as_i64).unwrap_or(0));
                    headers = Some(
                        meta.get("headers")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    );
                }
                _ => {
                    bad_meta_count += 1;
                }
            }
        } else if stream == "body" {
            match decode_b64_lenient(data) {
                Ok(chunk) => buf.extend_from_slice(&chunk),
                Err(_) => bad_body_count += 1,
            }
        } else if stream == "error" {
            return Err(egress_unavailable(
                format!("agent stream error: {data}"),
                "egress_unavailable",
            ));
        }
    }

    Ok(json!({
        "seq": seq,
        "status_code": status_code,
        "headers": headers,
        "appended_b64": B64.encode(&buf),
        "done": done,
        "had_frames": had_frames,
        "bad_meta_count": bad_meta_count,
        "bad_body_count": bad_body_count,
    }))
}

fn split_line(payload: &Value) -> OpsResult<Value> {
    let buf_b64 = payload.get("buf_b64").and_then(Value::as_str).unwrap_or("");
    let raw = B64
        .decode(buf_b64)
        .map_err(|e| OpsError::value_error(format!("invalid buf_b64: {e}")))?;
    let Some(idx) = raw.iter().position(|&b| b == b'\n') else {
        return Ok(json!({ "line": Value::Null }));
    };
    let mut line_bytes = &raw[..idx];
    if line_bytes.ends_with(b"\r") {
        line_bytes = &line_bytes[..line_bytes.len() - 1];
    }
    let line = String::from_utf8_lossy(line_bytes).into_owned();
    let rest_b64 = B64.encode(&raw[idx + 1..]);
    Ok(json!({
        "line": line,
        "rest_b64": rest_b64,
    }))
}

fn status_eval(payload: &Value) -> OpsResult<Value> {
    let origin = payload.get("origin").and_then(Value::as_str).unwrap_or("");
    let route_status = payload
        .get("route_status")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let route_specs = payload
        .get("route_specs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let verdict = payload.get("verdict").and_then(Value::as_str).unwrap_or("");
    let owner_scope = payload
        .get("owner_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let all_agents = payload
        .get("all_agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let preferred_route_id = route_status
        .get("preferred")
        .and_then(Value::as_object)
        .and_then(|p| p.get(origin))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut route_rows: Map<String, Value> = Map::new();
    if let Some(origin_routes) = route_status
        .get("routes")
        .and_then(Value::as_object)
        .and_then(|r| r.get(origin))
        .and_then(Value::as_object)
    {
        for (rid, row) in origin_routes {
            route_rows.insert(rid.clone(), row.clone());
        }
    }
    let mut preferred_label = String::new();
    let mut preferred_mode = String::new();
    for spec in &route_specs {
        let Some(sobj) = spec.as_object() else {
            continue;
        };
        let rid = val_str(sobj.get("route_id"));
        let label = val_str(sobj.get("label"));
        let mode = val_str(sobj.get("mode"));
        if let Some(row_obj) = route_rows.get_mut(&rid).and_then(Value::as_object_mut) {
            row_obj.insert("label".into(), Value::String(label.clone()));
            row_obj.insert("mode".into(), Value::String(mode.clone()));
        }
        if rid == preferred_route_id {
            preferred_label = label;
            preferred_mode = mode;
        }
    }

    let mut out = Map::new();
    out.insert(
        "preferred_server_route".into(),
        Value::String(preferred_route_id),
    );
    out.insert(
        "preferred_server_route_label".into(),
        Value::String(preferred_label),
    );
    out.insert(
        "preferred_server_route_mode".into(),
        Value::String(preferred_mode),
    );
    out.insert("server_routes".into(), Value::Object(route_rows));

    if verdict.is_empty() {
        out.insert("state".into(), json!("unknown"));
        out.insert("verdict".into(), json!(""));
        out.insert("agents".into(), json!([]));
        return Ok(json!({ "spawn_bg_probe": true, "result": Value::Object(out) }));
    }
    if verdict == "ok" {
        out.insert("state".into(), json!("direct"));
        out.insert("verdict".into(), json!(verdict));
        out.insert("agents".into(), json!([]));
        return Ok(json!({ "spawn_bg_probe": false, "result": Value::Object(out) }));
    }

    let capable: Vec<Value> = all_agents
        .iter()
        .filter(|a| {
            !owner_scope.is_empty()
                && a.get("capabilities")
                    .and_then(Value::as_object)
                    .is_some_and(|c| is_truthy(c.get("egress")))
                && val_str(a.get("user_id")) == owner_scope
        })
        .map(|a| {
            json!({
                "agent_id": a.get("agent_id").cloned().unwrap_or(Value::Null),
                "name": val_str(a.get("name")),
            })
        })
        .collect();
    if !capable.is_empty() {
        out.insert("state".into(), json!("agent"));
        out.insert("verdict".into(), json!(verdict));
        out.insert("agents".into(), Value::Array(capable));
        return Ok(json!({ "spawn_bg_probe": true, "result": Value::Object(out) }));
    }
    let scoped_any: Vec<Value> = all_agents
        .iter()
        .filter(|a| !owner_scope.is_empty() && val_str(a.get("user_id")) == owner_scope)
        .map(|a| {
            json!({
                "agent_id": a.get("agent_id").cloned().unwrap_or(Value::Null),
                "name": val_str(a.get("name")),
            })
        })
        .collect();
    if !scoped_any.is_empty() {
        out.insert("state".into(), json!("agent_no_capability"));
        out.insert("verdict".into(), json!(verdict));
        out.insert("agents".into(), Value::Array(scoped_any));
        return Ok(json!({ "spawn_bg_probe": true, "result": Value::Object(out) }));
    }
    out.insert("state".into(), json!("unavailable"));
    out.insert("verdict".into(), json!(verdict));
    out.insert("agents".into(), json!([]));
    Ok(json!({ "spawn_bg_probe": true, "result": Value::Object(out) }))
}

fn build_http_params(payload: &Value) -> OpsResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    let raw_method = payload
        .get("method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("POST");
    let headers = payload
        .get("headers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let body_b64 = payload
        .get("body_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let timeout = payload
        .get("timeout")
        .and_then(Value::as_f64)
        .unwrap_or(30.0);
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("subscription");
    let ttl_s = payload
        .get("ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(120.0);
    let timeout_ms = (timeout.clamp(1.0, 60.0) * 1000.0) as i64;
    let bridge_timeout = (timeout + 15.0).min(ttl_s);
    let host = parse_url_host_port(url)
        .and_then(|(_, h, _)| h)
        .unwrap_or_default();
    Ok(json!({
        "params": {
            "url": url,
            "method": raw_method.to_uppercase(),
            "headers": Value::Object(headers),
            "body_b64": body_b64,
            "timeout_ms": timeout_ms,
            "proxy_mode": "env",
            "target": target,
        },
        "bridge_timeout": bridge_timeout,
        "host": host,
    }))
}

fn decode_http_response(payload: &Value) -> OpsResult<Value> {
    let Some(res) = payload.get("result").and_then(Value::as_object) else {
        return Ok(json!({ "ok": false, "kind": "bridge", "error": "no result" }));
    };
    let status = res.get("status").and_then(Value::as_i64).unwrap_or(0);
    if status == 0 {
        let err = if is_truthy(res.get("error")) {
            val_str(res.get("error"))
        } else {
            "unknown".to_string()
        };
        return Ok(json!({ "ok": false, "kind": "network", "error": err }));
    }
    let b64 = res.get("body_b64").and_then(Value::as_str).unwrap_or("");
    let decoded = match decode_b64_lenient(b64) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Ok(json!({
                "ok": false,
                "kind": "body",
                "error": format!("undecodable body: {e}"),
            }));
        }
    };
    Ok(json!({
        "ok": true,
        "status": status,
        "headers": res.get("headers").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
        "body_b64": B64.encode(&decoded),
        "elapsed_ms": res.get("elapsed_ms").and_then(Value::as_i64).unwrap_or(0),
    }))
}

fn build_stream_params(payload: &Value) -> OpsResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    let raw_method = payload
        .get("method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("POST");
    let headers = payload
        .get("headers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let body_b64 = payload
        .get("body_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ttl_s = payload.get("ttl_s").and_then(Value::as_i64).unwrap_or(1800);
    let stream_id = payload
        .get("stream_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("subscription");
    let host = parse_url_host_port(url)
        .and_then(|(_, h, _)| h)
        .unwrap_or_default();
    Ok(json!({
        "params": {
            "url": url,
            "method": raw_method.to_uppercase(),
            "headers": Value::Object(headers),
            "body_b64": body_b64,
            "timeout_ms": ttl_s * 1000,
            "proxy_mode": "env",
            "stream_id": stream_id,
            "target": target,
        },
        "host": host,
    }))
}

fn validate_pin(payload: &Value) -> OpsResult<Value> {
    let Some(agent_id) = payload.get("agent_id").and_then(Value::as_str) else {
        return Err(OpsError::value_error(
            "agent_id must be a string of at most 128 characters",
        ));
    };
    if agent_id.chars().count() > 128 {
        return Err(OpsError::value_error(
            "agent_id must be a string of at most 128 characters",
        ));
    }
    if !agent_id.is_empty() {
        let eligible: HashSet<&str> = payload
            .get("eligible_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !eligible.contains(agent_id) {
            return Err(OpsError::new(
                "UnknownEgressAgent",
                "agent_id is not an online egress-capable device for this owner",
            ));
        }
    }
    Ok(Value::String(agent_id.to_string()))
}

fn build_relay_request(payload: &Value) -> OpsResult<Value> {
    let mut req = Map::new();
    req.insert(
        "consumer_node_id".into(),
        Value::String(val_str(payload.get("consumer_node_id"))),
    );
    req.insert("home_id".into(), json!("home"));
    req.insert(
        "target".into(),
        Value::String(val_str(payload.get("target"))),
    );
    req.insert(
        "protocol".into(),
        Value::String(val_str(payload.get("protocol"))),
    );
    req.insert("configured_proxy_available".into(), json!(false));
    req.insert(
        "data_classification".into(),
        Value::String(val_str(payload.get("data_classification"))),
    );
    req.insert(
        "requires_source_egress".into(),
        Value::Bool(is_truthy(payload.get("requires_source_egress"))),
    );
    if is_truthy(payload.get("task_id")) {
        req.insert(
            "task_id".into(),
            Value::String(val_str(payload.get("task_id"))),
        );
    }
    if is_truthy(payload.get("task_scope")) {
        req.insert(
            "task_scope".into(),
            Value::String(val_str(payload.get("task_scope"))),
        );
    }
    Ok(Value::Object(req))
}
