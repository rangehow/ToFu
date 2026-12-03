//! Passive HTML admission proof, MIME resolution, and preview report builder
//! (`lib/browser/preview.py`).

use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

use crate::url_util::{char_slice, val_to_str, PyUrlSplit};

pub const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_WAIT_MS: i64 = 15_000;
pub const NAV_TIMEOUT_MS: i64 = 15_000;

const PASSIVE_TAGS: &[&str] = &[
    "abbr",
    "address",
    "article",
    "b",
    "bdi",
    "bdo",
    "blockquote",
    "body",
    "br",
    "caption",
    "cite",
    "code",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "i",
    "kbd",
    "li",
    "main",
    "mark",
    "nav",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "section",
    "small",
    "span",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "ul",
    "var",
    "wbr",
];

static PASSIVE_MARKUP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^<(/?)([a-zA-Z][a-zA-Z0-9]*)(/?)>|^<!doctype\s+html\s*>")
        .expect("passive markup regex")
});

/// Prove a bounded UTF-8 document contains only passive, attribute-free HTML tags.
pub fn is_passive_document(content: &[u8]) -> bool {
    if content.len() > MAX_FILE_BYTES {
        return false;
    }
    let Ok(text) = std::str::from_utf8(content) else {
        return false;
    };
    if text
        .chars()
        .any(|c| ((c as u32) < 32 && !matches!(c, '\t' | '\n' | '\r')) || (c as u32) == 127)
    {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = text[offset..].find('<') {
        let pos = offset + rel;
        let Some(caps) = PASSIVE_MARKUP_RE.captures(&text[pos..]) else {
            return false;
        };
        if let Some(tag_m) = caps.get(2) {
            let tag_lower = tag_m.as_str().to_ascii_lowercase();
            if PASSIVE_TAGS.binary_search(&tag_lower.as_str()).is_err() {
                return false;
            }
        }
        offset = pos + caps.get(0).unwrap().end();
    }
    true
}

pub fn guess_mime(path: &str) -> Option<&'static str> {
    let ext = match path.rsplit('.').next() {
        Some(e) if path.contains('.') => format!(".{}", e.to_ascii_lowercase()),
        _ => String::new(),
    };
    match ext.as_str() {
        ".js" | ".mjs" => Some("text/javascript"),
        ".css" => Some("text/css"),
        ".html" | ".htm" => Some("text/html"),
        ".json" | ".map" => Some("application/json"),
        ".svg" => Some("image/svg+xml"),
        ".wasm" => Some("application/wasm"),
        _ => None,
    }
}

pub fn build_preview_report(payload_desc: &str, res: &Value) -> String {
    let mut lines = vec![format!("Page preview — {payload_desc}")];
    let url = val_to_str(res.get("url"));
    let title = val_to_str(res.get("title"));
    lines.push(format!("Final URL: {url}    Title: {title}"));
    let (vw0, vw1) = res
        .get("viewport")
        .and_then(Value::as_array)
        .filter(|a| a.len() >= 2)
        .map(|a| (val_to_str(Some(&a[0])), val_to_str(Some(&a[1]))))
        .unwrap_or_else(|| ("0".to_owned(), "0".to_owned()));
    let full_note = if res
        .get("full_page")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        ", full page"
    } else {
        ""
    };
    let elapsed = match res.get("elapsed_s") {
        Some(v) if !v.is_null() => val_to_str(Some(v)),
        _ => "?".to_owned(),
    };
    lines.push(format!(
        "Viewport: {vw0}x{vw1}{full_note} (rendered in {elapsed}s)"
    ));
    let nav_error = val_to_str(res.get("nav_error"));
    if !nav_error.is_empty() {
        lines.push(format!("NAVIGATION WARNING: {nav_error}"));
    }
    let console = res
        .get("console")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    lines.push(format!("Console messages: {}", console.len()));
    for m in console.iter().take(8) {
        let typ = m
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("log");
        let txt = val_to_str(m.get("text"));
        lines.push(format!("  [{typ}] {txt}"));
    }
    if console.len() > 8 {
        lines.push(format!("  … {} more", console.len() - 8));
    }
    let errors = res
        .get("page_errors")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    lines.push(format!("Uncaught page errors: {}", errors.len()));
    for e in errors.iter().take(8) {
        lines.push(format!("  {}", val_to_str(Some(e))));
    }
    if errors.len() > 8 {
        lines.push(format!("  … {} more", errors.len() - 8));
    }
    let failed = res
        .get("failed_requests")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !failed.is_empty() {
        lines.push(format!("Failed requests: {}", failed.len()));
        for r in failed.iter().take(8) {
            lines.push(format!(
                "  {} — {}",
                val_to_str(r.get("url")),
                val_to_str(r.get("error"))
            ));
        }
    }
    let missing = res
        .get("missing_files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !missing.is_empty() {
        lines.push(format!(
            "Files the page asked for but the project does not have: {}",
            missing.len()
        ));
        for u in missing.iter().take(8) {
            lines.push(format!("  {}", val_to_str(Some(u))));
        }
    }
    let blocked = res
        .get("blocked_external")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !blocked.is_empty() {
        lines.push(format!(
            "External requests blocked (offline preview): {}",
            blocked.len()
        ));
        for u in blocked.iter().take(5) {
            lines.push(format!("  {}", val_to_str(Some(u))));
        }
    }
    lines
        .push("The rendered page is displayed above — analyze the screenshot visually.".to_owned());
    lines.join("\n")
}

pub fn validate_preview_url_and_viewport(
    url: Option<&str>,
    width: i64,
    height: i64,
    full_page: bool,
    wait_ms: i64,
) -> Result<Value, String> {
    if let Some(u) = url {
        let scheme = PyUrlSplit::parse(u).map(|p| p.scheme).unwrap_or_default();
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(format!(
                "Error: only http(s) URLs can be previewed, got: {}",
                char_slice(u, 120)
            ));
        }
    }
    Ok(json!({
        "width": (if width == 0 { 1280 } else { width }).clamp(320, 3840),
        "height": (if height == 0 { 800 } else { height }).clamp(240, 2160),
        "full_page": full_page,
        "wait_ms": wait_ms.clamp(0, MAX_WAIT_MS),
        "timeout_ms": NAV_TIMEOUT_MS,
    }))
}

pub const VIRTUAL_ORIGIN: &str = "http://tofu-preview.invalid";
pub const POLICY_ERROR: &str = "browser_policy_unenforceable";
const TEXT_ITEM_CHARS: usize = 300;

fn percent_encode_path(entry: &str) -> String {
    let mut out = String::with_capacity(entry.len());
    for &b in entry.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn policy_refusal_spec(message: &str) -> Value {
    json!({
        "code": POLICY_ERROR,
        "retryable": false,
        "message": message,
        "next_action": "Do not retry this preview through another network transport. Use a verified passive local HTML file or an allowed source through a tool that enforces the operator ban.",
    })
}

pub fn check_operator_bans(
    persisted: &[String],
    prior: &[String],
    host_valid: bool,
    host: &[String],
    scoped_valid: bool,
    scoped: &[String],
) -> Result<bool, crate::error::BrowserError> {
    if !host_valid {
        return Err(crate::error::BrowserError::value_error(
            "invalid host search.skip_domains policy",
        ));
    }
    if !scoped_valid {
        return Err(crate::error::BrowserError::value_error(
            "invalid call-bound search.skip_domains policy",
        ));
    }
    let prior_set: std::collections::HashSet<&str> = prior.iter().map(String::as_str).collect();
    let host_set: std::collections::HashSet<&str> = host.iter().map(String::as_str).collect();
    let host_active = host_set != prior_set && !host_set.is_empty();
    Ok(!persisted.is_empty() || host_active || !scoped.is_empty())
}

#[allow(clippy::too_many_arguments)]
pub fn validate_preview_input(
    has_path: bool,
    has_url: bool,
    has_project: bool,
    url: Option<&str>,
    width: i64,
    height: i64,
    full_page: bool,
    wait_ms: i64,
) -> Value {
    if has_path == has_url {
        return json!({"ok": false, "error": "Error: exactly one of \"path\" or \"url\" is required."});
    }
    if has_path && !has_project {
        return json!({"ok": false, "error": "Error: \"path\" mode requires an attached project."});
    }
    match validate_preview_url_and_viewport(
        if has_url { url } else { None },
        width,
        height,
        full_page,
        wait_ms,
    ) {
        Ok(base_payload) => json!({"ok": true, "base_payload": base_payload}),
        Err(msg) => json!({"ok": false, "error": msg}),
    }
}

pub fn validate_file_target(
    path: &str,
    root: &str,
    abs_path: &str,
    is_file: bool,
    sep: &str,
) -> Value {
    let prefix = if root.ends_with(sep) {
        root.to_owned()
    } else {
        format!("{root}{sep}")
    };
    if abs_path != root && !abs_path.starts_with(&prefix) {
        return json!({"ok": false, "error": format!("Error: {path} resolves outside the project root.")});
    }
    if !is_file {
        return json!({"ok": false, "error": format!("Error: file not found: {path}")});
    }
    let lower = abs_path.to_ascii_lowercase();
    if !(lower.ends_with(".html") || lower.ends_with(".htm")) {
        return json!({"ok": false, "error": format!("Error: {path} is not an HTML file — preview renders .html/.htm pages.")});
    }
    let rel = abs_path
        .strip_prefix(&prefix)
        .unwrap_or("")
        .replace(sep, "/");
    json!({
        "ok": true,
        "payload": {"mode": "file", "web_root": root, "entry": rel},
    })
}

pub fn classify_virtual_request(
    url: &str,
    method: &str,
    pinned_entry: Option<&str>,
    has_pinned_content: bool,
) -> Value {
    if has_pinned_content {
        let expected = format!(
            "{VIRTUAL_ORIGIN}/{}",
            percent_encode_path(pinned_entry.unwrap_or(""))
        );
        if url == expected && matches!(method, "GET" | "HEAD") {
            return json!({"action": "serve_pinned"});
        }
        return json!({"action": "abort"});
    }
    let origin_prefix = format!("{VIRTUAL_ORIGIN}/");
    if !url.to_ascii_lowercase().starts_with(&origin_prefix) {
        return json!({
            "action": "abort_external",
            "clipped_url": char_slice(url, TEXT_ITEM_CHARS),
        });
    }
    if !matches!(method, "GET" | "HEAD") {
        return json!({
            "action": "fulfill",
            "response": {"status": 405, "body": "method not allowed", "content_type": "text/plain"},
            "absent": false,
        });
    }
    json!({
        "action": "read_local",
        "clipped_url": char_slice(url, TEXT_ITEM_CHARS),
    })
}

pub fn classify_preview_outcome(
    desc: &str,
    result: &Value,
    full_page: bool,
    width: i64,
    height: i64,
) -> Value {
    let Some(map) = result.as_object() else {
        return json!({"kind": "error_text", "text": format!("Error: preview failed for {desc}: render failed")});
    };
    if !map.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let code = map.get("error_code").and_then(Value::as_str).unwrap_or("");
        if code == POLICY_ERROR {
            let msg = map
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Preview policy could not be verified.");
            return json!({"kind": "typed_error", "spec": policy_refusal_spec(msg)});
        }
        if code == "browser_preview_navigation_failed" {
            let msg = map
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Local preview navigation failed.");
            return json!({
                "kind": "typed_error",
                "spec": {
                    "code": "browser_preview_navigation_failed",
                    "retryable": true,
                    "message": msg,
                    "next_action": "Check the local file and preview runtime; no screenshot was accepted.",
                }
            });
        }
        let msg = map
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("render failed");
        return json!({"kind": "error_text", "text": format!("Error: preview failed for {desc}: {msg}")});
    }
    let mut for_report = map.clone();
    for_report.insert("full_page".into(), Value::Bool(full_page));
    let report = build_preview_report(desc, &Value::Object(for_report));
    json!({
        "kind": "ok",
        "report": report,
        "width": width,
        "height": height,
    })
}

pub fn prepare_render_plan(payload: &Value) -> Value {
    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
    let passive = payload
        .get("offline_static_content")
        .is_some_and(|v| !v.is_null());
    let width = payload
        .get("width")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
        .unwrap_or(1280);
    let height = payload
        .get("height")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
        .unwrap_or(800);
    let full_page = payload
        .get("full_page")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wait_ms = payload
        .get("wait_ms")
        .and_then(Value::as_i64)
        .unwrap_or(1500)
        .clamp(0, MAX_WAIT_MS);
    let timeout_ms = payload
        .get("timeout_ms")
        .and_then(Value::as_i64)
        .unwrap_or(15_000);
    let mut ctx_kwargs = json!({
        "viewport": {"width": width, "height": height},
        "ignore_https_errors": true,
        "java_script_enabled": !passive,
    });
    if passive {
        ctx_kwargs["service_workers"] = Value::String("block".to_owned());
    }
    json!({
        "mode": mode,
        "passive": passive,
        "width": width,
        "height": height,
        "full_page": full_page,
        "wait_ms": wait_ms,
        "timeout_ms": timeout_ms,
        "context_kwargs": ctx_kwargs,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_screenshot_envelope(
    original_size: usize,
    compressed_size: usize,
    compression_applied: bool,
    full_page: bool,
    width: i64,
    height: i64,
    b64: &str,
    report: &str,
) -> Value {
    json!({
        "__screenshot__": true,
        "dataUrl": format!("data:image/jpeg;base64,{b64}"),
        "format": "jpeg",
        "originalSize": original_size,
        "compressedSize": compressed_size,
        "compressionApplied": compression_applied,
        "fullPage": full_page,
        "width": width,
        "height": height,
        "_text_fallback": report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_helpers() {
        assert!(
            !validate_preview_input(false, false, false, None, 1280, 800, false, 1500)["ok"]
                .as_bool()
                .unwrap()
        );
        assert!(validate_preview_input(
            false,
            true,
            false,
            Some("http://127.0.0.1:8000"),
            200,
            100,
            true,
            99_999
        )["ok"]
            .as_bool()
            .unwrap());
        let ft = validate_file_target("sub/a.html", "/proj", "/proj/sub/a.html", true, "/");
        assert_eq!(ft["payload"]["entry"], "sub/a.html");
        assert!(
            !validate_file_target("../x.html", "/proj", "/etc/x.html", true, "/")["ok"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            classify_virtual_request(
                "http://tofu-preview.invalid/a%20b.html",
                "GET",
                Some("a b.html"),
                true
            )["action"],
            "serve_pinned"
        );
        assert_eq!(
            classify_virtual_request("https://evil.test/x", "GET", None, false)["action"],
            "abort_external"
        );
        assert!(
            !check_operator_bans(&[], &["a.test".into()], true, &["a.test".into()], true, &[])
                .unwrap()
        );
        assert!(check_operator_bans(&[], &[], true, &["a.test".into()], true, &[]).unwrap());
        assert!(check_operator_bans(&[], &[], false, &[], true, &[]).is_err());
        let out = classify_preview_outcome(
            "a.html",
            &json!({"ok": false, "error_code": POLICY_ERROR, "error": "blocked"}),
            false,
            1280,
            800,
        );
        assert_eq!(out["kind"], "typed_error");
        assert_eq!(out["spec"]["code"], POLICY_ERROR);
    }

    #[test]
    fn test_passive_document() {
        assert!(is_passive_document(
            b"<!doctype html><html><body><h1>Hi</h1><p>ok</p></body></html>"
        ));
        assert!(!is_passive_document(b"<script>alert(1)</script>"));
        assert!(!is_passive_document(b"<a href='https://evil.test'>x</a>"));
        assert!(!is_passive_document(b"<div onclick='x'>hi</div>"));
        let plan = prepare_render_plan(
            &json!({"mode": "file", "wait_ms": 99999, "offline_static_content": true}),
        );
        assert_eq!(plan["wait_ms"], MAX_WAIT_MS);
        assert_eq!(plan["context_kwargs"]["service_workers"], "block");
        let env = build_screenshot_envelope(100, 80, true, false, 1280, 800, "AAAA", "ok");
        assert_eq!(env["__screenshot__"], true);
        assert_eq!(env["dataUrl"], "data:image/jpeg;base64,AAAA");
    }
}
