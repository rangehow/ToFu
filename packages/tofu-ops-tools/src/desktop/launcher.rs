#![forbid(unsafe_code)]
//! Pure-Rust desktop launcher version comparison, release parsing, server command builder, diagnostics, and tray text.

use crate::desktop::theme::{apply_placeholders, resolve_strings_for_payload, translate_from_map};
use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};

fn parse_version_parts(v: &str) -> Option<Vec<u64>> {
    if v.is_empty() {
        return None;
    }
    let stripped = v.trim_start_matches(['v', 'V']);
    let core = stripped
        .split_once('-')
        .map(|(head, _)| head)
        .unwrap_or(stripped);
    let core = core.split_once('+').map(|(head, _)| head).unwrap_or(core);
    let mut parts = Vec::new();
    for chunk in core.split('.') {
        let digits: String = chunk.chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            break;
        }
        let parsed = digits.parse::<u64>().ok()?;
        parts.push(parsed);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

pub fn op_parse_version(payload: &Value) -> RpcResult<Value> {
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    let parts = parse_version_parts(version);
    Ok(json!({ "parts": parts }))
}

pub fn op_compare_versions(payload: &Value) -> RpcResult<Value> {
    let local_raw = payload.get("local").and_then(Value::as_str).unwrap_or("");
    let latest_raw = payload.get("latest").and_then(Value::as_str).unwrap_or("");
    let local_parts = parse_version_parts(local_raw);
    let latest_parts = parse_version_parts(latest_raw);
    let update_available = match (&local_parts, &latest_parts) {
        (Some(l), Some(r)) => r > l,
        _ => false,
    };
    Ok(json!({
        "update_available": update_available,
        "local_parts": local_parts,
        "latest_parts": latest_parts,
    }))
}

pub fn op_extract_github_release_tag(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    let parsed: Value = serde_json::from_str(body)
        .map_err(|err| RpcError::value_error(format!("invalid release JSON: {err}")))?;
    let tag = parsed
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            parsed
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
        .map(|s| s.trim().to_string());
    Ok(json!({ "tag": tag }))
}

pub fn op_build_server_command(payload: &Value) -> RpcResult<Value> {
    let mut env = payload
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let exe_dir = payload
        .get("exe_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing exe_dir"))?;
    let log_path = payload
        .get("log_path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing log_path"))?;
    let port = payload
        .get("port")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing port"))?;
    let frozen = payload
        .get("frozen")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let executable = payload
        .get("executable")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing executable"))?;
    let server_script = payload
        .get("server_script")
        .and_then(Value::as_str)
        .unwrap_or("server.py");

    env.insert(
        "TOFU_PROJECT_PATH".to_string(),
        Value::String(exe_dir.to_string()),
    );
    env.insert("PORT".to_string(), Value::String(port.to_string()));
    env.insert(
        "BIND_HOST".to_string(),
        Value::String("127.0.0.1".to_string()),
    );
    env.insert("TOFU_TLS".to_string(), Value::String("0".to_string()));
    env.insert(
        "TOFU_SERVER_WORKER".to_string(),
        Value::String("1".to_string()),
    );
    env.insert(
        "TOFU_MANAGED_BY".to_string(),
        Value::String("desktop".to_string()),
    );
    env.insert(
        "TOFU_EXTERNAL_CONSOLE_LOG".to_string(),
        Value::String(log_path.to_string()),
    );
    env.insert(
        "TOFU_EXTERNAL_CONSOLE_STREAM".to_string(),
        Value::String("desktop_console".to_string()),
    );

    if let Some(child_env) = payload.get("child_env").and_then(Value::as_object) {
        for (k, v) in child_env {
            env.insert(k.clone(), v.clone());
        }
    }

    let argv = if frozen {
        env.insert(
            "TOFU_RUN_SERVER".to_string(),
            Value::String("1".to_string()),
        );
        vec![executable.to_string()]
    } else {
        vec![executable.to_string(), server_script.to_string()]
    };

    Ok(json!({
        "argv": argv,
        "env": env,
    }))
}

fn format_py_opt(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn format_status(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "(no status yet)".to_string(),
        Some(Value::Object(m)) if m.is_empty() => "(no status yet)".to_string(),
        Some(Value::String(s)) if s.is_empty() => "(no status yet)".to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn op_format_diag_report(payload: &Value) -> RpcResult<Value> {
    let timestamp = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = payload
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let revision = payload
        .get("revision")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut lines = vec![
        format!("Tofu node diagnostics — {timestamp}"),
        format!("version: {version}"),
        format!("build revision: {revision}"),
        format!("platform: {platform}"),
    ];

    let mut links_by_id: Map<String, Value> = Map::new();
    if let Some(links_err) = payload
        .get("links_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("node links unavailable: {links_err}"));
    } else if let Some(links) = payload.get("links").and_then(Value::as_array) {
        for row in links {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                links_by_id.insert(id.to_string(), row.clone());
            }
        }
    }

    if let Some(cfg_err) = payload
        .get("config_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("config unreadable: {cfg_err}"));
    } else {
        let cfg_path = payload
            .get("config_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        lines.push(format!("config: {cfg_path}"));
        if let Some(attachments) = payload.get("attachments").and_then(Value::as_array) {
            for record in attachments {
                let id = record.get("id").and_then(Value::as_str).unwrap_or("");
                let secret = record.get("secret").and_then(Value::as_str).unwrap_or("");
                let secret_desc = if secret.is_empty() {
                    "none".to_string()
                } else {
                    format!("set ({} chars)", secret.chars().count())
                };
                let link_status = links_by_id.get(id).and_then(|r| r.get("last_status"));
                let candidates = match record.get("candidates") {
                    Some(Value::Array(arr)) => Value::Array(arr.clone()).to_string(),
                    _ => "[]".to_string(),
                };
                lines.push(format!(
                    "server {}: url={} candidates={} state={} secret={} link={}",
                    format_py_opt(record.get("label")),
                    format_py_opt(record.get("url")),
                    candidates,
                    format_py_opt(record.get("state")),
                    secret_desc,
                    format_status(link_status),
                ));
            }
        }
    }

    if let Some(local) = links_by_id.get("local") {
        lines.push(format!(
            "local link: {}",
            format_status(local.get("last_status"))
        ));
    }

    let log_path = payload
        .get("log_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    lines.push(format!("log file: {log_path}"));

    if let Some(log_err) = payload
        .get("log_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("(log unreadable: {log_err})"));
    } else if let Some(tail) = payload.get("log_tail").and_then(Value::as_array) {
        lines.push(format!("--- last {} log lines ---", tail.len()));
        for ln in tail {
            let text = ln.as_str().unwrap_or("");
            lines.push(text.trim_end_matches('\n').to_string());
        }
    }

    Ok(json!({ "report": lines.join("\n") }))
}

pub fn op_merge_cc_restore_state(payload: &Value) -> RpcResult<Value> {
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let saved = payload.get("saved_perms").and_then(Value::as_object);
    let Some(saved_map) = saved.filter(|m| !m.is_empty()) else {
        return Ok(json!({
            "enabled": enabled,
            "has_perms": false,
            "perms": null,
        }));
    };

    let mut merged = payload
        .get("safe_default")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in saved_map {
        let coerced = match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            _ => false,
        };
        merged.insert(k.clone(), Value::Bool(coerced));
    }
    Ok(json!({
        "enabled": enabled,
        "has_perms": true,
        "perms": merged,
    }))
}

pub fn op_format_tray_text(payload: &Value) -> RpcResult<Value> {
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing key"))?;
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let strings = resolve_strings_for_payload(payload)?;
    let base = translate_from_map(&strings, key, lang);
    let text = apply_placeholders(base, payload.get("fill").and_then(Value::as_object));
    Ok(json!({ "text": text }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing_and_comparison() {
        assert_eq!(
            op_parse_version(&json!({ "version": "v0.14.1-beta" })).unwrap()["parts"],
            json!([0, 14, 1])
        );
        assert_eq!(
            op_parse_version(&json!({ "version": "" })).unwrap()["parts"],
            Value::Null
        );
        assert_eq!(
            op_compare_versions(&json!({ "local": "0.14.0", "latest": "v0.14.1" })).unwrap()
                ["update_available"],
            true
        );
        assert_eq!(
            op_compare_versions(&json!({ "local": "0.14.1", "latest": "v0.14.1" })).unwrap()
                ["update_available"],
            false
        );
    }

    #[test]
    fn github_release_tag_extraction() {
        assert_eq!(
            op_extract_github_release_tag(&json!({ "body": r#"{"tag_name":" v0.20.0 "}"# }))
                .unwrap()["tag"],
            "v0.20.0"
        );
        assert_eq!(
            op_extract_github_release_tag(&json!({ "body": r#"{"name":"v0.20.1"}"# })).unwrap()
                ["tag"],
            "v0.20.1"
        );
    }

    #[test]
    fn diag_report_redacts_secret_and_keeps_metadata() {
        let rep = op_format_diag_report(&json!({
            "timestamp": "2026-12-02 10:00:00",
            "version": "0.20.0",
            "revision": "a".repeat(40),
            "platform": "linux",
            "links": [{ "id": "lab", "last_status": { "state": "ok" } }],
            "config_path": "/tmp/node.json",
            "attachments": [{
                "id": "lab",
                "label": "Lab",
                "url": "https://lab.example",
                "candidates": [],
                "state": "active",
                "secret": "tok_SECRET123",
            }],
            "log_path": "/tmp/desktop.log",
            "log_tail": ["link-ready\n"],
        }))
        .unwrap();
        let text = rep["report"].as_str().unwrap();
        assert!(text.contains("server Lab: url=https://lab.example"));
        assert!(text.contains("secret=set (13 chars)"));
        assert!(!text.contains("tok_SECRET123"));
        assert!(text.contains("link-ready"));
    }

    #[test]
    fn merge_cc_restore_state_preserves_deny_by_default_floor() {
        let fresh = op_merge_cc_restore_state(&json!({
            "enabled": false,
            "saved_perms": {},
            "safe_default": { "allow_write": false, "allow_exec": false },
        }))
        .unwrap();
        assert_eq!(fresh["has_perms"], false);

        let restored = op_merge_cc_restore_state(&json!({
            "enabled": true,
            "saved_perms": { "allow_write": true },
            "safe_default": { "allow_write": false, "allow_exec": false },
        }))
        .unwrap();
        assert_eq!(restored["has_perms"], true);
        assert_eq!(restored["perms"]["allow_write"], true);
        assert_eq!(restored["perms"]["allow_exec"], false);
    }
}
