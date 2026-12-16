//! Browser-capture policy, credential redaction, shape inference, and accepted-response diagnostics
//! (`packages/tofu-browser/src`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::url_util::{
    char_len, char_slice, html_unescape, unquote_plus_strict, val_to_str, PyUrlSplit,
};

pub static NOISE_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:analytics|beacon|collect|telemetry|tracking|sentry|doubleclick|google-analytics|googletagmanager|adservice|/ads?(?:[/?#]|$)|metrics?|pixel|/events?(?:[/?#]|$)|/logs?(?:[/?#]|$))",
    )
    .expect("noise url regex")
});

static BUSINESS_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:data|items?|results?|records?|list|rows?|edges?|nodes?|skills?|title|name|text|content|body|description|desc|price|amount|id|url|author|owner|total|page|cursor|next|rank|score|date|time|count)$",
    )
    .expect("business key regex")
});

static TRACKING_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:event|events|trace|traceid|clientid|visitorid|experiment|abtest|beacon|analytics|metrics?|pixel|logs?)$",
    )
    .expect("tracking key regex")
});

const SECRET_KEY_PARTS: &[&str] = &[
    "accesstoken",
    "refreshtoken",
    "authorization",
    "password",
    "passwd",
    "secret",
    "cookie",
    "credential",
    "sessionid",
    "ssoid",
    "ticket",
];

const SECRET_KEY_EXACT: &[&str] = &["api_key", "apikey", "jwt", "session", "token"];

static BEARER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("bearer regex"));

static TEXT_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(["']?(?:access[_-]?token|refresh[_-]?token|authorization|password|passwd|[a-z0-9_-]{0,64}token|secret|cookie|credential|session[_-]?id|sso[_-]?id|ticket|api[_-]?key)["']?\s*[:=]\s*["']?)([^"'\s,;}]+)"#,
    )
    .expect("text secret regex")
});

pub static URL_SIGNATURE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:sig|signature|(?:^|[^a-z])sign)$|^(?:policy|key-pair-id)$")
        .expect("url sig regex")
});

const URL_SECRET_KEYS: &[&str] = &[
    "accesskeyid",
    "assertion",
    "authkey",
    "authorizationcode",
    "awsaccesskeyid",
    "clientassertion",
    "code",
    "codechallenge",
    "codeverifier",
    "nonce",
    "oauthverifier",
    "samlresponse",
    "state",
];

static STILL_ENCODED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%[0-9a-fA-F]{2}").expect("still encoded regex"));

static HTML_DOC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^\s*(?:<!doctype\s+html|<html\b)").expect("html doc regex"));

static IDENT_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_$][A-Za-z0-9_$]*$").expect("ident regex"));

pub const MAX_RESPONSE_RECORDS: usize = 80;
pub const MAX_JSON_DEPTH: usize = 16;
pub const MAX_SCORE_NODES: usize = 2_000;
pub const MAX_SHAPE_ENTRIES: usize = 48;
pub const SPARSE_PAGE_CHARS: usize = 400;

pub const URL_KEYS: &[&str] = &["url", "detailUrl", "skillUrl", "link", "href", "webUrl"];

pub fn has_bad_url_escape(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return true;
        }
    }
    false
}

pub fn character_budget(val: Option<&Value>) -> usize {
    let n = match val {
        None | Some(Value::Null) => 0,
        Some(Value::Number(num)) => num.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    };
    n.clamp(0, 80_000) as usize
}

pub fn truncate_text(text: &str, limit: usize) -> String {
    if char_len(text) <= limit {
        return text.to_owned();
    }
    let marker = "\n[…context truncated]";
    let marker_len = char_len(marker);
    if limit <= marker_len {
        return char_slice(text, limit).to_owned();
    }
    let mut out = char_slice(text, limit - marker_len).to_owned();
    out.push_str(marker);
    out
}

pub fn is_sensitive_key(key: &str) -> bool {
    let compact: String = key
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    compact.contains("token")
        || SECRET_KEY_EXACT.binary_search(&compact.as_str()).is_ok()
        || SECRET_KEY_PARTS.iter().any(|p| compact.contains(p))
}

pub fn redact_text(value: &str) -> String {
    let step1 = BEARER_RE.replace_all(value, "Bearer [redacted]");
    let step2 = TEXT_SECRET_RE.replace_all(&step1, "${1}[redacted]");
    step2.into_owned()
}

/// Return `(credential_key, char_offset)` sorted by `char_offset`.
pub fn secret_shape_findings(text: &str) -> Vec<(String, usize)> {
    let mut findings: Vec<(String, usize)> = Vec::new();
    for m in BEARER_RE.find_iter(text) {
        let char_off = text[..m.start()].chars().count();
        findings.push(("bearer".to_owned(), char_off));
    }
    for caps in TEXT_SECRET_RE.captures_iter(text) {
        let (Some(full), Some(g1_match)) = (caps.get(0), caps.get(1)) else {
            continue;
        };
        let g1 = g1_match.as_str();
        let key: String = g1
            .chars()
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let char_off = text[..full.start()].chars().count();
        findings.push((key, char_off));
    }
    findings.sort_by_key(|(_, off)| *off);
    findings
}

pub fn redact_json(value: &Value, max_string_chars: usize) -> Value {
    redact_json_with_snapshot_elements(value, max_string_chars, None)
}

/// A detailed snapshot's root element array has its own command limit. Apply
/// the ordinary shared budget to it after the other receipt fields.
pub(crate) fn redact_json_with_snapshot_elements(
    value: &Value,
    max_string_chars: usize,
    element_limit: Option<usize>,
) -> Value {
    let clamped = max_string_chars.clamp(1, 80_000);
    let mut budget = [12_000_i64, 1_048_576_i64];
    redact_json_inner(value, 0, &mut budget, clamped, element_limit)
}

fn redact_json_inner(
    value: &Value,
    depth: usize,
    budget: &mut [i64; 2],
    max_string_chars: usize,
    snapshot_limit: Option<usize>,
) -> Value {
    if depth >= MAX_JSON_DEPTH || budget[0] <= 0 {
        return Value::String("[depth or node limit]".to_owned());
    }
    budget[0] -= 1;
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            let snapshot_elements = snapshot_limit.and_then(|limit| {
                map.get("elements")
                    .filter(|value| value.is_array())
                    .map(|value| (value, limit))
            });
            for (k, v) in map
                .iter()
                .filter(|(key, _)| snapshot_elements.is_none() || *key != "elements")
                .take(80)
            {
                if budget[0] <= 0 {
                    break;
                }
                let key = char_slice(k, 128).to_owned();
                let child = if is_sensitive_key(k) {
                    Value::String("[redacted]".to_owned())
                } else {
                    redact_json_inner(v, depth + 1, budget, max_string_chars, None)
                };
                out.insert(key, child);
            }
            if let Some((elements, limit)) = snapshot_elements {
                let elements = if budget[0] > 0 {
                    redact_json_inner(elements, depth + 1, budget, max_string_chars, Some(limit))
                } else {
                    Value::Array(Vec::new())
                };
                out.insert("elements".into(), elements);
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut out = Vec::new();
            for item in arr.iter().take(snapshot_limit.unwrap_or(100)) {
                if budget[0] <= 0 {
                    break;
                }
                let redacted = redact_json_inner(item, depth + 1, budget, max_string_chars, None);
                if snapshot_limit.is_some() && (budget[0] <= 0 || budget[1] == 0) {
                    break;
                }
                out.push(redacted);
            }
            Value::Array(out)
        }
        Value::String(s) => {
            let max_rem = budget[1].max(0) as usize;
            let count = char_len(s).min(max_string_chars).min(max_rem);
            budget[1] -= count as i64;
            Value::String(redact_text(char_slice(s, count)))
        }
        other => other.clone(),
    }
}

pub fn url_sensitive_key(key: &str) -> bool {
    let compact: String = key
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    STILL_ENCODED_RE.is_match(key)
        || is_sensitive_key(key)
        || URL_SECRET_KEYS.binary_search(&compact.as_str()).is_ok()
        || compact.ends_with("state")
        || URL_SIGNATURE_KEY_RE.is_match(key)
}

fn decode_url_component(value: &str) -> Result<String, String> {
    let mut decoded = html_unescape(&unquote_plus_strict(value)?);
    if STILL_ENCODED_RE.is_match(&decoded) {
        decoded = html_unescape(&unquote_plus_strict(&decoded)?);
    }
    Ok(decoded)
}

fn url_component_is_sensitive(value: &str) -> Result<bool, String> {
    let decoded = decode_url_component(value)?;
    if STILL_ENCODED_RE.is_match(&decoded) || redact_text(&decoded) != decoded {
        return Ok(true);
    }
    match PyUrlSplit::parse(&decoded) {
        Ok(nested) => {
            if !nested.netloc.is_empty()
                && (nested.username().is_some()
                    || nested.password().is_some()
                    || !nested.fragment.is_empty())
            {
                return Ok(true);
            }
        }
        Err(_) => return Ok(true),
    }
    for part in decoded.split(['?', '&', '#', ';']) {
        if let Some((k, _)) = part.split_once('=') {
            if url_sensitive_key(k) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn redact_url(url_opt: Option<&Value>) -> String {
    match url_opt {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(Value::String(raw)) => redact_url_str(raw),
        _ => "[URL withheld]".to_owned(),
    }
}

pub fn redact_url_str(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if raw.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) || has_bad_url_escape(raw) {
        return "[URL withheld]".to_owned();
    }
    let parts = match PyUrlSplit::parse(raw) {
        Ok(p) => p,
        Err(_) => return "[URL withheld]".to_owned(),
    };
    if matches!(parts.scheme.as_str(), "http" | "https" | "ws" | "wss")
        && parts.hostname().is_none()
    {
        return "[URL withheld]".to_owned();
    }
    if !parts.netloc.is_empty() {
        if parts.port().is_err() {
            return "[URL withheld]".to_owned();
        }
        let host = parts.hostname().unwrap_or_default();
        let decoded_host = match unquote_plus_strict(&host) {
            Ok(d) => d,
            Err(_) => return "[URL withheld]".to_owned(),
        };
        if decoded_host.contains('@') || (decoded_host.contains(':') && !host.contains(':')) {
            return "[URL withheld]".to_owned();
        }
    } else {
        let before_q = raw.split('?').next().unwrap_or(raw);
        let before_f = before_q.split('#').next().unwrap_or(before_q);
        if before_f.contains('@') {
            return "[URL withheld]".to_owned();
        }
    }
    let mut base = raw.split('#').next().unwrap_or(raw).to_owned();
    if !parts.netloc.is_empty() && parts.netloc.contains('@') {
        let Some(slashes) = base.find("//") else {
            return "[URL withheld]".to_owned();
        };
        let authority_start = slashes + 2;
        if !base[authority_start..].starts_with(&parts.netloc) {
            return "[URL withheld]".to_owned();
        }
        let hostport = parts
            .netloc
            .rsplit_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(&parts.netloc);
        base = format!(
            "{}{}{}",
            &base[..authority_start],
            hostport,
            &base[authority_start + parts.netloc.len()..]
        );
    }
    let Some((head, query)) = base.split_once('?') else {
        return base;
    };
    // Split query preserving `&` and `;` delimiters
    let mut out = String::with_capacity(base.len());
    out.push_str(head);
    out.push('?');
    let mut start = 0usize;
    let bytes = query.as_bytes();
    let mut i = 0usize;
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b'&' || bytes[i] == b';' {
            let token = &query[start..i];
            if let Some((k, v)) = token.split_once('=') {
                let decoded_k = match decode_url_component(k) {
                    Ok(dk) => dk,
                    Err(_) => return "[URL withheld]".to_owned(),
                };
                let v_sens = match url_component_is_sensitive(v) {
                    Ok(s) => s,
                    Err(_) => return "[URL withheld]".to_owned(),
                };
                if url_sensitive_key(&decoded_k) || v_sens {
                    out.push_str(k);
                    out.push_str("=[redacted]");
                } else {
                    out.push_str(token);
                }
            } else {
                let k_sens = match url_component_is_sensitive(token) {
                    Ok(s) => s,
                    Err(_) => return "[URL withheld]".to_owned(),
                };
                if k_sens {
                    out.push_str("[redacted]");
                } else {
                    out.push_str(token);
                }
            }
            if i < bytes.len() {
                out.push(bytes[i] as char);
            }
            start = i + 1;
        }
        i += 1;
    }
    out
}

pub fn network_rows(payload: &Value) -> Vec<&Map<String, Value>> {
    let Some(obj) = payload.as_object() else {
        return Vec::new();
    };
    let rows = match obj.get("network").and_then(Value::as_object) {
        Some(net) => net.get("responses"),
        None => obj.get("networkResponses"),
    };
    let Some(arr) = rows.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .take(MAX_RESPONSE_RECORDS)
        .filter_map(Value::as_object)
        .collect()
}

pub fn shape_counts(value: &Value) -> (i64, i64, bool) {
    let mut business = 0_i64;
    let mut tracking = 0_i64;
    let mut has_array = false;
    let mut stack: Vec<(&Value, usize)> = vec![(value, 0)];
    let mut visited = 0usize;
    while let Some((current, depth)) = stack.pop() {
        if visited >= MAX_SCORE_NODES {
            break;
        }
        visited += 1;
        if depth > 5 {
            continue;
        }
        match current {
            Value::Array(arr) => {
                if !arr.is_empty() {
                    has_array = true;
                }
                for child in arr.iter().take(3) {
                    stack.push((child, depth + 1));
                }
            }
            Value::Object(map) => {
                for (key, child) in map.iter().take(40) {
                    if BUSINESS_KEY_RE.is_match(key) {
                        business += 1;
                    }
                    if TRACKING_KEY_RE.is_match(key) {
                        tracking += 1;
                    }
                    if child.is_object() || child.is_array() {
                        stack.push((child, depth + 1));
                    }
                }
            }
            _ => {}
        }
    }
    (business, tracking, has_array)
}

pub fn response_status(row: &Map<String, Value>) -> i64 {
    let raw = row.get("status").or_else(|| row.get("responseStatus"));
    match raw {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

pub fn response_content_type(row: &Map<String, Value>) -> String {
    for k in ["contentType", "responseContentType", "ct"] {
        let s = val_to_str(row.get(k));
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

pub fn score_response(row: &Map<String, Value>, body: &Value, counts: (i64, i64, bool)) -> f64 {
    let url = val_to_str(row.get("url"));
    let status = response_status(row);
    let content_type = response_content_type(row).to_ascii_lowercase();
    let mut score = 0.0_f64;
    if (200..300).contains(&status) {
        score += 2.0;
    } else if status == 401 || status == 403 {
        score -= 4.0;
    } else if status >= 400 {
        score -= 2.0;
    }
    if content_type.contains("json") || body.is_object() || body.is_array() {
        score += 3.0;
    } else if content_type.contains("html") {
        score -= 2.0;
    } else if ["text", "xml", "javascript"]
        .iter()
        .any(|p| content_type.contains(p))
    {
        score += 0.5;
    }
    if NOISE_URL_RE.is_match(&url) {
        score -= 7.0;
    }
    match body {
        Value::Array(arr) => {
            score += if arr.is_empty() { -2.0 } else { 3.0 };
        }
        Value::Object(map) => {
            score += if map.is_empty() { -2.0 } else { 1.0 };
            let (business, tracking, has_array) = counts;
            score += (business as f64 * 0.35).min(4.0);
            if has_array {
                score += 2.0;
            }
            if tracking > 0 && business == 0 {
                score -= (tracking as f64 * 0.8).min(4.0);
            }
        }
        Value::String(s) => {
            if HTML_DOC_RE.is_match(s) {
                score -= 3.0;
            } else if char_len(s.trim()) >= 40 {
                score += 1.0;
            }
        }
        _ => {}
    }
    score
}

fn shape_descriptor(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(_) => "boolean".to_owned(),
        Value::String(s) => {
            let n = char_len(s);
            if n <= 80 {
                "string".to_owned()
            } else {
                format!("string(len={n})")
            }
        }
        Value::Number(_) => "number".to_owned(),
        Value::Array(arr) => format!("array({})", arr.len()),
        Value::Object(map) => {
            if map.is_empty() {
                "object(empty)".to_owned()
            } else {
                "object".to_owned()
            }
        }
    }
}

pub fn infer_shape(value: &Value) -> Map<String, Value> {
    let mut shape = Map::new();
    let mut stack: Vec<(String, &Value, usize)> = vec![("$".to_owned(), value, 0)];
    while let Some((path, current, depth)) = stack.pop() {
        if shape.len() >= MAX_SHAPE_ENTRIES {
            stack.push((path, current, depth));
            break;
        }
        shape.insert(path.clone(), Value::String(shape_descriptor(current)));
        if depth >= 6 {
            continue;
        }
        match current {
            Value::Array(arr) if !arr.is_empty() => {
                stack.push((format!("{path}[0]"), &arr[0], depth + 1));
            }
            Value::Object(map) => {
                let items: Vec<(&String, &Value)> = map.iter().take(24).collect();
                for (key, child) in items.into_iter().rev() {
                    let child_path = if IDENT_KEY_RE.is_match(key) {
                        format!("{path}.{key}")
                    } else {
                        let enc = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
                        format!("{path}[{enc}]")
                    };
                    stack.push((child_path, child, depth + 1));
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        shape.insert(
            "(truncated)".to_owned(),
            Value::String(format!("reached {MAX_SHAPE_ENTRIES}-entry budget")),
        );
    }
    shape
}

pub fn render_shape(shape: Option<&Value>) -> String {
    let Some(map) = shape.and_then(Value::as_object) else {
        return "(body unavailable)".to_owned();
    };
    if map.is_empty() {
        return "(body unavailable)".to_owned();
    }
    map.iter()
        .take(18)
        .map(|(k, v)| format!("{k}={}", val_to_str(Some(v))))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn endpoint_key(row: &Map<String, Value>) -> String {
    let op = val_to_str(row.get("operationName"));
    let op_trimmed = op.trim();
    if !op_trimmed.is_empty() {
        return format!("GraphQL:{}", char_slice(op_trimmed, 120));
    }
    let method_raw = val_to_str(row.get("method"));
    let method = if method_raw.is_empty() {
        "GET".to_owned()
    } else {
        char_slice(&method_raw.to_ascii_uppercase(), 12).to_owned()
    };
    let url = val_to_str(row.get("url"));
    let endpoint = match PyUrlSplit::parse(&url) {
        Ok(parts) => {
            let host = parts.hostname().unwrap_or_default();
            let path = if parts.path.is_empty() {
                "/"
            } else {
                parts.path.as_str()
            };
            format!("{host}{path}")
        }
        Err(_) => url.split('?').next().unwrap_or(&url).to_owned(),
    };
    format!("{method} {}", char_slice(&endpoint, 300))
}

pub fn score_reasons(
    row: &Map<String, Value>,
    body: &Value,
    score: f64,
    counts: (i64, i64, bool),
) -> Vec<String> {
    let mut reasons = Vec::new();
    let status = response_status(row);
    let content_type = response_content_type(row).to_ascii_lowercase();
    if (200..300).contains(&status) {
        reasons.push("successful response".to_owned());
    } else if status == 401 || status == 403 {
        reasons.push("authentication required".to_owned());
    }
    if content_type.contains("json") || body.is_object() || body.is_array() {
        reasons.push("JSON-shaped response".to_owned());
    }
    if NOISE_URL_RE.is_match(&val_to_str(row.get("url"))) {
        reasons.push("telemetry-like URL".to_owned());
    }
    if body.is_object() || body.is_array() {
        let (business, tracking, has_array) = counts;
        if business > 0 {
            reasons.push(format!("{business} business-like keys"));
        }
        if has_array {
            reasons.push("non-empty list data".to_owned());
        }
        if tracking > 0 && business == 0 {
            reasons.push("tracking-shaped fields without business keys".to_owned());
        }
    }
    if reasons.is_empty() {
        reasons.push(format!("body score {score:.1}"));
    }
    reasons.truncate(5);
    reasons
}

/// First non-empty scalar string/number value among `keys` (case-insensitive fallback).
pub fn first_scalar(record: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(v) = record.get(*key) {
            if let Some(s) = scalar_nonempty(v) {
                return s;
            }
        }
    }
    for key in keys {
        let lower = key.to_ascii_lowercase();
        for (rk, rv) in record {
            if rk.to_ascii_lowercase() == lower {
                if let Some(s) = scalar_nonempty(rv) {
                    return s;
                }
            }
        }
    }
    String::new()
}

fn scalar_nonempty(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_owned())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b {
            "True".to_owned()
        } else {
            "False".to_owned()
        }),
        _ => None,
    }
}

pub fn merge_page_and_network(page_text: &str, network_text: &str, max_chars: usize) -> String {
    let budget = max_chars.min(80_000);
    if budget == 0 {
        return String::new();
    }
    let page = page_text.trim();
    let network = network_text.trim();
    if network.is_empty() {
        return char_slice(page, budget).to_owned();
    }
    if page.is_empty() {
        return char_slice(network, budget).to_owned();
    }
    let separator = "\n\n---\n\n";
    let sep_len = char_len(separator);
    let (first_raw, second_raw) = if char_len(page) < SPARSE_PAGE_CHARS {
        (network.to_owned(), format!("Rendered page text:\n{page}"))
    } else {
        (page.to_owned(), network.to_owned())
    };
    let second_cap = char_len(&second_raw).min(budget / 2);
    let first_budget = budget.saturating_sub(sep_len).saturating_sub(second_cap);
    let first = truncate_text(&first_raw, first_budget);
    let first_len = char_len(&first);
    let remaining = budget.saturating_sub(first_len).saturating_sub(sep_len);
    let second = truncate_text(&second_raw, remaining);
    if first.is_empty() {
        return truncate_text(&second, budget);
    }
    if second.is_empty() || first_len + sep_len > budget {
        return truncate_text(&first, budget);
    }
    truncate_text(&format!("{first}{separator}{second}"), budget)
}

pub fn response_url_scheme_ok(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    let Ok(parts) = PyUrlSplit::parse(url) else {
        return false;
    };
    matches!(parts.scheme.as_str(), "http" | "https" | "ws" | "wss")
        && parts.hostname().is_some()
        && parts.username().is_none()
        && parts.password().is_none()
}

pub fn inventory_network_evidence(
    payload: &Value,
    max_entries: i64,
    accepted_items: &[Value],
    allowed_map: &HashMap<String, bool>,
) -> Value {
    let entry_limit = max_entries.clamp(1, 20) as usize;
    let mut grouped: HashMap<String, Map<String, Value>> = HashMap::new();
    for item in accepted_items {
        let Some(arr) = item.as_array() else { continue };
        if arr.len() < 2 {
            continue;
        }
        let Some(row) = arr[0].as_object() else {
            continue;
        };
        let body = &arr[1];
        let url = val_to_str(row.get("url"));
        if !allowed_map.get(&url).copied().unwrap_or(false) {
            continue;
        }
        let status = response_status(row);
        let counts = if arr.len() >= 3 {
            if let Some(c) = arr[2].as_array() {
                if c.len() == 3 {
                    (
                        c[0].as_i64().unwrap_or(0),
                        c[1].as_i64().unwrap_or(0),
                        c[2].as_bool().unwrap_or(false),
                    )
                } else {
                    shape_counts(body)
                }
            } else {
                shape_counts(body)
            }
        } else if body.is_object() || body.is_array() {
            shape_counts(body)
        } else {
            (0, 0, false)
        };
        let score = score_response(row, body, counts);
        let blocked = status == 401 || status == 403;
        if !blocked && (body.is_null() || score < 3.0) {
            continue;
        }
        let key = endpoint_key(row);
        let verdict = if blocked {
            "blocked"
        } else if score >= 7.0 {
            "likely_data"
        } else {
            "maybe_data"
        };
        let real_data_score = (((score + 1.0) / 12.0).clamp(0.0, 1.0) * 100.0).round() / 100.0;
        let ct_full = response_content_type(row);
        let ct_short = char_slice(ct_full.split(';').next().unwrap_or(""), 80).to_owned();
        let method_raw = val_to_str(row.get("method"));
        let method = if method_raw.is_empty() {
            "GET".to_owned()
        } else {
            char_slice(&method_raw.to_ascii_uppercase(), 12).to_owned()
        };
        let body_truncated = row
            .get("bodyTruncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || row
                .get("responseBodyTruncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let shape = if body.is_null() {
            Map::new()
        } else {
            infer_shape(body)
        };
        let mut candidate = Map::new();
        candidate.insert("key".into(), Value::String(key.clone()));
        candidate.insert("method".into(), Value::String(method));
        candidate.insert("url".into(), Value::String(redact_url_str(&url)));
        candidate.insert("status".into(), Value::Number(status.into()));
        candidate.insert("content_type".into(), Value::String(ct_short));
        candidate.insert("real_data_score".into(), json!(real_data_score));
        candidate.insert("verdict".into(), Value::String(verdict.to_owned()));
        candidate.insert(
            "reasons".into(),
            json!(score_reasons(row, body, score, counts)),
        );
        candidate.insert("shape".into(), Value::Object(shape));
        candidate.insert("observations".into(), Value::Number(1.into()));
        candidate.insert("body_truncated".into(), Value::Bool(body_truncated));

        if let Some(prior) = grouped.get_mut(&key) {
            let obs = prior
                .get("observations")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                + 1;
            let prior_trunc = prior
                .get("body_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prior_score = prior
                .get("real_data_score")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if real_data_score > prior_score {
                candidate.insert("observations".into(), Value::Number(obs.into()));
                candidate.insert(
                    "body_truncated".into(),
                    Value::Bool(prior_trunc || body_truncated),
                );
                *prior = candidate;
            } else {
                prior.insert("observations".into(), Value::Number(obs.into()));
                prior.insert(
                    "body_truncated".into(),
                    Value::Bool(prior_trunc || body_truncated),
                );
            }
        } else {
            grouped.insert(key, candidate);
        }
    }

    let mut candidates: Vec<Map<String, Value>> = grouped.into_values().collect();
    candidates.sort_by(|a, b| {
        let ord = |m: &Map<String, Value>| match m.get("verdict").and_then(Value::as_str) {
            Some("likely_data") => 0,
            Some("maybe_data") => 1,
            Some("blocked") => 2,
            _ => 9,
        };
        let sa = a
            .get("real_data_score")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let sb = b
            .get("real_data_score")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let ka = a.get("key").and_then(Value::as_str).unwrap_or("");
        let kb = b.get("key").and_then(Value::as_str).unwrap_or("");
        ord(a)
            .cmp(&ord(b))
            .then_with(|| sb.total_cmp(&sa))
            .then_with(|| ka.cmp(kb))
    });
    candidates.truncate(entry_limit);

    let net_obj = payload
        .as_object()
        .and_then(|m| m.get("network"))
        .and_then(Value::as_object);
    let captured = network_rows(payload);
    let denied = captured
        .iter()
        .filter(|r| {
            !allowed_map
                .get(&val_to_str(r.get("url")))
                .copied()
                .unwrap_or(false)
        })
        .count();
    let get_int = |k: &str| {
        net_obj
            .and_then(|m| m.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let candidate_count = candidates.len();
    json!({
        "candidates": candidates.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "candidate_count": candidate_count,
        "denied_response_count": denied,
        "capture": {
            "body_capture": net_obj.and_then(|m| m.get("bodyCapture")).and_then(Value::as_bool).unwrap_or(false),
            "response_count": captured.len(),
            "dropped_entries": get_int("droppedEntries"),
            "dropped_bodies": get_int("droppedBodies"),
            "websocket_frames": get_int("webSocketFrameCount"),
            "priority_hint_count": get_int("priorityHintCount"),
            "priority_body_matches": get_int("priorityBodyMatches"),
            "priority_reserve_chars": get_int("priorityReserveChars"),
        }
    })
}

pub fn project_business_records(receipt: &Value, limit: Option<&Value>) -> Vec<Value> {
    let lim = match limit {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(30),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(30),
        _ => 30,
    }
    .clamp(1, 100) as usize;
    let Some(records) = receipt.get("records").and_then(Value::as_array) else {
        return Vec::new();
    };
    records
        .iter()
        .take(lim)
        .map(|r| {
            let fields = r
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let id = fields
                .get("id")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            json!({
                "id": id,
                "title": r.get("title").cloned().unwrap_or_else(|| Value::String(String::new())),
                "url": r.get("url").cloned().unwrap_or_else(|| Value::String(String::new())),
                "snippet": r.get("snippet").cloned().unwrap_or_else(|| Value::String(String::new())),
                "metadata": Value::Object(fields),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials_across_urls_headers_and_text_and_withholds_malformed_urls() {
        assert_eq!(
            redact_url_str("https://u:p@a.test/x?code=SEC&page=2;X-Amz-Signature=deadbeef&my_state=xyz#tok=1"),
            "https://a.test/x?code=[redacted]&page=2;X-Amz-Signature=[redacted]&my_state=[redacted]"
        );
        // Double-percent-encoded secret embedded inside a benign query parameter value is redacted.
        assert_eq!(
            redact_url_str("https://a.test/cb?next=https%253A%252F%252Fb.test%252F%253Faccess_token%253Dsecret123"),
            "https://a.test/cb?next=[redacted]"
        );
        // Control characters, invalid escapes, non-netloc `@`, invalid port, and non-string values are withheld.
        for bad in [
            "https://a.test/path\nHeader: evil",
            "https://a.test/path?q=%ZZ",
            "https://a.test:99999/path",
            "mailto:alice@example.test",
            "https:///missing-host",
        ] {
            assert_eq!(redact_url_str(bad), "[URL withheld]", "input={bad}");
        }
        assert_eq!(redact_url(Some(&json!(12345))), "[URL withheld]");
        assert_eq!(redact_url(None), "");

        assert_eq!(redact_text("Bearer abcdefgh1234"), "Bearer [redacted]");
        assert_eq!(
            redact_text("Authorization: secret_val, password=hunter2, ok=visible"),
            "Authorization: [redacted], password=[redacted], ok=visible"
        );
        let findings = secret_shape_findings("api_key=xyz Bearer 12345678");
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].0, "api_key");
        assert_eq!(findings[1].0, "bearer");
        assert!(findings[0].1 < findings[1].1);

        assert!(is_sensitive_key("X-Access-Token"));
        assert!(is_sensitive_key("Set-Cookie"));
        assert!(is_sensitive_key("jwt"));
        assert!(!is_sensitive_key("page_number"));
    }

    #[test]
    fn redact_json_enforces_sensitive_keys_depth_and_truncation_bounds() {
        let mut deep = json!({"leaf": "Bearer supersecret123"});
        for _ in 0..20 {
            deep = json!({"child": deep});
        }
        let redacted_deep = redact_json(&deep, 100);
        let mut cursor = &redacted_deep;
        for _ in 0..MAX_JSON_DEPTH {
            cursor = &cursor["child"];
        }
        assert_eq!(cursor, "[depth or node limit]");

        let payload = json!({
            "headers": {"Authorization": "Bearer abcdefgh123", "Accept": "application/json"},
            "body": "session_id=tok999 and plain text",
            "cookie": "sid=abc",
            "long": "x".repeat(50),
        });
        let clean = redact_json(&payload, 35);
        assert_eq!(clean["headers"]["Authorization"], "[redacted]");
        assert_eq!(clean["headers"]["Accept"], "application/json");
        assert_eq!(clean["cookie"], "[redacted]");
        assert_eq!(clean["body"], "session_id=[redacted] and plain text");
        assert_eq!(clean["long"].as_str().unwrap().len(), 35);

        let trunc = truncate_text(&"a".repeat(100), 40);
        assert!(trunc.ends_with("\n[…context truncated]"));
        assert_eq!(char_len(&trunc), 40);
        assert_eq!(truncate_text("abcdef", 4), "abcd");
        assert_eq!(character_budget(Some(&json!(999_999))), 80_000);
        assert_eq!(character_budget(Some(&json!(-5))), 0);
    }

    #[test]
    fn infer_shape_scoring_inventory_and_merge_behavior() {
        let shape = infer_shape(&json!({
            "items": [{"title": "x", "non ident": "y".repeat(90)}],
            "empty_obj": {},
        }));
        assert_eq!(shape["$.items"], "array(1)");
        assert_eq!(shape["$.items[0].title"], "string");
        assert_eq!(shape["$.items[0][\"non ident\"]"], "string(len=90)");
        assert_eq!(shape["$.empty_obj"], "object(empty)");

        let rendered = render_shape(Some(&Value::Object(shape)));
        assert!(rendered.contains("$.items=array(1)"));
        assert!(rendered.contains("$.items[0].title=string"));
        assert_eq!(render_shape(None), "(body unavailable)");

        // Exceeding MAX_SHAPE_ENTRIES appends the truncation marker.
        let mut wide = Map::new();
        for i in 0..20 {
            wide.insert(format!("k{i}"), json!({"a": 1, "b": 2, "c": 3}));
        }
        let bounded_shape = infer_shape(&Value::Object(wide));
        assert_eq!(
            bounded_shape["(truncated)"],
            format!("reached {MAX_SHAPE_ENTRIES}-entry budget")
        );

        // Inventory groups repeated observations, keeps best score, ORs truncation, sorts verdicts, redacts URLs.
        let data_row_low = json!({
            "method": "get",
            "url": "https://api.example.test/v1/items?token=SECRET123&page=1",
            "status": 200,
            "contentType": "application/json; charset=utf-8",
            "bodyTruncated": true,
        });
        let data_row_high = json!({
            "method": "GET",
            "url": "https://api.example.test/v1/items?token=SECRET456&page=2",
            "status": 200,
            "contentType": "application/json",
        });
        let blocked_row = json!({
            "method": "POST",
            "url": "https://api.example.test/v1/private",
            "status": 401,
            "contentType": "application/json",
            "operationName": "GetSecret",
        });
        let denied_row = json!({
            "method": "GET",
            "url": "https://blocked.test/v1/data",
            "status": 200,
            "contentType": "application/json",
        });
        let telemetry_row = json!({
            "method": "POST",
            "url": "https://api.example.test/analytics/collect",
            "status": 200,
            "contentType": "application/json",
        });

        let payload = json!({
            "network": {
                "bodyCapture": true,
                "droppedEntries": 2,
                "responses": [data_row_low, data_row_high, blocked_row, denied_row, telemetry_row],
            }
        });
        let mut allowed = HashMap::new();
        allowed.insert(
            "https://api.example.test/v1/items?token=SECRET123&page=1".into(),
            true,
        );
        allowed.insert(
            "https://api.example.test/v1/items?token=SECRET456&page=2".into(),
            true,
        );
        allowed.insert("https://api.example.test/v1/private".into(), true);
        allowed.insert("https://api.example.test/analytics/collect".into(), true);
        allowed.insert("https://blocked.test/v1/data".into(), false);

        let accepted_items = vec![
            json!([data_row_low, {"title": "one"}]),
            json!([data_row_high, {"items": [{"id": 1, "title": "A", "price": 10, "url": "/a"}]}]),
            json!([blocked_row, null]),
            json!([denied_row, {"items": [{"title": "Denied"}]}]),
            json!([telemetry_row, {"event": "click", "traceId": "1"}]),
        ];
        let inv = inventory_network_evidence(&payload, 10, &accepted_items, &allowed);
        assert_eq!(inv["denied_response_count"], 1);
        assert_eq!(inv["capture"]["body_capture"], true);
        assert_eq!(inv["capture"]["dropped_entries"], 2);
        let cands = inv["candidates"].as_array().unwrap();
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0]["verdict"], "likely_data");
        assert_eq!(cands[0]["observations"], 2);
        assert_eq!(cands[0]["body_truncated"], true);
        assert_eq!(
            cands[0]["url"],
            "https://api.example.test/v1/items?token=[redacted]&page=2"
        );
        assert_eq!(cands[1]["verdict"], "blocked");
        assert_eq!(cands[1]["key"], "GraphQL:GetSecret");

        // Sparse page puts network first; rich page puts page first.
        let sparse_merged = merge_page_and_network("Short title", "API payload data", 500);
        assert!(sparse_merged
            .starts_with("API payload data\n\n---\n\nRendered page text:\nShort title"));
        let rich_page = "P".repeat(SPARSE_PAGE_CHARS + 20);
        let rich_merged = merge_page_and_network(&rich_page, "API payload", 1000);
        assert!(rich_merged.starts_with(&rich_page));

        assert!(response_url_scheme_ok("wss://stream.example.test/live"));
        assert!(!response_url_scheme_ok("https://u:p@example.test/live"));
        assert!(!response_url_scheme_ok("file:///etc/hosts"));

        let projected = project_business_records(
            &json!({"records": [{
                "id": "r1",
                "title": "Hello",
                "fields": {"id": "r1", "score": 9}
            }]}),
            None,
        );
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0]["id"], "r1");
        assert_eq!(projected[0]["metadata"]["score"], 9);
    }
}
