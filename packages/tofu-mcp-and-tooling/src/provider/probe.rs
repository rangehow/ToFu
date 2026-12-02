//! Provider probe response classification, validation, redaction, snapshot migration/alignment,
//! and PCM silence WAV generation.

use std::collections::HashMap;
use std::sync::OnceLock;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RpcResult;

const PROBE_SCHEMA_VERSION: i64 = 2;
const SKIPPED: &str = "skipped";

fn http_status_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bHTTP\s+(\d{3})\b").expect("valid regex"))
}

fn app_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(\bapp(?:lication)?[ _-]?id\b\s*[:=]?\s*)[A-Za-z0-9._-]{6,}")
            .expect("valid regex")
    })
}

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(\bbearer\s+)[A-Za-z0-9._~+/-]{6,}").expect("valid regex"))
}

fn proof_by_surface(surface: &str) -> Option<&'static str> {
    match surface {
        "chat" => Some("generated_text"),
        "image" => Some("image_payload"),
        "transcription" => Some("transcript_payload"),
        "tts" => Some("audio_bytes"),
        "embedding" => Some("embedding_vector"),
        _ => None,
    }
}

pub fn redact_probe_text(body: &str, secret_values: &[String]) -> String {
    let mut text = body.to_owned();
    for secret in secret_values {
        if secret.chars().count() >= 6 {
            text = text.replace(secret.as_str(), "***");
        }
    }
    let text = app_id_re().replace_all(&text, "${1}***");
    let text = bearer_re().replace_all(&text, "${1}***");
    text.into_owned()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn classify_status(code: i64, body: &str, route_missing: bool) -> (&'static str, String) {
    let body = redact_probe_text(body, &[]);
    if route_missing {
        return (
            "not_found",
            format!("HTTP {code} {}", truncate_chars(&body, 120)),
        );
    }
    if (200..300).contains(&code) {
        return ("ok", format!("HTTP {code}"));
    }
    if matches!(code, 400 | 409 | 415 | 422) {
        return (
            "bad_request",
            format!("HTTP {code} {}", truncate_chars(&body, 160)),
        );
    }
    if code == 429 || code == 402 {
        return (
            "rate_limited",
            format!("HTTP {code} {}", truncate_chars(&body, 120)),
        );
    }
    if matches!(code, 401 | 403) {
        return (
            "unauthorized",
            format!("HTTP {code} {}", truncate_chars(&body, 120)),
        );
    }
    if code == 404 {
        return (
            "not_found",
            format!("HTTP {code} {}", truncate_chars(&body, 120)),
        );
    }
    if matches!(code, 500 | 502 | 503 | 504 | 529) {
        return (
            "unavailable",
            format!("HTTP {code} {}", truncate_chars(&body, 120)),
        );
    }
    (
        "error",
        format!("HTTP {code} {}", truncate_chars(&body, 120)),
    )
}

pub fn content_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_owned(),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(s) => out.push_str(s),
                    Value::Object(pobj) => {
                        if matches!(
                            pobj.get("type").and_then(Value::as_str),
                            Some("text" | "output_text")
                        ) {
                            if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                                out.push_str(t);
                            }
                        }
                    }
                    _ => {}
                }
            }
            out.trim().to_owned()
        }
        _ => String::new(),
    }
}

pub fn reasoning_text(value: &Value) -> String {
    let Some(parts) = value.as_array() else {
        return String::new();
    };
    for part in parts {
        let Some(pobj) = part.as_object() else {
            continue;
        };
        let ptype = pobj.get("type").and_then(Value::as_str).unwrap_or("");
        if ptype == "redacted_thinking" {
            if let Some(data) = pobj.get("data").and_then(Value::as_str) {
                let t = data.trim();
                if !t.is_empty() {
                    return t.to_owned();
                }
            }
            continue;
        }
        if !matches!(ptype, "thinking" | "reasoning") {
            continue;
        }
        for key in ["thinking", "reasoning", "text"] {
            if let Some(s) = pobj.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return t.to_owned();
                }
            }
        }
    }
    String::new()
}

pub fn chat_json_text(parsed: &Value, protocol: &str) -> String {
    let Some(obj) = parsed.as_object() else {
        return String::new();
    };
    if protocol == "anthropic" {
        if let Some(content) = obj.get("content") {
            let t = content_text(content);
            if !t.is_empty() {
                return t;
            }
            let r = reasoning_text(content);
            if !r.is_empty() {
                return r;
            }
        }
    }
    if protocol == "responses" {
        if let Some(ot) = obj.get("output_text") {
            let t = content_text(ot);
            if !t.is_empty() {
                return t;
            }
        }
        if let Some(output) = obj.get("output").and_then(Value::as_array) {
            for item in output {
                if let Some(iobj) = item.as_object() {
                    if let Some(c) = iobj.get("content") {
                        let t = content_text(c);
                        if !t.is_empty() {
                            return t;
                        }
                    }
                }
            }
            for item in output {
                let Some(iobj) = item.as_object() else {
                    continue;
                };
                if iobj.get("type").and_then(Value::as_str) != Some("reasoning") {
                    continue;
                }
                for key in ["id", "encrypted_content"] {
                    if let Some(s) = iobj.get(key).and_then(Value::as_str) {
                        let t = s.trim();
                        if !t.is_empty() {
                            return t.to_owned();
                        }
                    }
                }
                if let Some(summary) = iobj.get("summary").and_then(Value::as_array) {
                    for spart in summary {
                        if let Some(s) = spart
                            .as_object()
                            .and_then(|o| o.get("text"))
                            .and_then(Value::as_str)
                        {
                            let t = s.trim();
                            if !t.is_empty() {
                                return t.to_owned();
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(choices) = obj.get("choices").and_then(Value::as_array) {
        for choice in choices {
            let Some(cobj) = choice.as_object() else {
                continue;
            };
            if let Some(msg) = cobj.get("message").and_then(Value::as_object) {
                if let Some(c) = msg.get("content") {
                    let t = content_text(c);
                    if !t.is_empty() {
                        return t;
                    }
                }
                for rkey in ["reasoning_content", "reasoning"] {
                    if let Some(rv) = msg.get(rkey) {
                        let t = content_text(rv);
                        if !t.is_empty() {
                            return t;
                        }
                    }
                }
                if let Some(c) = msg.get("content") {
                    let r = reasoning_text(c);
                    if !r.is_empty() {
                        return r;
                    }
                }
            }
            if let Some(ct) = cobj.get("text") {
                let t = content_text(ct);
                if !t.is_empty() {
                    return t;
                }
            }
        }
    }
    String::new()
}

pub fn sse_generated_text(raw: &str) -> String {
    for line in raw.lines() {
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let Some(eobj) = event.as_object() else {
            continue;
        };
        match eobj.get("delta") {
            Some(Value::String(s)) if !s.trim().is_empty() => return s.trim().to_owned(),
            Some(Value::Object(dobj)) => {
                for key in ["text", "thinking", "signature"] {
                    if let Some(s) = dobj.get(key).and_then(Value::as_str) {
                        let t = s.trim();
                        if !t.is_empty() {
                            return t.to_owned();
                        }
                    }
                }
            }
            _ => {}
        }
        let t = chat_json_text(&event, "responses");
        if !t.is_empty() {
            return t;
        }
        if let Some(resp) = eobj.get("response") {
            let t2 = chat_json_text(resp, "responses");
            if !t2.is_empty() {
                return t2;
            }
        }
    }
    String::new()
}

pub fn validate_chat_response(parsed: &Value, raw: &str, protocol: &str) -> Option<String> {
    if !chat_json_text(parsed, protocol).is_empty() {
        return None;
    }
    if !sse_generated_text(raw).is_empty() {
        return None;
    }
    if parsed.is_null() {
        return Some("non-JSON/non-SSE response".to_owned());
    }
    Some("no generated text in response".to_owned())
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
    }
}

pub fn validate_modality(
    kind: &str,
    parsed: &Value,
    raw: &str,
    raw_bytes: Option<&[u8]>,
) -> Option<String> {
    match kind {
        "embedding" => {
            let Some(data) = parsed
                .as_object()
                .and_then(|o| o.get("data"))
                .and_then(Value::as_array)
            else {
                return if parsed.is_null() || parsed.is_object() {
                    Some("empty embedding vector".to_owned())
                } else {
                    Some("no data[0].embedding".to_owned())
                };
            };
            let Some(first) = data.first().and_then(Value::as_object) else {
                return Some("no data[0].embedding".to_owned());
            };
            if is_truthy(first.get("embedding")) {
                None
            } else {
                Some("empty embedding vector".to_owned())
            }
        }
        "transcription" => {
            let Some(obj) = parsed.as_object() else {
                return Some("non-JSON response".to_owned());
            };
            if obj.get("text").and_then(Value::as_str).is_some() {
                None
            } else {
                Some("missing text field".to_owned())
            }
        }
        "images_api" => {
            let Some(obj) = parsed.as_object() else {
                return if parsed.is_null() {
                    Some("no image payload (b64_json/url)".to_owned())
                } else {
                    Some("no data[0]".to_owned())
                };
            };
            let item = match obj.get("data") {
                None => return Some("no image payload (b64_json/url)".to_owned()),
                Some(Value::Array(arr)) => match arr.first().and_then(Value::as_object) {
                    Some(i) => i,
                    None => return Some("no data[0]".to_owned()),
                },
                _ => return Some("no data[0]".to_owned()),
            };
            if is_truthy(item.get("b64_json")) || is_truthy(item.get("url")) {
                None
            } else {
                Some("no image payload (b64_json/url)".to_owned())
            }
        }
        "image_chat" => {
            let content = parsed
                .as_object()
                .and_then(|o| o.get("choices"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_object)
                .and_then(|c| c.get("message"))
                .and_then(Value::as_object)
                .map(|m| m.get("content").unwrap_or(&Value::Null));
            let Some(c) = content else {
                return Some("no choices[0].message.content".to_owned());
            };
            match c {
                Value::String(s) => {
                    if !s.trim().is_empty() {
                        None
                    } else {
                        Some("empty text content".to_owned())
                    }
                }
                Value::Array(arr) => {
                    if !arr.is_empty() {
                        None
                    } else {
                        Some("empty content parts".to_owned())
                    }
                }
                Value::Null => Some("unexpected content type NoneType".to_owned()),
                Value::Bool(_) => Some("unexpected content type bool".to_owned()),
                Value::Number(_) => Some("unexpected content type int".to_owned()),
                Value::Object(_) => Some("unexpected content type dict".to_owned()),
            }
        }
        "tts" => {
            let owned: Vec<u8>;
            let bytes: &[u8] = if let Some(b) = raw_bytes.filter(|b| !b.is_empty()) {
                b
            } else if !raw.is_empty() {
                owned = raw
                    .chars()
                    .filter(|&c| (c as u32) <= 0xff)
                    .map(|c| c as u8)
                    .collect();
                &owned
            } else {
                return Some("empty body".to_owned());
            };
            if bytes.is_empty() {
                return Some("empty body".to_owned());
            }
            if bytes.starts_with(b"RIFF")
                || bytes.starts_with(b"ID3")
                || bytes.starts_with(b"fLaC")
                || bytes.starts_with(b"OggS")
                || bytes[0] == 0xff
            {
                return None;
            }
            Some("non-audio payload".to_owned())
        }
        _ => None,
    }
}

pub fn http_status_from_detail(detail: &str) -> Option<i64> {
    http_status_re()
        .captures(detail)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
}

pub fn recount_summary(cells: &Map<String, Value>) -> Value {
    let mut n_ok = 0usize;
    let mut n_disable = 0usize;
    let mut n_skipped = 0usize;
    let mut n_neutral = 0usize;
    for cell in cells.values() {
        let Some(cobj) = cell.as_object() else {
            continue;
        };
        let st = cobj.get("status").and_then(Value::as_str).unwrap_or("");
        if st == "ok" {
            n_ok += 1;
        } else if st == SKIPPED {
            n_skipped += 1;
        } else if matches!(st, "not_logged_in" | "unverified") {
            n_neutral += 1;
        }
        if cobj.get("recommend_disable").and_then(Value::as_bool) == Some(true) {
            n_disable += 1;
        }
    }
    let failed = cells.len().saturating_sub(n_ok + n_skipped + n_neutral);
    json!({
        "ok": n_ok,
        "disable": n_disable,
        "skipped": n_skipped,
        "neutral": n_neutral,
        "failed": failed,
    })
}

pub fn normalize_probe_snapshot(snapshot: &Value) -> Value {
    let Some(sobj) = snapshot.as_object() else {
        return snapshot.clone();
    };
    let version = sobj
        .get("probe_schema_version")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(1);
    let mut out = sobj.clone();
    let mut cells_out = Map::new();
    if let Some(raw_cells) = sobj.get("cells").and_then(Value::as_object) {
        for (key, orig) in raw_cells {
            let Some(cobj) = orig.as_object() else {
                continue;
            };
            let mut cell = cobj.clone();
            let raw_detail = cell.get("detail").and_then(Value::as_str).unwrap_or("");
            let detail = redact_probe_text(raw_detail, &[]);
            cell.insert("detail".to_owned(), Value::String(detail.clone()));
            let mut status = cell
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let http_status = match cell.get("http_status") {
                Some(v) if !v.is_boolean() => {
                    v.as_i64().or_else(|| http_status_from_detail(&detail))
                }
                _ => http_status_from_detail(&detail),
            };
            if let Some(hs) = http_status {
                cell.insert("http_status".to_owned(), json!(hs));
            }
            if status == "ok" && http_status.map(|h| h >= 400).unwrap_or(false) {
                let hs = http_status.unwrap();
                status = if matches!(hs, 400 | 409 | 415 | 422) {
                    "bad_request".to_owned()
                } else {
                    "error".to_owned()
                };
                cell.insert("status".to_owned(), Value::String(status.clone()));
                cell.insert("recommend_disable".to_owned(), Value::Bool(true));
                cell.remove("proof");
                let base_d = if detail.is_empty() {
                    format!("HTTP {hs}")
                } else {
                    detail.clone()
                };
                cell.insert(
                    "detail".to_owned(),
                    Value::String(format!(
                        "{base_d} — legacy false-positive corrected; provider rejected the probe request"
                    )),
                );
            } else if status == "ok" && !is_truthy(cell.get("proof")) {
                let surface = cell
                    .get("probe_surface")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("chat");
                if version < PROBE_SCHEMA_VERSION && (surface == "chat" || surface.is_empty()) {
                    cell.insert("status".to_owned(), Value::String("unverified".to_owned()));
                    cell.insert("recommend_disable".to_owned(), Value::Bool(false));
                    let base_d = if detail.is_empty() {
                        "HTTP 2xx".to_owned()
                    } else {
                        detail.clone()
                    };
                    cell.insert(
                        "detail".to_owned(),
                        Value::String(format!(
                            "{base_d} — legacy result did not validate generated content; re-test required"
                        )),
                    );
                } else if let Some(proof) = proof_by_surface(surface) {
                    cell.insert("proof".to_owned(), Value::String(proof.to_owned()));
                }
            }
            if cell.get("status").and_then(Value::as_str) == Some("rate_limited") {
                cell.insert("recommend_disable".to_owned(), Value::Bool(true));
            }
            if cell.get("deployment_enabled") == Some(&Value::Bool(false)) {
                cell.insert("recommend_disable".to_owned(), Value::Bool(false));
            }
            cells_out.insert(key.clone(), Value::Object(cell));
        }
    }
    let summary = recount_summary(&cells_out);
    out.insert("cells".to_owned(), Value::Object(cells_out));
    out.insert(
        "probe_schema_version".to_owned(),
        json!(PROBE_SCHEMA_VERSION),
    );
    out.insert("summary".to_owned(), summary);
    Value::Object(out)
}

pub fn op_redact_probe_text(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    let secrets: Vec<String> = payload
        .get("secret_values")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(redact_probe_text(body, &secrets)))
}

pub fn op_classify_status(payload: &Value) -> RpcResult<Value> {
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    let route_missing = payload
        .get("route_missing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (status, detail) = classify_status(code, body, route_missing);
    Ok(json!([status, detail]))
}

pub fn op_chat_json_text(payload: &Value) -> RpcResult<Value> {
    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    let protocol = payload
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai");
    Ok(Value::String(chat_json_text(parsed, protocol)))
}

pub fn op_sse_generated_text(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(sse_generated_text(raw)))
}

pub fn op_validate_chat_response(payload: &Value) -> RpcResult<Value> {
    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let protocol = payload
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai");
    Ok(match validate_chat_response(parsed, raw, protocol) {
        Some(r) => Value::String(r),
        None => Value::Null,
    })
}

pub fn op_validate_modality(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let decoded = payload
        .get("raw_bytes_b64")
        .and_then(Value::as_str)
        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok());
    Ok(
        match validate_modality(kind, parsed, raw, decoded.as_deref()) {
            Some(r) => Value::String(r),
            None => Value::Null,
        },
    )
}

pub fn op_nonchat_surface(payload: &Value) -> RpcResult<Value> {
    let caps: Vec<&str> = payload
        .get("caps")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let surface = if caps.contains(&"image_gen") {
        Some("image")
    } else if caps.contains(&"transcription") {
        Some("transcription")
    } else if caps.contains(&"tts") {
        Some("tts")
    } else if caps.contains(&"embedding") {
        Some("embedding")
    } else {
        None
    };
    Ok(match surface {
        Some(s) => Value::String(s.to_owned()),
        None => Value::Null,
    })
}

pub fn op_http_status_from_detail(payload: &Value) -> RpcResult<Value> {
    let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
    Ok(match http_status_from_detail(detail) {
        Some(c) => json!(c),
        None => Value::Null,
    })
}

pub fn op_recommend_disable(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(matches!(
        status,
        "rate_limited"
            | "unauthorized"
            | "not_found"
            | "unavailable"
            | "bad_request"
            | "invalid_response"
            | "error"
    )))
}

pub fn op_recount_summary(payload: &Value) -> RpcResult<Value> {
    let cells = payload
        .get("cells")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(recount_summary(&cells))
}

pub fn op_normalize_probe_snapshot(payload: &Value) -> RpcResult<Value> {
    let snapshot = payload.get("snapshot").unwrap_or(&Value::Null);
    Ok(normalize_probe_snapshot(snapshot))
}

pub fn op_align_probe_snapshot(payload: &Value) -> RpcResult<Value> {
    let snapshot = payload.get("snapshot").unwrap_or(&Value::Null);
    let Some(sobj) = snapshot.as_object() else {
        return Ok(snapshot.clone());
    };
    let current: Vec<String> = payload
        .get("credential_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    let recorded: Vec<String> = sobj
        .get("credential_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = sobj.clone();
    out.insert("credential_ids".to_owned(), json!(current));
    if recorded.is_empty() {
        out.insert("cells".to_owned(), Value::Object(Map::new()));
        return Ok(normalize_probe_snapshot(&Value::Object(out)));
    }
    let index_by_id: HashMap<&str, usize> = current
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut cells = Map::new();
    if let Some(raw_cells) = sobj.get("cells").and_then(Value::as_object) {
        for (key, cell_val) in raw_cells {
            let Some(cell) = cell_val.as_object() else {
                continue;
            };
            let mut credential_id = cell
                .get("credential_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if credential_id.is_empty() {
                let pos_str = key.split("::").next().unwrap_or("");
                let Ok(position) = pos_str.parse::<usize>() else {
                    continue;
                };
                if position >= recorded.len() {
                    continue;
                }
                credential_id = recorded[position].clone();
            }
            let Some(&column) = index_by_id.get(credential_id.as_str()) else {
                continue;
            };
            let wire = cell
                .get("model_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    key.split_once("::")
                        .map(|(_, w)| w)
                        .unwrap_or(key)
                        .to_owned()
                });
            let mut moved = cell.clone();
            moved.insert("key_idx".to_owned(), json!(column));
            moved.insert("credential_id".to_owned(), Value::String(credential_id));
            cells.insert(format!("{column}::{wire}"), Value::Object(moved));
        }
    }
    out.insert("cells".to_owned(), Value::Object(cells));
    Ok(normalize_probe_snapshot(&Value::Object(out)))
}

/// Pure-Rust RFC 3174 SHA-1 (zero dependencies, zero unsafe) for legacy `probe_cache_path` hash.
fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

pub fn op_probe_cache_hash(payload: &Value) -> RpcResult<Value> {
    let provider_id = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let digest = sha1_hex(provider_id.as_bytes());
    Ok(Value::String(digest[..16].to_owned()))
}

pub fn op_silence_wav_b64(payload: &Value) -> RpcResult<Value> {
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.3);
    let rate = payload.get("rate").and_then(Value::as_u64).unwrap_or(16000) as u32;
    let samples = (duration_s * (rate as f64)) as usize;
    let pcm_len = samples * 2;
    let mut buf = Vec::with_capacity(44 + pcm_len);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&((36 + pcm_len) as u32).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&(rate * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&(pcm_len as u32).to_le_bytes());
    buf.resize(44 + pcm_len, 0u8);
    Ok(Value::String(
        base64::engine::general_purpose::STANDARD.encode(&buf),
    ))
}
