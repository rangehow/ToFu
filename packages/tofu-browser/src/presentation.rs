//! Owner-scoped, output-only browser URL and credential presentation (`lib/browser/presentation.py`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::network_evidence::{has_bad_url_escape, redact_url_str};
use crate::url_util::{html_unescape, py_json_dumps, unquote_strict, PyUrlSplit};

pub const WITHHELD: &str = "[Browser display withheld]";

static URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:https?|wss?)(?::|%(?:25)*3a|&#(?:0*58|x0*3a);)(?:(?:\\/|/|%(?:25)*2f|&#(?:0*47|x0*2f);)){2}[^\s"'<>]*"#,
    )
    .expect("presentation url regex")
});

static SCHEME_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?|wss?)://").expect("scheme prefix regex"));

static AMBIGUOUS_ENCODED_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:https?|wss?)%25(?:3a|253a)").expect("ambiguous url re"));

/// Pure URL validation half of `page_display_allowed`.
/// Returns `true` if `raw_url` is a syntactically safe HTTP(S) URL suitable for policy check.
pub fn validate_display_url(owner_user_id: Option<&Value>, raw_url: Option<&Value>) -> bool {
    let owner = match owner_user_id {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if owner < 1 {
        return false;
    }
    let Some(Value::String(raw)) = raw_url else {
        return false;
    };
    if raw.is_empty()
        || raw.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        || has_bad_url_escape(raw)
    {
        return false;
    }
    let Ok(parsed) = PyUrlSplit::parse(raw) else {
        return false;
    };
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return false;
    }
    let Some(hostname) = parsed.hostname() else {
        return false;
    };
    let Ok(host) = unquote_strict(&hostname) else {
        return false;
    };
    if host
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '@' | '\\' | '/' | '?' | '#'))
        || parsed.netloc.contains('\\')
    {
        return false;
    }
    parsed.port().is_ok()
}

pub fn presentation_url(source: &str, has_known: bool) -> String {
    let safe = redact_url_str(source);
    if !has_known {
        if let Some((head, _)) = safe.split_once('?') {
            return format!("{head}?[query withheld]");
        }
        return safe;
    }
    safe
}

fn is_word_or_colon_slash(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == ':' || c == '/'
}

fn is_rel_url_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>')
}

/// Replace relative URLs/fragments matching Python's `_RELATIVE_URL` regex without lookarounds.
fn replace_relative_urls(input: &str, url_fn: &dyn Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    let len = input.len();
    let mut prev_char: Option<char> = None;

    while idx < len {
        let ch = input[idx..].chars().next().unwrap();
        let can_start = prev_char.is_none_or(|p| !is_word_or_colon_slash(p));
        if can_start && matches!(ch, '/' | '?' | '#') {
            // Find end of token (up to whitespace or " ' < >)
            let mut end = idx;
            for (rel, c) in input[idx..].char_indices() {
                if is_rel_url_delim(c) {
                    break;
                }
                end = idx + rel + c.len_utf8();
            }
            let tok = &input[idx..end];
            let matched = match ch {
                '/' => !tok.starts_with("//") && tok.contains('?'),
                '?' => tok.contains('='),
                '#' => {
                    tok.contains('=')
                        || tok.contains('?')
                        || tok.to_ascii_lowercase().contains("%3d")
                }
                _ => false,
            };
            if matched {
                if ch == '#' {
                    out.push_str("[fragment withheld]");
                } else {
                    out.push_str(&url_fn(tok));
                }
                prev_char = tok.chars().last();
                idx = end;
                continue;
            }
        }
        out.push(ch);
        prev_char = Some(ch);
        idx += ch.len_utf8();
    }
    out
}

/// Pure-Rust projection of `BrowserPresentation.text`.
/// `known_map` optionally maps decoded candidate strings -> known-redacted strings.
pub fn presentation_text(
    source: &str,
    has_known: bool,
    known_map: &HashMap<String, String>,
) -> String {
    let url_proj = |u: &str| -> String {
        let after_known = known_map.get(u).map(String::as_str).unwrap_or(u);
        let projected = presentation_url(after_known, has_known);
        known_map.get(&projected).cloned().unwrap_or(projected)
    };

    let after_abs = URL_RE.replace_all(source, |caps: &regex::Captures| {
        let raw = &caps[0];
        let mut normal = html_unescape(&raw.replace("\\/", "/"));
        if SCHEME_PREFIX_RE.is_match(&normal) {
            let projected = url_proj(&normal);
            if normal == raw {
                return projected;
            }
            return if projected != normal {
                "[URL withheld]".to_owned()
            } else {
                raw.to_owned()
            };
        }
        for _ in 0..2 {
            match unquote_strict(&normal) {
                Ok(decoded) => {
                    if decoded == normal {
                        break;
                    }
                    normal = decoded;
                }
                Err(_) => return "[URL withheld]".to_owned(),
            }
        }
        if !SCHEME_PREFIX_RE.is_match(&normal) {
            return "[URL withheld]".to_owned();
        }
        if url_proj(&normal) != normal {
            "[URL withheld]".to_owned()
        } else {
            raw.to_owned()
        }
    });

    let safe = replace_relative_urls(&after_abs, &url_proj);
    if safe == source && (source.contains('%') || source.contains('&') || source.contains("\\u")) {
        match unquote_strict(source) {
            Ok(unq) => {
                let decoded = html_unescape(&unq);
                if decoded != source {
                    for m in URL_RE.find_iter(&decoded) {
                        let s = m.as_str();
                        if url_proj(s) != s {
                            return WITHHELD.to_owned();
                        }
                    }
                    if AMBIGUOUS_ENCODED_URL_RE.is_match(&decoded) {
                        return WITHHELD.to_owned();
                    }
                }
            }
            Err(_) => return WITHHELD.to_owned(),
        }
    }
    safe
}

/// Extract any decoded candidate URLs from `source` that could reveal a known credential
/// after HTML-unescaping / percent-decoding (so Python can check `_redact_known` on them).
pub fn extract_presentation_decoded_candidates(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for m in URL_RE.find_iter(source) {
        let raw = m.as_str();
        let mut normal = html_unescape(&raw.replace("\\/", "/"));
        if SCHEME_PREFIX_RE.is_match(&normal) {
            if normal != raw {
                out.push(normal);
            }
            continue;
        }
        let mut ok = true;
        for _ in 0..2 {
            match unquote_strict(&normal) {
                Ok(decoded) => {
                    if decoded == normal {
                        break;
                    }
                    normal = decoded;
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && SCHEME_PREFIX_RE.is_match(&normal) && normal != raw {
            out.push(normal);
        }
    }
    if source.contains('%') || source.contains('&') || source.contains("\\u") {
        if let Ok(unq) = unquote_strict(source) {
            let decoded = html_unescape(&unq);
            if decoded != source {
                for m in URL_RE.find_iter(&decoded) {
                    out.push(m.as_str().to_owned());
                }
            }
        }
    }
    out
}

/// Project a canonical JSON or plain-text content string.
pub fn presentation_content(
    text: &str,
    has_known: bool,
    known_map: &HashMap<String, String>,
) -> Value {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(val) = serde_json::from_str::<Value>(text) {
            match project_json_val(&val, has_known, known_map, 0) {
                Ok(projected) => {
                    if projected != val {
                        return json!({"text": py_json_dumps(&projected), "is_json": true});
                    }
                    return json!({"text": text, "is_json": true});
                }
                Err(_) => {
                    return json!({"text": WITHHELD, "is_json": true});
                }
            }
        }
    }
    json!({"text": presentation_text(text, has_known, known_map), "is_json": false})
}

fn project_json_val(
    val: &Value,
    has_known: bool,
    known_map: &HashMap<String, String>,
    depth: usize,
) -> Result<Value, ()> {
    if depth > 128 {
        return Err(());
    }
    match val {
        Value::String(s) => {
            let pre = known_map.get(s).map(String::as_str).unwrap_or(s);
            let proj = presentation_text(pre, has_known, known_map);
            let final_s = known_map.get(&proj).cloned().unwrap_or(proj);
            Ok(Value::String(final_s))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(project_json_val(item, has_known, known_map, depth + 1)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let pre_k = known_map.get(k).map(String::as_str).unwrap_or(k);
                let proj_k = presentation_text(pre_k, has_known, known_map);
                let safe_key = known_map.get(&proj_k).cloned().unwrap_or(proj_k);
                if out.contains_key(&safe_key) {
                    return Err(());
                }
                let safe_v = project_json_val(v, has_known, known_map, depth + 1)?;
                out.insert(safe_key, safe_v);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_relative_and_encoded_url_presentation() {
        let empty = HashMap::new();
        assert_eq!(
            presentation_text("go to https://a.test/?code=SECRET&page=2 now", true, &empty),
            "go to https://a.test/?code=[redacted]&page=2 now"
        );
        assert_eq!(
            presentation_text("path /cb?token=abc&p=1 end", true, &empty),
            "path /cb?token=[redacted]&p=1 end"
        );
        assert_eq!(
            presentation_text("anchor #access_token=abc end", true, &empty),
            "anchor [fragment withheld] end"
        );
        assert_eq!(
            presentation_text("https%3A%2F%2Fa.test%2F%3Fcode%3DSECRET", true, &empty),
            "[URL withheld]"
        );
    }

    #[test]
    fn test_validate_display_url() {
        assert!(validate_display_url(
            Some(&json!("41")),
            Some(&json!("https://a.test/ok"))
        ));
        assert!(!validate_display_url(
            Some(&json!("41")),
            Some(&json!("javascript:alert(1)"))
        ));
        assert!(!validate_display_url(
            Some(&json!("41")),
            Some(&json!("https://a.test/%ZZ"))
        ));
        assert!(!validate_display_url(
            Some(&json!("0")),
            Some(&json!("https://a.test/ok"))
        ));
    }
}
