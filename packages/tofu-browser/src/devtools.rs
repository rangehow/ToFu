//! Model-facing DevTools Bridge validation, sanitization, and rendering (`lib/browser/handlers/_devtools.py`).

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

use crate::network_evidence::{redact_json, redact_url_str};
use crate::research::bounded_int;
use crate::url_util::{char_len, char_slice, py_json_dumps_pretty, val_to_str, PyUrlSplit};

pub const MAX_OUTPUT_CHARS: usize = 60_000;

const ACTIONS: &[&str] = &[
    "breakpoint_remove",
    "breakpoint_set",
    "console_clear",
    "console_read",
    "context_list",
    "debug_start",
    "debug_state",
    "debug_stop",
    "evaluate",
    "frame_evaluate",
    "inspect",
    "pause",
    "resume",
    "script_source",
    "step_into",
    "step_out",
    "step_over",
];

const DEBUG_ACTIONS: &[&str] = &[
    "breakpoint_remove",
    "breakpoint_set",
    "debug_start",
    "debug_state",
    "debug_stop",
    "frame_evaluate",
    "pause",
    "resume",
    "script_source",
    "step_into",
    "step_out",
    "step_over",
];

pub fn validate_and_normalize_devtools_args(fn_args: &Value) -> Result<Value, String> {
    let empty = Map::new();
    let map = fn_args.as_object().unwrap_or(&empty);
    let raw_action = val_to_str(map.get("action"));
    let action = if raw_action.trim().is_empty() {
        "console_read".to_owned()
    } else {
        raw_action.trim().to_ascii_lowercase()
    };
    if ACTIONS.binary_search(&action.as_str()).is_err() {
        return Err("Error: unknown DevTools action.".to_owned());
    }
    let mut required = vec!["devtools_console"];
    if DEBUG_ACTIONS.binary_search(&action.as_str()).is_ok() {
        required.push("js_debugger");
    }
    let mut params = map.clone();
    params.insert("action".into(), Value::String(action.clone()));
    params.insert(
        "observeMs".into(),
        json!(bounded_int(params.get("observeMs"), 250, 50, 5_000)),
    );
    params.insert(
        "maxDepth".into(),
        json!(bounded_int(params.get("maxDepth"), 3, 0, 6)),
    );
    params.insert(
        "sessionTtlMs".into(),
        json!(bounded_int(
            params.get("sessionTtlMs"),
            60_000,
            10_000,
            120_000
        )),
    );
    if params.contains_key("expression") {
        let s = val_to_str(params.get("expression"));
        params.insert(
            "expression".into(),
            Value::String(char_slice(&s, 50_000).to_owned()),
        );
    }
    if params.contains_key("condition") {
        let s = val_to_str(params.get("condition"));
        params.insert(
            "condition".into(),
            Value::String(char_slice(&s, 10_000).to_owned()),
        );
    }
    for (k, lim) in [
        ("sourceUrl", 4_000usize),
        ("sessionId", 256),
        ("scriptId", 256),
        ("breakpointId", 512),
        ("callFrameId", 512),
    ] {
        if params.contains_key(k) {
            let s = val_to_str(params.get(k));
            params.insert(k.into(), Value::String(char_slice(&s, lim).to_owned()));
        }
    }
    for k in ["contextId", "lineNumber", "columnNumber"] {
        if params.contains_key(k) {
            let v = bounded_int(params.get(k), 0, 0, 10_000_000);
            params.insert(k.into(), json!(v));
        }
    }
    Ok(json!({
        "action": action,
        "required_capabilities": required,
        "params": Value::Object(params),
    }))
}

/// Extract HTTP(S) URLs embedded in a DevTools payload for Python `is_read_allowed` evaluation.
pub fn extract_devtools_http_urls(payload: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    collect_devtools_urls(payload, &mut urls, &mut seen, 0);
    urls
}

fn collect_devtools_urls(
    payload: &Value,
    urls: &mut Vec<String>,
    seen: &mut HashSet<String>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    let Some(map) = payload.as_object() else {
        return;
    };
    let mut push_if_http = |raw: &str| {
        let u = raw.trim();
        if u.is_empty() {
            return;
        }
        if let Ok(p) = PyUrlSplit::parse(u) {
            if matches!(p.scheme.as_str(), "http" | "https") && seen.insert(u.to_owned()) {
                urls.push(u.to_owned());
            }
        }
    };
    if let Some(u) = map.get("url").and_then(Value::as_str) {
        push_if_http(u);
    }
    for key in ["entries", "contexts", "scripts", "targets"] {
        if let Some(arr) = map.get(key).and_then(Value::as_array) {
            for row in arr {
                if let Some(rm) = row.as_object() {
                    let u = val_to_str(rm.get("url"));
                    let cand = if !u.is_empty() {
                        u
                    } else {
                        val_to_str(rm.get("origin"))
                    };
                    push_if_http(&cand);
                }
            }
        }
    }
    if let Some(frames) = map
        .get("paused")
        .and_then(Value::as_object)
        .and_then(|p| p.get("callFrames"))
        .and_then(Value::as_array)
    {
        for f in frames {
            if let Some(fm) = f.as_object() {
                push_if_http(&val_to_str(fm.get("url")));
            }
        }
    }
    if let Some(script) = map.get("script").and_then(Value::as_object) {
        push_if_http(&val_to_str(script.get("url")));
    }
    if let Some(state) = map.get("state") {
        collect_devtools_urls(state, urls, seen, depth + 1);
    }
}

pub fn url_is_visible(raw: &str, allowed_map: &HashMap<String, bool>) -> bool {
    let url = raw.trim();
    if url.is_empty() {
        return true;
    }
    let Ok(parts) = PyUrlSplit::parse(url) else {
        return false;
    };
    if matches!(parts.scheme.as_str(), "webpack" | "blob" | "data") {
        return true;
    }
    if !matches!(parts.scheme.as_str(), "http" | "https") {
        return false;
    }
    allowed_map.get(url).copied().unwrap_or(false)
}

fn redact_devtools_urls(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, child) in map {
                let kl = k.to_ascii_lowercase();
                if matches!(kl.as_str(), "url" | "sourceurl") {
                    if let Value::String(s) = child {
                        out.insert(k, Value::String(redact_url_str(&s)));
                        continue;
                    }
                }
                out.insert(k, redact_devtools_urls(child));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(redact_devtools_urls).collect()),
        other => other,
    }
}

pub fn sanitize_devtools_result(payload: &Value, allowed_map: &HashMap<String, bool>) -> Value {
    sanitize_devtools_inner(payload, allowed_map, 0)
}

fn sanitize_devtools_inner(
    payload: &Value,
    allowed_map: &HashMap<String, bool>,
    depth: usize,
) -> Value {
    let mut value = payload.as_object().cloned().unwrap_or_default();
    if depth <= 16 {
        for key in ["entries", "contexts", "scripts", "targets"] {
            if let Some(Value::Array(rows)) = value.get(key) {
                let filtered: Vec<Value> = rows
                    .iter()
                    .filter(|row| {
                        let Some(rm) = row.as_object() else {
                            return false;
                        };
                        let u = val_to_str(rm.get("url"));
                        let cand = if !u.is_empty() {
                            u
                        } else {
                            val_to_str(rm.get("origin"))
                        };
                        url_is_visible(&cand, allowed_map)
                    })
                    .cloned()
                    .collect();
                value.insert(key.into(), Value::Array(filtered));
            }
        }
        if let Some(Value::Object(paused_orig)) = value.get("paused") {
            if let Some(Value::Array(frames)) = paused_orig.get("callFrames") {
                let mut paused = paused_orig.clone();
                let filtered: Vec<Value> = frames
                    .iter()
                    .filter(|f| {
                        f.as_object().is_some_and(|fm| {
                            url_is_visible(&val_to_str(fm.get("url")), allowed_map)
                        })
                    })
                    .cloned()
                    .collect();
                paused.insert("callFrames".into(), Value::Array(filtered));
                value.insert("paused".into(), Value::Object(paused));
            }
        }
        if let Some(state_val) = value.get("state").cloned() {
            if state_val.is_object() {
                let cleaned_state = sanitize_devtools_inner(&state_val, allowed_map, depth + 1);
                value.insert("state".into(), cleaned_state);
            }
        }
        if let Some(Value::Object(script)) = value.get("script") {
            if !url_is_visible(&val_to_str(script.get("url")), allowed_map) {
                value.shift_remove("source");
                value.insert("sourceDenied".into(), Value::Bool(true));
            }
        }
    }
    let redacted = redact_json(&Value::Object(value), 8192);
    redact_devtools_urls(redacted)
}

pub fn render_devtools_output(action: &str, final_url: &str, sanitized: &Value) -> Value {
    let rendered = py_json_dumps_pretty(sanitized);
    let shown_url = redact_url_str(final_url);
    let model_text = format!("DevTools {action} · {shown_url}\n{rendered}");
    if char_len(&rendered) <= MAX_OUTPUT_CHARS {
        json!({
            "truncated": false,
            "model_text": model_text,
        })
    } else {
        let bounded = format!(
            "{}\n…[DevTools output truncated]",
            char_slice(&rendered, MAX_OUTPUT_CHARS)
        );
        let truncated_text = format!("DevTools {action} · {shown_url}\n{bounded}");
        json!({
            "truncated": true,
            "model_text": model_text,
            "truncated_text": truncated_text,
        })
    }
}
