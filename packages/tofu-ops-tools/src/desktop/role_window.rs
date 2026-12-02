#![forbid(unsafe_code)]
//! Pure-Rust startup role window state builders and localized display rows.

use crate::desktop::theme::{resolve_strings_for_payload, translate_from_map};
use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};

const TIERS: &[&str] = &[
    "allow_write",
    "allow_exec",
    "allow_gui",
    "allow_egress",
    "allow_codex_login",
];

const TIER_KEYS: &[(&str, &str)] = &[
    ("allow_write", "permWrite"),
    ("allow_exec", "permExec"),
    ("allow_gui", "permGui"),
    ("allow_egress", "permEgress"),
    ("allow_codex_login", "permCodexLogin"),
];

const TIER_DESC_KEYS: &[(&str, &str)] = &[
    ("allow_write", "desktop.role.tierWriteDesc"),
    ("allow_exec", "desktop.role.tierExecDesc"),
    ("allow_gui", "desktop.role.tierGuiDesc"),
    ("allow_egress", "desktop.role.tierEgressDesc"),
    ("allow_codex_login", "desktop.role.tierCodexLoginDesc"),
];

fn value_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_to_py_str(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        other => other.to_string(),
    }
}

fn take_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn op_role_tables(_payload: &Value) -> RpcResult<Value> {
    let tier_keys: Map<String, Value> = TIER_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect();
    let tier_desc_keys: Map<String, Value> = TIER_DESC_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect();
    Ok(json!({
        "tiers": TIERS,
        "tier_keys": tier_keys,
        "tier_desc_keys": tier_desc_keys,
        "tone_colors": {
            "ok": "success",
            "error": "error",
            "muted": "text3",
        },
    }))
}

fn compute_server_status(
    strings: &Map<String, Value>,
    server_state: &str,
    exit_code: Option<&Value>,
    lang: &str,
) -> (&'static str, String, String) {
    if server_state == "stopped" {
        let code_str = match exit_code {
            None | Some(Value::Null) => "?".to_string(),
            Some(v) => value_to_py_str(v),
        };
        let detail = translate_from_map(strings, "desktop.role.serverStoppedDetail", lang)
            .replace("{code}", &code_str);
        return (
            "error",
            translate_from_map(strings, "desktop.role.serverStopped", lang),
            detail,
        );
    }
    if server_state == "starting" {
        return (
            "muted",
            translate_from_map(strings, "desktop.role.serverStarting", lang),
            String::new(),
        );
    }
    (
        "ok",
        translate_from_map(strings, "desktop.role.serverRunning", lang),
        String::new(),
    )
}

pub fn op_server_status(payload: &Value) -> RpcResult<Value> {
    let strings = resolve_strings_for_payload(payload)?;
    let state = payload
        .get("server_state")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let (tone, label, detail) =
        compute_server_status(&strings, state, payload.get("exit_code"), lang);
    Ok(json!({
        "tone": tone,
        "label": label,
        "detail": detail,
    }))
}

fn compute_cc_status(
    strings: &Map<String, Value>,
    cc_state: Option<&Map<String, Value>>,
    lang: &str,
) -> (&'static str, String) {
    let enabled = cc_state.is_some_and(|m| value_truthy(m.get("enabled")));
    if !enabled {
        let error = cc_state
            .and_then(|m| m.get("error"))
            .filter(|v| !v.is_null())
            .map(value_to_py_str)
            .unwrap_or_default();
        let trimmed = error.trim();
        if !trimmed.is_empty() {
            return (
                "error",
                translate_from_map(strings, "desktop.role.ccFailed", lang)
                    .replace("{detail}", &take_chars(trimmed, 160)),
            );
        }
        return (
            "muted",
            translate_from_map(strings, "desktop.role.ccOff", lang),
        );
    }

    let status = cc_state
        .and_then(|m| m.get("last_status"))
        .and_then(Value::as_object);
    let code = status
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if code == "ok" {
        return (
            "ok",
            translate_from_map(strings, "desktop.role.linkOk", lang),
        );
    }
    if code.is_empty() {
        return (
            "muted",
            translate_from_map(strings, "desktop.role.linkWaiting", lang),
        );
    }
    if code == "unreachable" || code == "proxy" {
        return (
            "error",
            translate_from_map(strings, "desktop.role.linkDown", lang),
        );
    }
    let detail = if code == "http" {
        let http_code = status
            .and_then(|s| s.get("code"))
            .map(|v| {
                if v.is_null() {
                    "None".to_string()
                } else {
                    value_to_py_str(v)
                }
            })
            .unwrap_or_else(|| "None".to_string());
        format!("HTTP {http_code}")
    } else {
        let raw_detail = status
            .and_then(|s| s.get("detail"))
            .filter(|v| value_truthy(Some(*v)))
            .map(value_to_py_str);
        raw_detail.unwrap_or_else(|| code.to_string())
    };
    (
        "error",
        translate_from_map(strings, "desktop.role.linkRefused", lang)
            .replace("{detail}", &take_chars(&detail, 120)),
    )
}

pub fn op_cc_status(payload: &Value) -> RpcResult<Value> {
    let strings = resolve_strings_for_payload(payload)?;
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let cc_state = payload.get("cc_state").and_then(Value::as_object);
    let (tone, text) = compute_cc_status(&strings, cc_state, lang);
    Ok(json!({ "tone": tone, "text": text }))
}

fn compute_link_status_text(
    strings: &Map<String, Value>,
    row: &Map<String, Value>,
    lang: &str,
) -> (&'static str, String) {
    if row.get("state").and_then(Value::as_str) == Some("revoked") {
        return (
            "error",
            translate_from_map(strings, "desktop.tray.stAuth", lang),
        );
    }
    if !value_truthy(row.get("enabled")) {
        return (
            "muted",
            translate_from_map(strings, "desktop.tray.stOff", lang),
        );
    }
    let status = row.get("last_status").and_then(Value::as_object);
    let code = status
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if code == "ok" {
        let key = if status
            .and_then(|s| s.get("transport"))
            .and_then(Value::as_str)
            == Some("browser")
        {
            "desktop.tray.stOkBrowser"
        } else {
            "desktop.tray.stOk"
        };
        return ("ok", translate_from_map(strings, key, lang));
    }
    if code.is_empty() {
        return (
            "muted",
            translate_from_map(strings, "desktop.tray.stStarting", lang),
        );
    }
    if code == "auth" {
        return (
            "error",
            translate_from_map(strings, "desktop.tray.stAuth", lang),
        );
    }
    if code == "proxy" {
        return (
            "error",
            translate_from_map(strings, "desktop.tray.stProxy", lang),
        );
    }
    if code == "unreachable" {
        return (
            "error",
            translate_from_map(strings, "desktop.tray.stUnreachable", lang),
        );
    }
    if code == "http" {
        let http_code = status
            .and_then(|s| s.get("code"))
            .filter(|v| value_truthy(Some(*v)))
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        return (
            "error",
            translate_from_map(strings, "desktop.tray.stHttp", lang).replace("{code}", &http_code),
        );
    }
    let detail = status
        .and_then(|s| s.get("detail"))
        .filter(|v| value_truthy(Some(*v)))
        .map(value_to_py_str)
        .unwrap_or_else(|| code.to_string());
    (
        "error",
        translate_from_map(strings, "desktop.tray.stError", lang)
            .replace("{detail}", &take_chars(&detail, 120)),
    )
}

pub fn op_link_status_text(payload: &Value) -> RpcResult<Value> {
    let strings = resolve_strings_for_payload(payload)?;
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let row = payload
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("row must be an object"))?;
    let (tone, phrase) = compute_link_status_text(&strings, row, lang);
    Ok(json!({ "tone": tone, "phrase": phrase }))
}

fn compute_server_rows(
    strings: &Map<String, Value>,
    links: &[Value],
    lang: &str,
) -> RpcResult<Vec<Value>> {
    let template = translate_from_map(strings, "desktop.tray.serverRow", lang);
    let mut rows = Vec::new();
    for entry in links {
        let Some(row) = entry.as_object() else {
            continue;
        };
        if value_truthy(row.get("local")) {
            continue;
        }
        let id = row
            .get("id")
            .ok_or_else(|| RpcError::key_error("id"))?
            .clone();
        let label = row
            .get("label")
            .filter(|v| value_truthy(Some(*v)))
            .map(value_to_py_str)
            .unwrap_or_default();
        let (tone, phrase) = compute_link_status_text(strings, row, lang);
        let text = template
            .replace("{label}", &label)
            .replace("{status}", &phrase);
        rows.push(json!({
            "id": id,
            "label": label,
            "tone": tone,
            "status": phrase,
            "text": text,
        }));
    }
    Ok(rows)
}

pub fn op_server_rows(payload: &Value) -> RpcResult<Value> {
    let strings = resolve_strings_for_payload(payload)?;
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let links = payload
        .get("links")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rows = compute_server_rows(&strings, links, lang)?;
    Ok(json!({ "rows": rows }))
}

pub fn op_role_state_full(payload: &Value) -> RpcResult<Value> {
    let strings = resolve_strings_for_payload(payload)?;
    let port = payload
        .get("port")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("port must be an integer"))?;
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let cc_state = payload.get("cc_state").and_then(Value::as_object);
    let links = payload
        .get("links")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let show_flag = value_truthy(payload.get("show_flag"));
    let server_state = payload
        .get("server_state")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let server_exit_code = payload.get("server_exit_code");
    let autostart = payload.get("autostart").cloned().unwrap_or(Value::Null);

    let (server_tone, server_label, server_detail) =
        compute_server_status(&strings, server_state, server_exit_code, lang);
    let (cc_tone, cc_text) = compute_cc_status(&strings, cc_state, lang);
    let servers = compute_server_rows(&strings, links, lang)?;

    let mut perms_out = Map::new();
    if let Some(perms_map) = cc_state
        .and_then(|m| m.get("perms"))
        .and_then(Value::as_object)
    {
        for (k, v) in perms_map {
            perms_out.insert(k.clone(), Value::Bool(value_truthy(Some(v))));
        }
    }

    Ok(json!({
        "server_tone": server_tone,
        "server_label": server_label,
        "server_detail": server_detail,
        "cc_tone": cc_tone,
        "cc_text": cc_text,
        "kind": "full",
        "lang": lang,
        "role": translate_from_map(&strings, "desktop.role.serverTitle", lang),
        "server_url": format!("http://127.0.0.1:{port}"),
        "servers": servers,
        "cc_enabled": cc_state.is_some_and(|m| value_truthy(m.get("enabled"))),
        "perms": perms_out,
        "tiers": TIERS,
        "autostart": autostart,
        "show_at_startup": show_flag,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_strings() -> Value {
        json!({
            "desktop.role.serverTitle": { "en": "This computer runs your Tofu server", "zh": "这台电脑正在运行你的 Tofu 服务器" },
            "desktop.role.serverRunning": { "en": "Running", "zh": "运行中" },
            "desktop.role.serverStarting": { "en": "Starting", "zh": "启动中" },
            "desktop.role.serverStopped": { "en": "Stopped", "zh": "已停止" },
            "desktop.role.serverStoppedDetail": { "en": "Exit {code}", "zh": "退出码 {code}" },
            "desktop.role.ccOff": { "en": "Off", "zh": "已关闭" },
            "desktop.role.ccFailed": { "en": "Failed: {detail}", "zh": "失败：{detail}" },
            "desktop.role.linkOk": { "en": "Linked", "zh": "已连上" },
            "desktop.role.linkWaiting": { "en": "Waiting", "zh": "等待中" },
            "desktop.role.linkDown": { "en": "Down", "zh": "断开" },
            "desktop.role.linkRefused": { "en": "Refused: {detail}", "zh": "拒绝：{detail}" },
            "desktop.tray.stAuth": { "en": "removed — new pairing link", "zh": "已移除" },
            "desktop.tray.stOff": { "en": "off", "zh": "关闭" },
            "desktop.tray.stOk": { "en": "connected", "zh": "已连上" },
            "desktop.tray.stOkBrowser": { "en": "browser", "zh": "浏览器" },
            "desktop.tray.stStarting": { "en": "starting", "zh": "启动中" },
            "desktop.tray.stProxy": { "en": "proxy", "zh": "代理" },
            "desktop.tray.stUnreachable": { "en": "unreachable", "zh": "不可达" },
            "desktop.tray.stHttp": { "en": "HTTP {code}", "zh": "HTTP {code}" },
            "desktop.tray.stError": { "en": "error — {detail}", "zh": "出错——{detail}" },
            "desktop.tray.serverRow": { "en": "{label} — {status}", "zh": "{label}——{status}" },
        })
    }

    #[test]
    fn role_state_full_filters_local_and_formats_verdicts() {
        let strings = sample_strings();
        let st = op_role_state_full(&json!({
            "port": 14963,
            "cc_state": { "enabled": false, "error": "boom" },
            "links": [
                { "id": "local", "label": "local", "local": true, "enabled": true, "last_status": { "state": "ok" } },
                { "id": "remote1", "label": "http://nas:15000", "local": false, "state": "revoked", "enabled": false },
            ],
            "show_flag": true,
            "lang": "en",
            "server_state": "stopped",
            "server_exit_code": 1,
            "autostart": true,
            "strings": strings,
        }))
        .unwrap();

        assert_eq!(st["server_url"], "http://127.0.0.1:14963");
        assert_eq!(st["server_tone"], "error");
        assert_eq!(st["server_detail"], "Exit 1");
        assert_eq!(st["cc_tone"], "error");
        assert_eq!(st["cc_text"], "Failed: boom");
        assert_eq!(st["servers"].as_array().unwrap().len(), 1);
        assert_eq!(st["servers"][0]["id"], "remote1");
        assert_eq!(st["servers"][0]["tone"], "error");
        assert_eq!(st["autostart"], true);
    }

    #[test]
    fn link_status_error_branch_uses_keyed_detail() {
        let strings = sample_strings();
        let res = op_link_status_text(&json!({
            "row": { "enabled": true, "last_status": { "state": "boom", "detail": "ECONNRESET" } },
            "lang": "zh",
            "strings": strings,
        }))
        .unwrap();
        assert_eq!(res["tone"], "error");
        assert_eq!(res["phrase"], "出错——ECONNRESET");
    }
}
