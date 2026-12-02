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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_passive_document() {
        assert!(is_passive_document(
            b"<!doctype html><html><body><h1>Hi</h1><p>ok</p></body></html>"
        ));
        assert!(!is_passive_document(b"<script>alert(1)</script>"));
        assert!(!is_passive_document(b"<a href='https://evil.test'>x</a>"));
        assert!(!is_passive_document(b"<div onclick='x'>hi</div>"));
    }
}
