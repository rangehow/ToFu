//! Pure-Rust ports for Cluster C:
//! `packages/tofu-front-rs/host/src/auth.rs`, `packages/tofu-core-utils/src/network_auth`, `packages/tofu-front-rs/host/src/routes/auth_sources.rs`,
//! `packages/tofu-core-utils/src`, `packages/tofu-core-utils/src/network_auth`, `packages/tofu-core-utils/src`, `packages/tofu-front-rs/host/src/routes/billing.rs`.

#![forbid(unsafe_code)]

pub mod mihomo_healer;
pub mod proxy_control;
pub mod route_health;
pub mod route_service;
pub mod route_specs;
pub mod sync_http;

use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use url::Url;

use crate::cost_engine::py_round;
use crate::error::{CoreError, CoreResult};
use crate::pycompat::{py_json_dumps, py_repr, py_str, py_strip, py_truthy, strict_int};

type HmacSha256 = Hmac<Sha256>;

fn url_quote_strict(s: &str) -> String {
    const SAFE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'_')
        .remove(b'.')
        .remove(b'-')
        .remove(b'~');
    utf8_percent_encode(s, SAFE).to_string()
}

// ============================================================================
// 1. packages/tofu-front-rs/host/src/auth.rs
// ============================================================================

pub const MAX_SKEW_SECONDS: f64 = 60.0;

const PRINCIPAL_FIELDS: &[&str] = &[
    "account_user_id",
    "key_id",
    "name",
    "owner_user_id",
    "rate_limit_rpm",
    "rate_limit_tpd",
    "scopes",
    "tenant_id",
    "via_open_mode",
];

pub fn is_loopback_peer(addr: &Value) -> bool {
    let text = match addr {
        Value::Array(items) => items
            .first()
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default(),
        v if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let trimmed = py_strip(&text);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "<local>" {
        return true;
    }
    let bare = trimmed.split('%').next().unwrap_or("");
    let Ok(ip) = bare.parse::<IpAddr>() else {
        return false;
    };
    tofu_contracts::net::is_loopback_or_mapped(ip)
}

pub fn hmac_sign_hex(secret: &str, message: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn sign_peer(secret: &str, peer: &str, timestamp: i64) -> String {
    hmac_sign_hex(secret, &format!("{peer}|{timestamp}"))
}

pub fn sign_principal(secret: &str, encoded_principal: &str, timestamp: i64) -> String {
    hmac_sign_hex(
        secret,
        &format!("principal|{encoded_principal}|{timestamp}"),
    )
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn is_ascii_int(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let start = if bytes[0] == b'-' { 1 } else { 0 };
    start < bytes.len() && bytes[start..].iter().all(|b| b.is_ascii_digit())
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_base64url(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn claimed_peer(
    peer_vals: &[String],
    ts_vals: &[String],
    proof_vals: &[String],
    secret: &str,
    now: f64,
) -> Option<String> {
    if secret.is_empty() || peer_vals.len() != 1 || ts_vals.len() != 1 || proof_vals.len() != 1 {
        return None;
    }
    let peer = py_strip(&peer_vals[0]);
    let ts_text = py_strip(&ts_vals[0]);
    let proof = py_strip(&proof_vals[0]);
    if peer.is_empty() || ts_text.is_empty() || proof.is_empty() || !is_ascii_int(ts_text) {
        return None;
    }
    let timestamp: i64 = ts_text.parse().ok()?;
    if (now - timestamp as f64).abs() > MAX_SKEW_SECONDS {
        return None;
    }
    let expected = sign_peer(secret, peer, timestamp);
    if !ct_eq_str(&expected, proof) {
        return None;
    }
    Some(peer.to_owned())
}

pub fn canonical_principal_json(payload: &Map<String, Value>) -> String {
    let mut scopes: Vec<String> = payload
        .get("scopes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    scopes.sort();
    let doc = json!({
        "account_user_id": payload.get("account_user_id").cloned().unwrap_or_else(|| json!("")),
        "key_id": payload.get("key_id").cloned().unwrap_or_else(|| json!("")),
        "name": payload.get("name").cloned().unwrap_or_else(|| json!("")),
        "owner_user_id": payload.get("owner_user_id").cloned().unwrap_or(Value::Null),
        "rate_limit_rpm": payload.get("rate_limit_rpm").and_then(Value::as_i64).unwrap_or(0),
        "rate_limit_tpd": payload.get("rate_limit_tpd").and_then(Value::as_i64).unwrap_or(0),
        "scopes": scopes,
        "tenant_id": payload.get("tenant_id").cloned().unwrap_or(Value::Null),
        "via_open_mode": payload.get("via_open_mode").and_then(Value::as_bool).unwrap_or(false),
    });
    py_json_dumps(&doc, true, false, true)
}

pub fn encode_principal(payload: &Map<String, Value>) -> String {
    let raw = canonical_principal_json(payload);
    URL_SAFE_NO_PAD.encode(raw.as_bytes())
}

pub fn verify_principal_claim(
    encoded_vals: &[String],
    ts_vals: &[String],
    proof_vals: &[String],
    secret: &str,
    now: f64,
    allowed_scopes: &[String],
) -> CoreResult<Option<Map<String, Value>>> {
    if encoded_vals.is_empty() && ts_vals.is_empty() && proof_vals.is_empty() {
        return Ok(None);
    }
    if secret.is_empty() {
        return Err(CoreError::value("proxy secret is not configured"));
    }
    if encoded_vals.len() > 1 || ts_vals.len() > 1 || proof_vals.len() > 1 {
        return Err(CoreError::value("duplicate principal claim header"));
    }
    let encoded = encoded_vals.first().map(|s| py_strip(s)).unwrap_or("");
    let ts_text = ts_vals.first().map(|s| py_strip(s)).unwrap_or("");
    let proof = proof_vals.first().map(|s| py_strip(s)).unwrap_or("");
    if encoded.is_empty() || ts_text.is_empty() || proof.is_empty() {
        return Err(CoreError::value("incomplete principal claim headers"));
    }
    if !is_ascii_int(ts_text) {
        return Err(CoreError::value(
            "principal claim timestamp is not an integer",
        ));
    }
    let timestamp: i64 = ts_text
        .parse()
        .map_err(|_| CoreError::value("principal claim timestamp is not an integer"))?;
    if !is_hex64(proof) {
        return Err(CoreError::value("principal claim proof is malformed"));
    }
    let expected = sign_principal(secret, encoded, timestamp);
    if !ct_eq_str(&expected, proof) {
        return Err(CoreError::value("principal claim signature mismatch"));
    }
    if (now - timestamp as f64).abs() > MAX_SKEW_SECONDS {
        return Err(CoreError::value(
            "principal claim timestamp outside skew window",
        ));
    }
    if !is_base64url(encoded) || encoded.len() % 4 == 1 {
        return Err(CoreError::value("malformed principal base64url encoding"));
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| CoreError::value("invalid principal base64url bytes"))?;
    if URL_SAFE_NO_PAD.encode(&raw) != encoded {
        return Err(CoreError::value(
            "non-canonical principal base64url encoding",
        ));
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| CoreError::value("invalid principal JSON payload"))?;
    let document: Value = serde_json::from_str(text)
        .map_err(|_| CoreError::value("invalid principal JSON payload"))?;
    let Some(doc) = document.as_object() else {
        return Err(CoreError::value(
            "principal payload fields do not match schema",
        ));
    };
    if doc.len() != PRINCIPAL_FIELDS.len() || !PRINCIPAL_FIELDS.iter().all(|k| doc.contains_key(*k))
    {
        return Err(CoreError::value(
            "principal payload fields do not match schema",
        ));
    }
    if !doc["key_id"].is_string() || !doc["name"].is_string() || !doc["account_user_id"].is_string()
    {
        return Err(CoreError::value("principal text field has invalid type"));
    }
    if !doc["tenant_id"].is_null() && !doc["tenant_id"].is_string() {
        return Err(CoreError::value("principal tenant_id has invalid type"));
    }
    if !doc["owner_user_id"].is_null() {
        let Some(oid) = strict_int(&doc["owner_user_id"]) else {
            return Err(CoreError::value(
                "principal owner_user_id must be a positive integer or null",
            ));
        };
        if oid <= 0 {
            return Err(CoreError::value(
                "principal owner_user_id must be a positive integer or null",
            ));
        }
    }
    if strict_int(&doc["rate_limit_rpm"]).is_none_or(|n| n < 0) {
        return Err(CoreError::value(
            "principal rate_limit_rpm must be a non-negative integer",
        ));
    }
    if strict_int(&doc["rate_limit_tpd"]).is_none_or(|n| n < 0) {
        return Err(CoreError::value(
            "principal rate_limit_tpd must be a non-negative integer",
        ));
    }
    if !doc["via_open_mode"].is_boolean() {
        return Err(CoreError::value(
            "principal via_open_mode must be a boolean",
        ));
    }
    let Some(scopes) = doc["scopes"].as_array() else {
        return Err(CoreError::value("principal scopes must be a list"));
    };
    let allowed: HashSet<&str> = allowed_scopes.iter().map(String::as_str).collect();
    let mut validated_scopes: Vec<String> = Vec::new();
    let mut seen_scopes: HashSet<String> = HashSet::new();
    for s in scopes {
        let Some(sv) = s.as_str() else {
            return Err(CoreError::value("principal scope is invalid or unknown"));
        };
        if sv != py_strip(sv) || !allowed.contains(sv) {
            return Err(CoreError::value("principal scope is invalid or unknown"));
        }
        if seen_scopes.insert(sv.to_owned()) {
            validated_scopes.push(sv.to_owned());
        }
    }
    validated_scopes.sort();
    let mut out = doc.clone();
    out.insert(
        "scopes".into(),
        Value::Array(validated_scopes.into_iter().map(Value::String).collect()),
    );
    Ok(Some(out))
}

// ============================================================================
// 2. packages/tofu-core-utils/src/network_auth
// ============================================================================

fn extract_netloc_like(raw: &str) -> String {
    if raw.contains("://") {
        if let Ok(u) = Url::parse(raw) {
            if let Some(host) = u.host_str() {
                return match u.port() {
                    Some(p) => format!("{host}:{p}"),
                    None => host.to_owned(),
                };
            }
            return String::new();
        }
        // Fallback matching urlparse(raw).netloc
        let after = raw.split_once("://").map(|x| x.1).unwrap_or("");
        return after
            .split(&['/', '?', '#'][..])
            .next()
            .unwrap_or("")
            .to_owned();
    }
    raw.to_owned()
}

pub fn normalize_private_host(value: &Value) -> CoreResult<String> {
    let raw_str = if py_truthy(value) {
        py_str(value)
    } else {
        String::new()
    };
    let mut raw = py_strip(&raw_str).to_owned();
    if raw.is_empty() {
        return Err(CoreError::value("host is required"));
    }
    if raw.contains("://") {
        raw = extract_netloc_like(&raw);
    }
    let first_seg = raw.split('/').next().unwrap_or("");
    let after_at = first_seg.rsplit('@').next().unwrap_or("");
    let trimmed = py_strip(after_at);
    let host_part = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or("")
    };
    let final_host = py_strip(host_part).trim_end_matches('.').to_lowercase();
    if final_host.is_empty() {
        return Err(CoreError::value("host is required"));
    }
    if final_host.parse::<IpAddr>().is_ok() {
        return Err(CoreError::value(
            "bare IP addresses are not accepted — allowlist the HOSTNAME instead. Internal load balancers rotate their address between lookups, so an IP entry silently stops matching.",
        ));
    }
    if !final_host.contains('.') && final_host != "localhost" {
        return Err(CoreError::value(format!(
            "{} is not a qualified hostname (expected e.g. host.example.com)",
            py_repr(&Value::String(final_host))
        )));
    }
    Ok(final_host)
}

pub fn sanitize_private_hosts_store(store: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    let Some(hosts) = store
        .as_object()
        .and_then(|m| m.get("hosts"))
        .and_then(Value::as_array)
    else {
        return rows;
    };
    for r in hosts {
        let Some(rm) = r.as_object() else {
            continue;
        };
        let Some(raw_h) = rm.get("host").filter(|v| py_truthy(v)) else {
            continue;
        };
        let Ok(host) = normalize_private_host(raw_h) else {
            continue;
        };
        let label_raw = rm
            .get("label")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| host.clone());
        let label: String = label_raw.chars().take(80).collect();
        let enabled = rm.get("enabled").map(py_truthy).unwrap_or(true);
        let updated_at = rm.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
        rows.push(json!({
            "host": host,
            "label": label,
            "enabled": enabled,
            "updated_at": updated_at,
        }));
    }
    rows
}

// ============================================================================
// 3. packages/tofu-front-rs/host/src/routes/auth_sources.rs
// ============================================================================

const VALID_AUTH_STRATEGIES: &[&str] = &["browser_first", "cookies_replay", "public"];
const VALID_AUTH_IMPORTANCE: &[&str] = &["required", "recommended", "optional"];

pub fn normalize_domain(value: &Value) -> String {
    let raw_str = if py_truthy(value) {
        py_str(value)
    } else {
        String::new()
    };
    if raw_str.is_empty() {
        return String::new();
    }
    let mut raw = py_strip(&raw_str).to_lowercase();
    if raw.contains("://") {
        let nl = extract_netloc_like(&raw);
        if !nl.is_empty() {
            raw = nl;
        }
    }
    let seg = raw.split('/').next().unwrap_or("");
    let after_at = seg.rsplit('@').next().unwrap_or("");
    let host = py_strip(after_at.split(':').next().unwrap_or(""));
    host.strip_prefix("www.").unwrap_or(host).to_owned()
}

pub fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

pub fn cookies_from_fields(fields: &Value, domain: &str) -> Vec<Value> {
    let Some(fm) = fields.as_object() else {
        return Vec::new();
    };
    let dom = normalize_domain(&Value::String(domain.to_owned()));
    let mut out = Vec::new();
    for (raw_name, raw) in fm {
        let name = py_strip(raw_name);
        if name.is_empty() {
            continue;
        }
        let (value, c_dom, c_path, secure) = if let Some(rm) = raw.as_object() {
            let val = match rm.get("value") {
                Some(v) if !v.is_null() => py_strip(&py_str(v)).to_owned(),
                _ => String::new(),
            };
            let cd_raw = rm
                .get("domain")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let cd = py_strip(&cd_raw).to_lowercase();
            let c_dom = if cd.is_empty() { dom.clone() } else { cd };
            let cp_raw = rm
                .get("path")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let cp = py_strip(&cp_raw);
            let c_path = if cp.is_empty() {
                "/".to_owned()
            } else {
                cp.to_owned()
            };
            let sec = rm.get("secure").filter(|v| !v.is_null()).map(py_truthy);
            (val, c_dom, c_path, sec)
        } else {
            let val = if raw.is_null() {
                String::new()
            } else {
                py_strip(&py_str(raw)).to_owned()
            };
            (val, dom.clone(), "/".to_owned(), None)
        };
        if value.is_empty() {
            continue;
        }
        let mut entry = Map::new();
        entry.insert("name".into(), Value::String(name.to_owned()));
        entry.insert("value".into(), Value::String(value));
        entry.insert("domain".into(), Value::String(c_dom));
        entry.insert("path".into(), Value::String(c_path));
        if let Some(s) = secure {
            entry.insert("secure".into(), Value::Bool(s));
        }
        out.push(Value::Object(entry));
    }
    out
}

pub fn parse_cookie_header(raw: &str, domain: &str) -> Vec<Value> {
    let trimmed = py_strip(raw);
    if trimmed.is_empty() {
        return Vec::new();
    }
    let dom = normalize_domain(&Value::String(domain.to_owned()));
    let text = if trimmed.to_lowercase().starts_with("cookie:") {
        py_strip(trimmed.split_once(':').map(|x| x.1).unwrap_or(""))
    } else {
        trimmed
    };
    let mut out = Vec::new();
    for pair in text.split(';') {
        let p = py_strip(pair);
        let Some((n, v)) = p.split_once('=') else {
            continue;
        };
        let name = py_strip(n);
        let value = py_strip(v);
        if name.is_empty() {
            continue;
        }
        out.push(json!({
            "name": name,
            "value": value,
            "domain": dom,
            "path": "/",
        }));
    }
    out
}

pub fn cookies_from_storage_state(state: &Value, domain: Option<&str>) -> Vec<Value> {
    let Some(cookies) = state
        .as_object()
        .and_then(|m| m.get("cookies"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let dom = domain
        .filter(|s| !s.is_empty())
        .map(|s| normalize_domain(&Value::String(s.to_owned())))
        .unwrap_or_default();
    let mut out = Vec::new();
    for c in cookies {
        let Some(cm) = c.as_object() else {
            continue;
        };
        if !cm.get("name").is_some_and(py_truthy) {
            continue;
        }
        if !dom.is_empty() {
            let cdom = cm
                .get("domain")
                .map(py_str)
                .unwrap_or_default()
                .trim_start_matches('.')
                .to_lowercase();
            let ok = cdom == dom
                || cdom.ends_with(&format!(".{dom}"))
                || dom.ends_with(&format!(".{cdom}"));
            if !ok {
                continue;
            }
        }
        out.push(c.clone());
    }
    out
}

pub fn missing_required_fields(cookies: &Value, fields: &Value) -> Vec<String> {
    let mut present: HashSet<String> = HashSet::new();
    if let Some(arr) = cookies.as_array() {
        for c in arr {
            if let Some(cm) = c.as_object() {
                let val = cm.get("value").map(py_str).unwrap_or_default();
                if !py_strip(&val).is_empty() {
                    let name = cm.get("name").map(py_str).unwrap_or_default();
                    present.insert(py_strip(&name).to_owned());
                }
            }
        }
    }
    let mut missing = Vec::new();
    if let Some(farr) = fields.as_array() {
        for f in farr {
            if let Some(fm) = f.as_object() {
                if fm.get("importance").and_then(Value::as_str) == Some("required") {
                    if let Some(name) = fm.get("name").and_then(Value::as_str) {
                        if !present.contains(name) {
                            missing.push(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    missing
}

pub fn validate_auth_source_fields(
    access_strategy: Option<&str>,
    fields: Option<&Value>,
) -> CoreResult<Option<Vec<Value>>> {
    if let Some(strat) = access_strategy {
        if !VALID_AUTH_STRATEGIES.contains(&strat) {
            return Err(CoreError::value(
                "access_strategy must be one of ('browser_first', 'cookies_replay', 'public')",
            ));
        }
    }
    let Some(fval) = fields else {
        return Ok(None);
    };
    let Some(arr) = fval.as_array() else {
        return Err(CoreError::value("fields must be a list of declarations"));
    };
    let mut normalized = Vec::with_capacity(arr.len());
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr {
        let Some(fm) = item.as_object() else {
            return Err(CoreError::value("each cookie field must be an object"));
        };
        let name_raw = fm
            .get("name")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let name = py_strip(&name_raw).to_owned();
        let imp_raw = fm
            .get("importance")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let importance = py_strip(&imp_raw).to_owned();
        if name.is_empty() || name.chars().count() > 128 {
            return Err(CoreError::value(
                "cookie field name is required (max 128 chars)",
            ));
        }
        if !VALID_AUTH_IMPORTANCE.contains(&importance.as_str()) {
            return Err(CoreError::value(format!(
                "cookie field {}: importance must be one of ('required', 'recommended', 'optional')",
                py_repr(&Value::String(name))
            )));
        }
        if !seen.insert(name.clone()) {
            return Err(CoreError::value(format!(
                "duplicate cookie field: {}",
                py_repr(&Value::String(name))
            )));
        }
        normalized.push(json!({"name": name, "importance": importance}));
    }
    Ok(Some(normalized))
}

pub fn redact_auth_source_row(
    row: &Map<String, Value>,
    spec: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = row.clone();
    let cookie_count = out
        .get("cookies")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    out.insert("cookie_count".into(), Value::from(cookie_count));
    out.insert("has_cookies".into(), Value::Bool(cookie_count > 0));
    out.shift_remove("cookies");
    if !out.get("access_strategy").is_some_and(py_truthy) {
        let strat = spec
            .get("access_strategy")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String("browser_first".into()));
        out.insert("access_strategy".into(), strat);
    }
    out.insert("knowledge".into(), json!({"pinned": false}));
    let proxy = out
        .get("proxy")
        .filter(|v| py_truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    out.insert("has_proxy".into(), Value::Bool(!proxy.is_empty()));
    let proxy_hint = if proxy.is_empty() {
        String::new()
    } else {
        Url::parse(&proxy)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_matches(&['[', ']'][..]).to_owned())
            })
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "(set)".to_owned())
    };
    out.insert("proxy_hint".into(), Value::String(proxy_hint));
    out.shift_remove("proxy");
    out.insert(
        "login_url".into(),
        spec.get("login_url")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    out.insert(
        "fields".into(),
        spec.get("fields")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| json!([])),
    );
    out.insert(
        "risk_note_key".into(),
        spec.get("risk_note_key")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    out
}

pub fn with_spec_auth_source_row(
    row: &Map<String, Value>,
    spec: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = row.clone();
    if !out.contains_key("aliases") {
        out.insert(
            "aliases".into(),
            spec.get("aliases")
                .and_then(Value::as_array)
                .cloned()
                .map(Value::Array)
                .unwrap_or_else(|| json!([])),
        );
    }
    if !out.get("access_strategy").is_some_and(py_truthy) {
        let strat = spec
            .get("access_strategy")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String("browser_first".into()));
        out.insert("access_strategy".into(), strat);
    }
    if !out.get("login_url").is_some_and(py_truthy) {
        out.insert(
            "login_url".into(),
            spec.get("login_url")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
    }
    if !out.get("fields").is_some_and(py_truthy) {
        out.insert(
            "fields".into(),
            spec.get("fields")
                .and_then(Value::as_array)
                .cloned()
                .map(Value::Array)
                .unwrap_or_else(|| json!([])),
        );
    }
    if !out.get("risk_note_key").is_some_and(py_truthy) {
        out.insert(
            "risk_note_key".into(),
            spec.get("risk_note_key")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
    }
    out
}

// ============================================================================
// 4. packages/tofu-core-utils/src
// ============================================================================

const NETPATH_FAIL_THRESHOLD: i64 = 2;
const NETPATH_LAT_MARGIN: f64 = 0.75;
const NETPATH_MIN_SAMPLES: i64 = 2;
const NETPATH_EWMA_ALPHA: f64 = 0.3;
const NETPATH_MAX_LAT_MS: f64 = 30_000.0;
const NETPATH_MIN_PROBE_INTERVAL: f64 = 30.0;
const NETPATH_HARD_MAX_PROBE_INTERVAL: f64 = 6.0 * 3600.0;
const NETPATH_MAX_PROBE_FAILURES: i64 = 16;

pub fn netpath_bounded_probe_interval(value: &Value, default: f64) -> f64 {
    let parsed = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let seconds = match parsed {
        Some(f) if f.is_finite() && f > 0.0 => f,
        _ => default,
    };
    seconds.clamp(NETPATH_MIN_PROBE_INTERVAL, NETPATH_HARD_MAX_PROBE_INTERVAL)
}

pub fn netpath_is_ip_literal(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
}

pub fn netpath_is_exempt_host(host: &str) -> bool {
    let h = host.to_lowercase();
    h == "localhost" || h == "localhost.localdomain" || netpath_is_ip_literal(&h)
}

fn netpath_new_path() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ewma_ms".into(), Value::Null);
    m.insert("samples".into(), Value::from(0));
    m.insert("fails".into(), Value::from(0));
    m.insert("last_ok".into(), json!(0.0));
    m.insert("last_fail".into(), json!(0.0));
    m.insert("last_probe".into(), json!(0.0));
    m.insert("probe_failures".into(), Value::from(0));
    m.insert("next_probe".into(), json!(0.0));
    m
}

fn np_is_bad(p: &Map<String, Value>) -> bool {
    p.get("fails").and_then(Value::as_i64).unwrap_or(0) >= NETPATH_FAIL_THRESHOLD
}

fn np_fmt_path(p: &Map<String, Value>) -> String {
    let ewma = p.get("ewma_ms").and_then(Value::as_f64);
    let fails = p.get("fails").and_then(Value::as_i64).unwrap_or(0);
    if ewma.is_none() && fails == 0 {
        return "unmeasured".to_owned();
    }
    let lat = match ewma {
        Some(v) => format!("{:.0}ms", v),
        None => "?".to_owned(),
    };
    format!("{lat}{}", if np_is_bad(p) { " BAD" } else { "" })
}

pub fn netpath_reevaluate(
    st: &mut Map<String, Value>,
    have_proxy: bool,
    now: f64,
) -> Option<(String, String, String, String)> {
    let paths = st.get("paths")?.as_object()?;
    let d = paths.get("direct")?.as_object()?;
    let p = paths.get("proxy")?.as_object()?;
    let cur = st
        .get("decision")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let d_bad = np_is_bad(d);
    let p_bad = np_is_bad(p);

    let new_dec = if d_bad && (!have_proxy || p_bad) {
        None
    } else if let Some(ref c) = cur {
        let c_bad = if c == "direct" { d_bad } else { p_bad };
        if c_bad {
            let other = if c == "direct" { "proxy" } else { "direct" };
            let other_bad = if other == "direct" { d_bad } else { p_bad };
            if other == "proxy" && !have_proxy {
                None
            } else if !other_bad {
                Some(other.to_owned())
            } else {
                None
            }
        } else {
            latency_contest(d, p, have_proxy, cur.as_deref())
        }
    } else {
        latency_contest(d, p, have_proxy, cur.as_deref())
    };

    if new_dec != cur {
        let prev_label = cur.unwrap_or_else(|| "default".to_owned());
        let next_label = new_dec.clone().unwrap_or_else(|| "default".to_owned());
        let d_fmt = np_fmt_path(d);
        let p_fmt = np_fmt_path(p);
        st.insert(
            "decision".into(),
            new_dec.map(Value::String).unwrap_or(Value::Null),
        );
        st.insert("decision_since".into(), json!(now));
        return Some((prev_label, next_label, d_fmt, p_fmt));
    }
    None
}

fn latency_contest(
    d: &Map<String, Value>,
    p: &Map<String, Value>,
    have_proxy: bool,
    cur: Option<&str>,
) -> Option<String> {
    let mut candidates: Vec<(&str, f64, i64)> = Vec::new();
    if let Some(d_lat) = d.get("ewma_ms").and_then(Value::as_f64) {
        if !np_is_bad(d) {
            candidates.push((
                "direct",
                d_lat,
                d.get("samples").and_then(Value::as_i64).unwrap_or(0),
            ));
        }
    }
    if have_proxy {
        if let Some(p_lat) = p.get("ewma_ms").and_then(Value::as_f64) {
            if !np_is_bad(p) {
                candidates.push((
                    "proxy",
                    p_lat,
                    p.get("samples").and_then(Value::as_i64).unwrap_or(0),
                ));
            }
        }
    }
    let Some(best) = candidates
        .iter()
        .copied()
        .min_by(|a, b| a.1.total_cmp(&b.1))
    else {
        return cur.map(ToOwned::to_owned);
    };
    match cur {
        None => Some(best.0.to_owned()),
        Some(c) if best.0 != c && best.2 >= NETPATH_MIN_SAMPLES => {
            let cur_lat = if c == "direct" {
                d.get("ewma_ms").and_then(Value::as_f64)
            } else {
                p.get("ewma_ms").and_then(Value::as_f64)
            };
            if cur_lat.is_none_or(|cl| best.1 < cl * NETPATH_LAT_MARGIN) {
                Some(best.0.to_owned())
            } else {
                Some(c.to_owned())
            }
        }
        Some(c) => Some(c.to_owned()),
    }
}

pub fn netpath_record_outcome(
    state: &Value,
    ok: bool,
    latency_ms: Option<f64>,
    path: Option<&str>,
    probe_interval: Option<f64>,
    have_proxy: bool,
    now: f64,
    base_probe_interval: f64,
    probe_max_interval: f64,
) -> Value {
    let Some(mut st) = state.as_object().cloned() else {
        return json!({"changed": false});
    };
    let path_name = match path {
        Some("direct") => "direct",
        Some("proxy") => "proxy",
        _ => match st.get("effective").and_then(Value::as_str) {
            Some("direct") => "direct",
            Some("proxy") => "proxy",
            _ => {
                if have_proxy {
                    "proxy"
                } else {
                    "direct"
                }
            }
        },
    };
    let stable_delay = |period: f64| -> f64 {
        netpath_bounded_probe_interval(&json!(period), 180.0).max(probe_max_interval)
    };
    let failed_delay = |period: f64, consecutive_failures: i64| -> f64 {
        let base = netpath_bounded_probe_interval(&json!(period), 180.0);
        let exp = (consecutive_failures - 1).clamp(0, NETPATH_MAX_PROBE_FAILURES - 1) as u32;
        stable_delay(base).min(base * (1_u64 << exp) as f64)
    };

    let mut wake_prober = false;
    if let Some(Value::Object(paths)) = st.get_mut("paths") {
        let mut wake_other: Option<&str> = None;
        let entry = paths
            .entry(path_name.to_owned())
            .or_insert_with(|| Value::Object(netpath_new_path()));
        if !entry.is_object() {
            *entry = Value::Object(netpath_new_path());
        }
        if let Some(ps) = entry.as_object_mut() {
            if ok {
                ps.insert("fails".into(), Value::from(0));
                ps.insert("last_ok".into(), json!(now));
                if let Some(lat) = latency_ms {
                    if lat > 0.0 && lat <= NETPATH_MAX_LAT_MS {
                        let s = ps.get("samples").and_then(Value::as_i64).unwrap_or(0) + 1;
                        ps.insert("samples".into(), Value::from(s));
                        let next_ewma = match ps.get("ewma_ms").and_then(Value::as_f64) {
                            None => lat,
                            Some(prev) => {
                                NETPATH_EWMA_ALPHA * lat + (1.0 - NETPATH_EWMA_ALPHA) * prev
                            }
                        };
                        ps.insert("ewma_ms".into(), json!(next_ewma));
                    }
                }
            } else {
                let f = ps.get("fails").and_then(Value::as_i64).unwrap_or(0) + 1;
                ps.insert("fails".into(), Value::from(f));
                ps.insert("last_fail".into(), json!(now));
            }

            if let Some(p_int) = probe_interval {
                ps.insert("last_probe".into(), json!(now));
                if ok {
                    ps.insert("probe_failures".into(), Value::from(0));
                    ps.insert("next_probe".into(), json!(now + stable_delay(p_int)));
                } else {
                    let pf = (ps
                        .get("probe_failures")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        + 1)
                    .min(NETPATH_MAX_PROBE_FAILURES);
                    ps.insert("probe_failures".into(), Value::from(pf));
                    ps.insert("next_probe".into(), json!(now + failed_delay(p_int, pf)));
                }
            } else if ok {
                ps.insert("probe_failures".into(), Value::from(0));
                let cur_due = ps.get("next_probe").and_then(Value::as_f64).unwrap_or(0.0);
                ps.insert(
                    "next_probe".into(),
                    json!(cur_due.max(now + stable_delay(base_probe_interval))),
                );
            } else {
                let failed_retry_at = now + base_probe_interval;
                let cur_due = ps.get("next_probe").and_then(Value::as_f64).unwrap_or(0.0);
                if cur_due <= now || failed_retry_at < cur_due {
                    ps.insert("next_probe".into(), json!(failed_retry_at));
                }
                let other_name = if path_name == "direct" {
                    "proxy"
                } else {
                    "direct"
                };
                if other_name == "direct" || have_proxy {
                    wake_other = Some(other_name);
                }
            }
        }
        if let Some(other_name) = wake_other {
            if let Some(Value::Object(other)) = paths.get_mut(other_name) {
                other.insert("next_probe".into(), json!(now));
            }
            wake_prober = true;
        }
    }

    let transition = netpath_reevaluate(&mut st, have_proxy, now);
    json!({
        "state": Value::Object(st),
        "wake_prober": wake_prober,
        "transition": transition.map(|(a, b, c, d)| json!([a, b, c, d])),
    })
}

pub fn netpath_restored_timestamp(value: Option<&Value>, now: f64, latest: Option<f64>) -> f64 {
    let parsed = match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(ts) if ts.is_finite() && ts >= 0.0 => ts.min(latest.unwrap_or(now)),
        _ => 0.0,
    }
}

pub fn netpath_load_states(
    payload: &Value,
    existing_hosts: &[String],
    now: f64,
    store_version: i64,
) -> Vec<Value> {
    let Some(pm) = payload.as_object() else {
        return Vec::new();
    };
    if strict_int(pm.get("version").unwrap_or(&Value::Null)) != Some(store_version) {
        return Vec::new();
    }
    let Some(hosts) = pm.get("hosts").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen: HashSet<String> = existing_hosts.iter().cloned().collect();
    let mut out = Vec::new();
    for st in hosts {
        let Some(sm) = st.as_object() else {
            continue;
        };
        let host = sm
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if host.is_empty() || seen.contains(&host) || netpath_is_exempt_host(&host) {
            continue;
        }
        let raw_sample = sm.get("sample_url").and_then(Value::as_str).unwrap_or("");
        let sample_ok = Url::parse(raw_sample).ok().is_some_and(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.host_str().map(|h| h.to_lowercase()).as_deref() == Some(host.as_str())
                && u.username().is_empty()
                && u.password().is_none()
        });
        let sample_url = if sample_ok {
            raw_sample.to_owned()
        } else {
            format!("https://{host}/")
        };
        let decision = match sm.get("decision").and_then(Value::as_str) {
            Some("direct") => Value::String("direct".into()),
            Some("proxy") => Value::String("proxy".into()),
            _ => Value::Null,
        };
        let mut paths_out = Map::new();
        let src_paths = sm.get("paths").and_then(Value::as_object);
        let mut malformed = false;
        for name in ["direct", "proxy"] {
            let empty_p = Map::new();
            let src = src_paths
                .and_then(|sp| sp.get(name))
                .and_then(Value::as_object)
                .unwrap_or(&empty_p);
            let mut dst = netpath_new_path();
            if let Some(lat) = src.get("ewma_ms") {
                if !lat.is_null() {
                    let parsed = match lat {
                        Value::Number(n) => n.as_f64(),
                        Value::String(s) => s.trim().parse::<f64>().ok(),
                        _ => None,
                    };
                    match parsed {
                        Some(f) if f.is_finite() => {
                            dst.insert("ewma_ms".into(), json!(f));
                        }
                        _ => {
                            malformed = true;
                            break;
                        }
                    }
                }
            }
            let samples = match src.get("samples") {
                None | Some(Value::Null) => 0,
                Some(v) => match v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)) {
                    Some(i) => i.max(0),
                    None => {
                        malformed = true;
                        break;
                    }
                },
            };
            let fails = match src.get("fails") {
                None | Some(Value::Null) => 0,
                Some(v) => match v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)) {
                    Some(i) => i.max(0),
                    None => {
                        malformed = true;
                        break;
                    }
                },
            };
            let pf_val = src.get("probe_failures");
            let pf = match pf_val {
                None => fails,
                Some(Value::Null) => 0,
                Some(v) => match v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)) {
                    Some(i) => i,
                    None => {
                        malformed = true;
                        break;
                    }
                },
            }
            .clamp(0, NETPATH_MAX_PROBE_FAILURES);
            dst.insert("samples".into(), Value::from(samples));
            dst.insert("fails".into(), Value::from(fails));
            dst.insert(
                "last_ok".into(),
                json!(netpath_restored_timestamp(src.get("last_ok"), now, None)),
            );
            dst.insert(
                "last_fail".into(),
                json!(netpath_restored_timestamp(src.get("last_fail"), now, None)),
            );
            dst.insert(
                "last_probe".into(),
                json!(netpath_restored_timestamp(src.get("last_probe"), now, None)),
            );
            dst.insert("probe_failures".into(), Value::from(pf));
            dst.insert(
                "next_probe".into(),
                json!(netpath_restored_timestamp(
                    src.get("next_probe"),
                    now,
                    Some(now + NETPATH_HARD_MAX_PROBE_INTERVAL)
                )),
            );
            paths_out.insert(name.into(), Value::Object(dst));
        }
        if malformed {
            continue;
        }
        seen.insert(host.clone());
        out.push(json!({
            "host": host,
            "sample_url": sample_url,
            "last_seen": netpath_restored_timestamp(sm.get("last_seen"), now, None),
            "decision": decision,
            "effective": Value::Null,
            "decision_since": netpath_restored_timestamp(sm.get("decision_since"), now, None),
            "paths": Value::Object(paths_out),
        }));
    }
    out
}

pub fn netpath_status_summary(states: &Value, enabled: bool) -> Value {
    let mut hosts = Map::new();
    if let Some(sm) = states.as_object() {
        for (host, st_val) in sm {
            let Some(st) = st_val.as_object() else {
                continue;
            };
            let paths = st.get("paths").and_then(Value::as_object);
            let d = paths
                .and_then(|p| p.get("direct"))
                .and_then(Value::as_object);
            let p = paths
                .and_then(|p| p.get("proxy"))
                .and_then(Value::as_object);
            let rd = |o: Option<&Map<String, Value>>| -> Value {
                o.and_then(|m| m.get("ewma_ms"))
                    .and_then(Value::as_f64)
                    .map(|v| json!(py_round(v, 1)))
                    .unwrap_or(Value::Null)
            };
            hosts.insert(
                host.clone(),
                json!({
                    "decision": st.get("decision").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!("default")),
                    "direct_ms": rd(d),
                    "proxy_ms": rd(p),
                    "direct_fails": d.and_then(|m| m.get("fails")).and_then(Value::as_i64).unwrap_or(0),
                    "proxy_fails": p.and_then(|m| m.get("fails")).and_then(Value::as_i64).unwrap_or(0),
                }),
            );
        }
    }
    json!({"enabled": enabled, "hosts": Value::Object(hosts)})
}

// ============================================================================
// 5. packages/tofu-core-utils/src/network_auth
// ============================================================================

pub const SUBSCRIPTION_HOSTS: &[&str] = &[
    "api.anthropic.com",
    "console.anthropic.com",
    "platform.claude.com",
    "claude.ai",
    "auth.openai.com",
    "auth0.openai.com",
    "chatgpt.com",
    "api.openai.com",
];

const POOL_MAX: usize = 16;
const BYPASS_MAX: usize = 128;
const POOL_FAIL_THRESHOLD: i64 = 2;
const POOL_COOLDOWN_S: f64 = 60.0;

pub fn is_subscription_host(host: &str) -> bool {
    let lower = host.to_lowercase();
    SUBSCRIPTION_HOSTS.contains(&lower.as_str())
}

fn is_valid_pool_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn slugify_alnum(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

fn mint_pool_id(name: &str, host: &str, taken: &HashSet<String>) -> String {
    let mut base = slugify_alnum(name);
    if base.is_empty() {
        base = slugify_alnum(host);
    }
    if base.is_empty() {
        base = "proxy".to_owned();
    }
    let truncated: String = base.chars().take(24).collect();
    let base = truncated.trim_matches('-');
    let base = if base.is_empty() { "proxy" } else { base };
    let mut cid = base.to_owned();
    let mut n = 2usize;
    while taken.contains(&cid) {
        cid = format!("{base}-{n}");
        n += 1;
    }
    cid
}

pub fn sanitize_proxy_pool(raw_list: &Value) -> Value {
    let Some(items) = raw_list.as_array() else {
        return json!({"entries": Value::Null, "creds": Value::Null, "error": "proxy_pool must be an array"});
    };
    if items.len() > POOL_MAX {
        return json!({
            "entries": Value::Null,
            "creds": Value::Null,
            "error": format!("proxy_pool holds at most {POOL_MAX} entries"),
        });
    }
    let mut entries = Vec::new();
    let mut creds = Map::new();
    let mut taken: HashSet<String> = HashSet::new();

    for (idx, raw) in items.iter().enumerate() {
        let num = idx + 1;
        let Some(rm) = raw.as_object() else {
            return json!({"entries": Value::Null, "creds": Value::Null, "error": format!("entry #{num} is not an object")});
        };
        let raw_url = rm
            .get("url")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let raw_url = py_strip(&raw_url);
        if raw_url.is_empty() {
            return json!({"entries": Value::Null, "creds": Value::Null, "error": format!("entry #{num}: url is required")});
        }
        let candidate = if raw_url.contains("://") {
            raw_url.to_owned()
        } else {
            format!("http://{raw_url}")
        };
        let parsed = match Url::parse(&candidate) {
            Ok(u) => u,
            Err(e) => {
                return json!({
                    "entries": Value::Null,
                    "creds": Value::Null,
                    "error": format!("entry #{num}: unparseable url ({e})"),
                });
            }
        };
        let scheme = parsed.scheme().to_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return json!({
                "entries": Value::Null,
                "creds": Value::Null,
                "error": format!("entry #{num}: scheme {} unsupported — http/https only", py_repr(&Value::String(scheme))),
            });
        }
        let Some(host_raw) = parsed.host_str() else {
            return json!({"entries": Value::Null, "creds": Value::Null, "error": format!("entry #{num}: url carries no host")});
        };
        let host = host_raw.trim_matches(&['[', ']'][..]).to_lowercase();
        if host.is_empty() {
            return json!({"entries": Value::Null, "creds": Value::Null, "error": format!("entry #{num}: url carries no host")});
        }
        let port = parsed.port();

        let mut cred = py_strip(
            &rm.get("credential")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default(),
        )
        .to_owned();
        let has_structured =
            rm.get("username").is_some_and(py_truthy) || rm.get("password").is_some_and(py_truthy);
        if has_structured {
            let username = py_strip(
                &rm.get("username")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default(),
            )
            .to_owned();
            let password = rm
                .get("password")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            if !password.is_empty() && username.is_empty() {
                return json!({
                    "entries": Value::Null,
                    "creds": Value::Null,
                    "error": format!("entry #{num}: username is required when a password/token is provided"),
                });
            }
            cred = if !username.is_empty() {
                format!("{username}:{password}")
            } else {
                String::new()
            };
        }
        if !parsed.username().is_empty() {
            let u = percent_decode_str(parsed.username()).decode_utf8_lossy();
            let p = percent_decode_str(parsed.password().unwrap_or("")).decode_utf8_lossy();
            cred = format!("{u}:{p}");
        }
        let clear_cred = rm.get("clear_credential").is_some_and(py_truthy);
        let vault_ref = if clear_cred {
            String::new()
        } else {
            py_strip(
                &rm.get("credential_vault")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default(),
            )
            .to_owned()
        };
        let scope = py_strip(
            &rm.get("scope")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| "subscription".to_owned()),
        )
        .to_lowercase();
        if !matches!(scope.as_str(), "global" | "subscription") {
            return json!({
                "entries": Value::Null,
                "creds": Value::Null,
                "error": format!("entry #{num}: scope must be one of ('global', 'subscription')"),
            });
        }
        let mut entry_id = py_strip(
            &rm.get("id")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default(),
        )
        .to_lowercase();
        let name_str = rm
            .get("name")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if !is_valid_pool_id(&entry_id) {
            entry_id = mint_pool_id(&name_str, &host, &taken);
        }
        if !taken.insert(entry_id.clone()) {
            return json!({
                "entries": Value::Null,
                "creds": Value::Null,
                "error": format!("entry #{num}: duplicate id {}", py_repr(&Value::String(entry_id))),
            });
        }
        let mut hostport = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        if let Some(p) = port {
            hostport.push_str(&format!(":{p}"));
        }
        let clean_url = format!("{scheme}://{hostport}");
        let clean_name: String = py_strip(&name_str).chars().take(40).collect();
        let mut entry = Map::new();
        entry.insert("id".into(), Value::String(entry_id.clone()));
        entry.insert("name".into(), Value::String(clean_name));
        entry.insert("url".into(), Value::String(clean_url));
        entry.insert("scope".into(), Value::String(scope));
        entry.insert(
            "enabled".into(),
            Value::Bool(rm.get("enabled").map(py_truthy).unwrap_or(true)),
        );
        if !cred.is_empty() {
            entry.insert(
                "credential_vault".into(),
                Value::String(format!("proxy_{entry_id}_auth")),
            );
            creds.insert(entry_id, Value::String(cred));
        } else if !vault_ref.is_empty() {
            entry.insert("credential_vault".into(), Value::String(vault_ref));
        }
        entries.push(Value::Object(entry));
    }
    json!({"entries": entries, "creds": Value::Object(creds), "error": ""})
}

pub fn inject_proxy_credential(url: &str, credential: &str) -> Option<String> {
    let (user, pw) = match credential.split_once(':') {
        Some((u, p)) => (u, p),
        None => (credential, ""),
    };
    if user.is_empty() {
        return None;
    }
    let mut userinfo = url_quote_strict(user);
    if !pw.is_empty() {
        userinfo.push(':');
        userinfo.push_str(&url_quote_strict(pw));
    }
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str().unwrap_or("");
    let netloc = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    Some(format!("{}://{userinfo}@{netloc}", parsed.scheme()))
}

pub fn pool_note_outcome_update(
    health: Option<&Value>,
    ok: bool,
    latency_ms: Option<f64>,
    now_mono: f64,
) -> Value {
    let mut h = health
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("fails".into(), Value::from(0));
            m.insert("ewma_ms".into(), Value::Null);
            m.insert("samples".into(), Value::from(0));
            m.insert("cooldown_until".into(), json!(0.0));
            m
        });
    let prev_fails = h.get("fails").and_then(Value::as_i64).unwrap_or(0);
    let was_bad = if ok {
        h.insert("fails".into(), Value::from(0));
        h.insert("cooldown_until".into(), json!(0.0));
        if let Some(lat) = latency_ms {
            if lat > 0.0 && lat <= 30_000.0 {
                let s = h.get("samples").and_then(Value::as_i64).unwrap_or(0) + 1;
                h.insert("samples".into(), Value::from(s));
                let next = match h.get("ewma_ms").and_then(Value::as_f64) {
                    None => lat,
                    Some(prev) => 0.3 * lat + 0.7 * prev,
                };
                h.insert("ewma_ms".into(), json!(next));
            }
        }
        prev_fails >= POOL_FAIL_THRESHOLD
    } else {
        let f = prev_fails + 1;
        h.insert("fails".into(), Value::from(f));
        if f == POOL_FAIL_THRESHOLD {
            h.insert("cooldown_until".into(), json!(now_mono + POOL_COOLDOWN_S));
        }
        f > POOL_FAIL_THRESHOLD
    };
    let fails_now = h.get("fails").and_then(Value::as_i64).unwrap_or(0);
    json!({
        "health": Value::Object(h),
        "marked_unhealthy": !ok && fails_now == POOL_FAIL_THRESHOLD,
        "recovered": ok && was_bad,
    })
}

pub fn host_matches_bypass(host: &str, patterns: &Value) -> bool {
    let h = host.to_lowercase();
    let h = h.trim_end_matches('.');
    let Some(arr) = patterns.as_array() else {
        return false;
    };
    for raw in arr {
        let r = if py_truthy(raw) {
            py_str(raw)
        } else {
            String::new()
        };
        let rule = py_strip(&r.to_lowercase()).trim_end_matches('.').to_owned();
        if rule.is_empty() {
            continue;
        }
        if let Some(root) = rule.strip_prefix('.') {
            if h == root || h.ends_with(&format!(".{root}")) {
                return true;
            }
        } else if h == rule {
            return true;
        }
    }
    false
}

fn is_valid_bypass_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && (last.is_ascii_lowercase() || last.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn normalize_bypass_domain(raw: &Value, idx: usize) -> (String, String) {
    let s = if raw.is_null() {
        String::new()
    } else {
        py_strip(&py_str(raw)).to_owned()
    };
    if s.is_empty() {
        return (String::new(), String::new());
    }
    if s.chars().count() > 2048 {
        return (String::new(), format!("entry #{idx}: value is too long"));
    }
    let mut value = s.to_lowercase();
    let mut suffix = false;
    if let Some(rest) = value.strip_prefix("*.") {
        suffix = true;
        value = rest.to_owned();
    } else if let Some(rest) = value.strip_prefix('.') {
        suffix = true;
        value = rest.to_owned();
    }

    if value.contains("://") {
        let parsed = match Url::parse(&value) {
            Ok(u) => u,
            Err(e) => return (String::new(), format!("entry #{idx}: invalid URL ({e})")),
        };
        let Some(host) = parsed.host_str() else {
            return (String::new(), format!("entry #{idx}: URL carries no host"));
        };
        value = host.to_owned();
        suffix = false;
    } else {
        let direct_ip = value.trim_matches(&['[', ']'][..]);
        if let Ok(ip) = direct_ip.parse::<IpAddr>() {
            value = ip.to_string();
        } else {
            if value.contains('/')
                || value.contains('?')
                || value.contains('#')
                || value.contains('@')
            {
                return (
                    String::new(),
                    format!("entry #{idx}: enter a hostname, domain suffix, or full URL"),
                );
            }
            let wrapped = format!("http://{value}");
            let parsed = match Url::parse(&wrapped) {
                Ok(u) => u,
                Err(e) => return (String::new(), format!("entry #{idx}: invalid host ({e})")),
            };
            if let Some(host) = parsed.host_str() {
                value = host.to_owned();
            }
        }
    }

    value = value
        .trim_matches(&['[', ']'][..])
        .trim_end_matches('.')
        .to_owned();
    if value.is_empty() {
        return (String::new(), format!("entry #{idx}: hostname is empty"));
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        if suffix {
            return (
                String::new(),
                format!("entry #{idx}: IP addresses cannot use suffix matching"),
            );
        }
        return (ip.to_string(), String::new());
    }
    // Url::parse already applied UTS-46 / IDNA conversion to ASCII punycode.
    let ascii_host = match Url::parse(&format!("http://{value}")) {
        Ok(u) => u.host_str().unwrap_or("").to_owned(),
        Err(_) => {
            return (
                String::new(),
                format!("entry #{idx}: invalid internationalized domain"),
            );
        }
    };
    if !ascii_host.is_ascii() {
        return (
            String::new(),
            format!("entry #{idx}: invalid internationalized domain"),
        );
    }
    if ascii_host.len() > 253 {
        return (String::new(), format!("entry #{idx}: domain is too long"));
    }
    if ascii_host.split('.').any(|lbl| !is_valid_bypass_label(lbl)) {
        return (
            String::new(),
            format!(
                "entry #{idx}: invalid hostname {}",
                py_repr(&Value::String(value))
            ),
        );
    }
    let prefix = if suffix { "." } else { "" };
    (format!("{prefix}{ascii_host}"), String::new())
}

pub fn sanitize_bypass_domains(raw_list: &Value) -> Value {
    let Some(items) = raw_list.as_array() else {
        return json!({"values": Value::Null, "error": "proxy_bypass_domains must be an array"});
    };
    if items.len() > BYPASS_MAX {
        return json!({
            "values": Value::Null,
            "error": format!("proxy_bypass_domains holds at most {BYPASS_MAX} entries"),
        });
    }
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (idx, raw) in items.iter().enumerate() {
        let (val, err) = normalize_bypass_domain(raw, idx + 1);
        if !err.is_empty() {
            return json!({"values": Value::Null, "error": err});
        }
        if !val.is_empty() && seen.insert(val.clone()) {
            out.push(Value::String(val));
        }
    }
    json!({"values": out, "error": ""})
}

pub fn scrub_secret(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s, "***");
        }
    }
    out
}

pub fn describe_proxy_route(
    host: &str,
    explicit_proxy: &str,
    pool_id_for_host: &str,
    always_bypass: bool,
    registered_bypass: bool,
    configured_bypass: bool,
    env_bypassed: bool,
    proxies_no_proxy: bool,
    async_resolved: bool,
    env_proxy_present: bool,
) -> Value {
    let mut route_mode = "direct";
    let mut route_id = "direct".to_owned();
    let mut decision_reason = "no_proxy_configured";
    let mut pool_id = String::new();

    if !explicit_proxy.is_empty() {
        route_mode = "proxy";
        if !host.is_empty() && !pool_id_for_host.is_empty() {
            pool_id = pool_id_for_host.to_owned();
            route_id = format!("pool:{pool_id}");
            decision_reason = "proxy_pool";
        } else {
            route_id = "proxy:environment".to_owned();
            decision_reason = "environment_proxy";
        }
    } else if always_bypass {
        route_id = "direct:local".to_owned();
        decision_reason = "local_bypass";
    } else if registered_bypass {
        route_id = "direct:registered".to_owned();
        decision_reason = "registered_bypass";
    } else if configured_bypass {
        route_id = "direct:configured-bypass".to_owned();
        decision_reason = "configured_bypass";
    } else if env_bypassed {
        route_id = "direct:environment-bypass".to_owned();
        decision_reason = "environment_bypass";
    } else if proxies_no_proxy {
        route_id = "direct:adaptive".to_owned();
        decision_reason = "adaptive_direct";
    } else if async_resolved {
        route_id = "direct:adaptive".to_owned();
        decision_reason = "adaptive_or_default_direct";
    } else if env_proxy_present {
        route_mode = "proxy";
        route_id = "proxy:environment".to_owned();
        decision_reason = "environment_proxy";
    }

    let mut result = Map::new();
    result.insert(
        "routeId".into(),
        Value::String(route_id.chars().take(160).collect()),
    );
    result.insert("routeMode".into(), Value::String(route_mode.into()));
    result.insert(
        "decisionReason".into(),
        Value::String(decision_reason.into()),
    );
    if !pool_id.is_empty() {
        result.insert(
            "poolId".into(),
            Value::String(pool_id.chars().take(160).collect()),
        );
    }
    Value::Object(result)
}

// ============================================================================
// 6. packages/tofu-core-utils/src
// ============================================================================

const PREFERRED_HYSTERESIS: f64 = 1.25;

pub fn origin_key(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return String::new();
    };
    let scheme = match parsed.scheme() {
        "ws" => "http",
        "wss" => "https",
        s => s,
    };
    if !matches!(scheme, "http" | "https") {
        return String::new();
    }
    let Some(host_raw) = parsed.host_str() else {
        return String::new();
    };
    let host = host_raw.trim_matches(&['[', ']'][..]).to_lowercase();
    if host.is_empty() {
        return String::new();
    }
    let authority = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let port = parsed
        .port()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    format!("{scheme}://{authority}:{port}")
}

pub fn rank_route_ids(routes: &Value, health: &Value, preferred: &str) -> Value {
    struct Entry<'a> {
        route_id: &'a str,
        priority: i64,
        quality: i64,
        ewma_ms: Option<f64>,
    }
    let Some(arr) = routes.as_array() else {
        return json!({"ordered": [], "preferred": preferred});
    };
    if arr.is_empty() {
        return json!({"ordered": [], "preferred": preferred});
    }
    let empty_h = Map::new();
    let hm = health.as_object().unwrap_or(&empty_h);

    let mut entries: Vec<Entry<'_>> = Vec::with_capacity(arr.len());
    for r in arr {
        let Some(rm) = r.as_object() else {
            continue;
        };
        let rid = rm.get("route_id").and_then(Value::as_str).unwrap_or("");
        let prio = rm.get("priority").and_then(Value::as_i64).unwrap_or(0);
        let st = hm.get(rid).and_then(Value::as_object);
        let quality = st
            .and_then(|s| s.get("quality"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let ewma = st.and_then(|s| s.get("ewma_ms")).and_then(Value::as_f64);
        entries.push(Entry {
            route_id: rid,
            priority: prio,
            quality,
            ewma_ms: ewma,
        });
    }
    if entries.is_empty() {
        return json!({"ordered": [], "preferred": preferred});
    }
    entries.sort_by(|a, b| {
        (-a.quality)
            .cmp(&(-b.quality))
            .then_with(|| {
                let la = a.ewma_ms.unwrap_or(f64::INFINITY);
                let lb = b.ewma_ms.unwrap_or(f64::INFINITY);
                la.total_cmp(&lb)
            })
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.route_id.cmp(b.route_id))
    });
    let mut best_idx = 0usize;
    if !preferred.is_empty() {
        if let Some(inc_idx) = entries.iter().position(|e| e.route_id == preferred) {
            let best = &entries[0];
            let inc = &entries[inc_idx];
            if inc.quality == best.quality
                && match (best.ewma_ms, inc.ewma_ms) {
                    (Some(bm), Some(im)) => im <= bm * PREFERRED_HYSTERESIS,
                    _ => true,
                }
            {
                best_idx = inc_idx;
            }
        }
    }
    let best_id = entries[best_idx].route_id.to_owned();
    let mut ordered = Vec::with_capacity(entries.len());
    ordered.push(Value::String(best_id.clone()));
    for (i, e) in entries.iter().enumerate() {
        if i != best_idx {
            ordered.push(Value::String(e.route_id.to_owned()));
        }
    }
    json!({"ordered": ordered, "preferred": best_id})
}

pub fn network_routes_status_summary(status: &Value) -> Value {
    let empty = Map::new();
    let sm = status.as_object().unwrap_or(&empty);
    let routes_map = sm
        .get("routes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let preferred_map = sm
        .get("preferred")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut hosts = Map::new();

    for (origin, origin_routes_val) in routes_map {
        let Some(origin_routes) = origin_routes_val.as_object() else {
            continue;
        };
        let direct = origin_routes.get("direct").and_then(Value::as_object);
        let best_proxy = origin_routes
            .iter()
            .filter(|(k, _)| k.as_str() != "direct")
            .filter_map(|(_, v)| v.as_object())
            .min_by(|a, b| {
                let ah = !a.get("healthy").is_some_and(py_truthy);
                let bh = !b.get("healthy").is_some_and(py_truthy);
                let am = a.get("ewma_ms").and_then(Value::as_f64);
                let bm = b.get("ewma_ms").and_then(Value::as_f64);
                ah.cmp(&bh)
                    .then_with(|| am.is_none().cmp(&bm.is_none()))
                    .then_with(|| am.unwrap_or(0.0).total_cmp(&bm.unwrap_or(0.0)))
            });
        let pref = preferred_map.get(origin).and_then(Value::as_str);
        let decision = match pref {
            Some("direct") => "direct",
            Some(s) if !s.is_empty() => "proxy",
            _ => "default",
        };
        hosts.insert(
            origin.clone(),
            json!({
                "decision": decision,
                "direct_ms": direct.and_then(|d| d.get("ewma_ms")).cloned().unwrap_or(Value::Null),
                "proxy_ms": best_proxy.and_then(|p| p.get("ewma_ms")).cloned().unwrap_or(Value::Null),
                "direct_fails": direct.and_then(|d| d.get("failures")).and_then(Value::as_i64).unwrap_or(0),
                "proxy_fails": best_proxy.and_then(|p| p.get("failures")).and_then(Value::as_i64).unwrap_or(0),
            }),
        );
    }
    json!({"enabled": true, "hosts": Value::Object(hosts)})
}

pub fn export_fabric_observations(
    health_rows: &Value,
    home_node_id: &str,
    ttl_seconds: f64,
    now_mono: f64,
    now_wall: f64,
) -> Vec<Value> {
    let Some(rows) = health_rows.as_array() else {
        return Vec::new();
    };
    let mut order: Vec<String> = Vec::new();
    let mut by_origin: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let clamped_ttl = ttl_seconds.max(1.0);

    for item in rows {
        let Some(rm) = item.as_object() else {
            continue;
        };
        let origin = rm.get("origin").and_then(Value::as_str).unwrap_or("");
        if origin.is_empty() {
            continue;
        }
        let has_success = rm.get("has_success").is_some_and(py_truthy);
        let consecutive_failures = rm
            .get("consecutive_failures")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let circuit_until = rm
            .get("circuit_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let failure_kind = rm.get("failure_kind").and_then(Value::as_str).unwrap_or("");
        let obs_state = if has_success && consecutive_failures == 0 && now_mono >= circuit_until {
            "reachable"
        } else if failure_kind == "policy_blocked" {
            "policy_denied"
        } else if failure_kind == "proxy_auth" {
            "auth_required"
        } else if has_success && consecutive_failures > 0 {
            "degraded"
        } else if consecutive_failures > 0 {
            "unavailable"
        } else {
            "unknown"
        };
        let last_s = rm
            .get("last_success")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let last_f = rm
            .get("last_failure")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let last_p = rm.get("last_probe").and_then(Value::as_f64).unwrap_or(0.0);
        let observed_mono = last_s.max(last_f).max(last_p);
        let age_s = if observed_mono > 0.0 {
            (now_mono - observed_mono).max(0.0)
        } else {
            0.0
        };
        let observed_at = (now_wall - age_s).max(0.0);
        let samples = rm.get("samples").and_then(Value::as_i64).unwrap_or(0);
        let evidence_source = if samples > 0 { "real_request" } else { "probe" };
        let protocol = if origin.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let mut candidate = Map::new();
        candidate.insert(
            "source_node_id".into(),
            Value::String(home_node_id.to_owned()),
        );
        candidate.insert("target".into(), Value::String(origin.to_owned()));
        candidate.insert("access_kind".into(), Value::String("local".into()));
        candidate.insert("protocol".into(), Value::String(protocol.into()));
        candidate.insert("state".into(), Value::String(obs_state.into()));
        candidate.insert(
            "evidence_source".into(),
            Value::String(evidence_source.into()),
        );
        candidate.insert("observed_at".into(), json!(observed_at));
        candidate.insert("ttl_seconds".into(), json!(clamped_ttl));
        candidate.insert(
            "revision".into(),
            Value::from(
                rm.get("request_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
        );
        if let Some(ewma) = rm.get("ewma_ms").and_then(Value::as_f64) {
            candidate.insert("latency_ms".into(), json!(py_round(ewma, 1)));
        }
        let replace = match by_origin.get(origin) {
            None => {
                order.push(origin.to_owned());
                true
            }
            Some(prev) => {
                let prev_state = prev.get("state").and_then(Value::as_str).unwrap_or("");
                let prev_obs = prev
                    .get("observed_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                (obs_state == "reachable" && prev_state != "reachable") || observed_at > prev_obs
            }
        };
        if replace {
            by_origin.insert(origin.to_owned(), candidate);
        }
    }
    order
        .into_iter()
        .filter_map(|k| by_origin.remove(&k).map(Value::Object))
        .collect()
}

// ============================================================================
// 7. packages/tofu-front-rs/host/src/routes/billing.rs
// ============================================================================

pub fn merge_relay_settings(
    raw_file: &Value,
    env_billing: Option<bool>,
    env_model: Option<bool>,
) -> Value {
    let mut out = Map::new();
    out.insert("signup_enabled".into(), Value::Bool(false));
    out.insert("signup_default_role".into(), Value::String("user".into()));
    out.insert("signup_welcome_credit_micro".into(), Value::from(0));
    out.insert("billing_enabled".into(), Value::Bool(true));
    out.insert("model_relay_enabled".into(), Value::Bool(true));

    if let Some(rm) = raw_file.as_object() {
        for key in [
            "signup_enabled",
            "signup_default_role",
            "signup_welcome_credit_micro",
            "billing_enabled",
            "model_relay_enabled",
        ] {
            if let Some(v) = rm.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
    }
    if let Some(b) = env_billing {
        out.insert("billing_enabled".into(), Value::Bool(b));
    }
    if let Some(m) = env_model {
        out.insert("model_relay_enabled".into(), Value::Bool(m));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_principal_map() -> Map<String, Value> {
        json!({
            "account_user_id": "acct-42",
            "key_id": "key-7",
            "name": "primary-key",
            "owner_user_id": 7,
            "rate_limit_rpm": 120,
            "rate_limit_tpd": 500000,
            "scopes": ["chat:write", "chat:read"],
            "tenant_id": "tenant-a",
            "via_open_mode": false,
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn loopback_peer_and_hmac_peer_claim_signing_and_tamper_refusal() {
        assert!(is_loopback_peer(&json!("127.0.0.1")));
        assert!(is_loopback_peer(&json!("127.255.0.1")));
        assert!(is_loopback_peer(&json!("::1")));
        assert!(is_loopback_peer(&json!("::ffff:127.0.0.1")));
        assert!(!is_loopback_peer(&json!("::ffff:1.1.1.1")));
        assert!(!is_loopback_peer(&json!("::ffff:10.0.0.1")));
        assert!(is_loopback_peer(&json!("127.0.0.1%lo0")));
        assert!(is_loopback_peer(&json!("<local>")));
        assert!(is_loopback_peer(&json!(["127.0.0.1", 8080])));
        assert!(!is_loopback_peer(&json!("192.168.1.1")));
        assert!(!is_loopback_peer(&json!("10.0.0.1")));
        assert!(!is_loopback_peer(&json!("")));
        assert!(!is_loopback_peer(&json!("not-an-ip")));

        let secret = "test-proxy-hmac-secret";
        let ts = 1_700_000_000_i64;
        let proof = sign_peer(secret, "203.0.113.5", ts);
        assert_eq!(proof.len(), 64);
        assert_eq!(hmac_sign_hex(secret, &format!("203.0.113.5|{ts}")), proof);

        // Valid within skew window
        assert_eq!(
            claimed_peer(
                &[" 203.0.113.5 ".into()],
                &[ts.to_string()],
                std::slice::from_ref(&proof),
                secret,
                ts as f64 + 30.0,
            ),
            Some("203.0.113.5".to_owned())
        );

        // Tampered proof, wrong secret, exceeded skew, duplicate header, non-int ts all refused
        let mut tampered = proof.clone();
        let replacement = if tampered.starts_with('a') { 'b' } else { 'a' };
        tampered.replace_range(0..1, &replacement.to_string());
        assert_eq!(
            claimed_peer(
                &["203.0.113.5".into()],
                &[ts.to_string()],
                &[tampered],
                secret,
                ts as f64
            ),
            None
        );
        assert_eq!(
            claimed_peer(
                &["203.0.113.5".into()],
                &[ts.to_string()],
                std::slice::from_ref(&proof),
                "wrong-secret",
                ts as f64
            ),
            None
        );
        assert_eq!(
            claimed_peer(
                &["203.0.113.5".into()],
                &[ts.to_string()],
                std::slice::from_ref(&proof),
                secret,
                ts as f64 + 61.0
            ),
            None
        );
        assert_eq!(
            claimed_peer(
                &["203.0.113.5".into(), "198.51.100.1".into()],
                &[ts.to_string()],
                std::slice::from_ref(&proof),
                secret,
                ts as f64,
            ),
            None
        );
        assert_eq!(
            claimed_peer(
                &["203.0.113.5".into()],
                &["12.34".into()],
                &[proof],
                secret,
                ts as f64
            ),
            None
        );
    }

    #[test]
    fn principal_claim_roundtrip_and_strict_validation_errors() {
        let secret = "principal-secret";
        let allowed = vec!["chat:read".to_owned(), "chat:write".to_owned()];
        let ts = 1_700_000_100_i64;
        let now = ts as f64 + 5.0;

        // Absent headers -> Ok(None)
        assert_eq!(
            verify_principal_claim(&[], &[], &[], secret, now, &allowed).unwrap(),
            None
        );

        // Canonical encode sorts scopes and round-trips through verify_principal_claim
        let payload = sample_principal_map();
        let encoded = encode_principal(&payload);
        let sig = sign_principal(secret, &encoded, ts);
        let verified = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &[ts.to_string()],
            std::slice::from_ref(&sig),
            secret,
            now,
            &allowed,
        )
        .unwrap()
        .expect("valid principal should verify");
        assert_eq!(verified["owner_user_id"], 7);
        assert_eq!(verified["scopes"], json!(["chat:read", "chat:write"]));

        // Missing secret
        let err = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &[ts.to_string()],
            std::slice::from_ref(&sig),
            "",
            now,
            &allowed,
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("proxy secret is not configured"));

        // Duplicate headers
        let err = verify_principal_claim(
            &[encoded.clone(), encoded.clone()],
            &[ts.to_string()],
            std::slice::from_ref(&sig),
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("duplicate principal claim header"));

        // Incomplete headers
        let err = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &[],
            std::slice::from_ref(&sig),
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("incomplete principal claim headers"));

        // Non-integer ts
        let err = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &["abc".into()],
            std::slice::from_ref(&sig),
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("not an integer"));

        // Malformed hex proof
        let err = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &[ts.to_string()],
            &["not-hex".into()],
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("proof is malformed"));

        // Signature mismatch
        let err = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &[ts.to_string()],
            &["0".repeat(64)],
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("signature mismatch"));

        // Skew window expired
        let err = verify_principal_claim(
            std::slice::from_ref(&encoded),
            &[ts.to_string()],
            std::slice::from_ref(&sig),
            secret,
            ts as f64 + 120.0,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("skew window"));

        // Non-canonical base64url (trailing bits modified) / malformed JSON / schema violations
        let sign_raw = |raw_bytes: &[u8]| -> (String, String) {
            let enc = URL_SAFE_NO_PAD.encode(raw_bytes);
            let s = sign_principal(secret, &enc, ts);
            (enc, s)
        };

        let (bad_json_enc, bad_json_sig) = sign_raw(b"{not-json");
        let err = verify_principal_claim(
            &[bad_json_enc],
            &[ts.to_string()],
            &[bad_json_sig],
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("invalid principal JSON payload"));

        // Extra / missing fields
        let (bad_schema_enc, bad_schema_sig) = sign_raw(br#"{"key_id":"k"}"#);
        let err = verify_principal_claim(
            &[bad_schema_enc],
            &[ts.to_string()],
            &[bad_schema_sig],
            secret,
            now,
            &allowed,
        )
        .unwrap_err();
        assert!(err.message.contains("do not match schema"));

        // Non-positive owner_user_id
        let mut bad_owner = sample_principal_map();
        bad_owner.insert("owner_user_id".into(), json!(0));
        let (enc, s) = sign_raw(serde_json::to_string(&bad_owner).unwrap().as_bytes());
        let err = verify_principal_claim(&[enc], &[ts.to_string()], &[s], secret, now, &allowed)
            .unwrap_err();
        assert!(err.message.contains("owner_user_id"));

        // Negative rate limit
        let mut bad_rpm = sample_principal_map();
        bad_rpm.insert("rate_limit_rpm".into(), json!(-1));
        let (enc, s) = sign_raw(serde_json::to_string(&bad_rpm).unwrap().as_bytes());
        let err = verify_principal_claim(&[enc], &[ts.to_string()], &[s], secret, now, &allowed)
            .unwrap_err();
        assert!(err.message.contains("rate_limit_rpm"));

        // Unknown or untrimmed scope
        let mut bad_scope = sample_principal_map();
        bad_scope.insert("scopes".into(), json!(["admin:all"]));
        let (enc, s) = sign_raw(serde_json::to_string(&bad_scope).unwrap().as_bytes());
        let err = verify_principal_claim(&[enc], &[ts.to_string()], &[s], secret, now, &allowed)
            .unwrap_err();
        assert!(err.message.contains("scope is invalid or unknown"));
    }

    #[test]
    fn private_host_normalization_and_store_sanitization() {
        assert_eq!(
            normalize_private_host(&json!("https://user:pass@Internal.Corp.LOCAL:8443/path"))
                .unwrap(),
            "internal.corp.local"
        );
        assert_eq!(
            normalize_private_host(&json!("LOCALHOST.")).unwrap(),
            "localhost"
        );
        assert_eq!(
            normalize_private_host(&json!("api.svc.local:9000/v1")).unwrap(),
            "api.svc.local"
        );

        // Rejects empty, bare IPv4, bare IPv6, and unqualified single-label hosts
        let err = normalize_private_host(&json!("   ")).unwrap_err();
        assert!(err.message.contains("host is required"));
        let err = normalize_private_host(&json!("10.0.0.5")).unwrap_err();
        assert!(err.message.contains("bare IP addresses are not accepted"));
        let err = normalize_private_host(&json!("[::1]:8080")).unwrap_err();
        assert!(err.message.contains("bare IP addresses are not accepted"));
        let err = normalize_private_host(&json!("intranet")).unwrap_err();
        assert!(err.message.contains("not a qualified hostname"));

        let sanitized = sanitize_private_hosts_store(&json!({
            "hosts": [
                {"host": "https://DB.Internal.Local:5432/", "label": "Primary DB", "enabled": true, "updated_at": 100.0},
                {"host": "192.168.1.5", "label": "invalid ip"},
                {"host": "intranet", "label": "unqualified"},
                {"host": "api.internal.local", "enabled": false},
                "not-an-object",
            ]
        }));
        assert_eq!(sanitized.len(), 2);
        assert_eq!(sanitized[0]["host"], "db.internal.local");
        assert_eq!(sanitized[0]["label"], "Primary DB");
        assert_eq!(sanitized[0]["enabled"], true);
        assert_eq!(sanitized[0]["updated_at"], 100.0);
        assert_eq!(sanitized[1]["host"], "api.internal.local");
        assert_eq!(sanitized[1]["label"], "api.internal.local");
        assert_eq!(sanitized[1]["enabled"], false);
    }

    #[test]
    fn auth_source_cookies_validation_and_redaction() {
        assert_eq!(
            normalize_domain(&json!("https://WWW.Example.COM:443/login")),
            "example.com"
        );
        assert!(host_matches_domain("api.example.com", "example.com"));
        assert!(host_matches_domain("example.com", "example.com"));
        assert!(!host_matches_domain("evil-example.com", "example.com"));

        let from_fields = cookies_from_fields(
            &json!({
                "sid": "abc123",
                "csrf": {"value": "tok-9", "domain": ".sub.example.com", "path": "/api", "secure": true},
                "empty": "   ",
            }),
            "www.example.com",
        );
        assert_eq!(from_fields.len(), 2);
        assert_eq!(from_fields[0]["domain"], "example.com");
        assert_eq!(from_fields[1]["path"], "/api");
        assert_eq!(from_fields[1]["secure"], true);

        let parsed =
            parse_cookie_header("Cookie: a=1; b=2=3; malformed; =noname", "www.Example.com");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["name"], "a");
        assert_eq!(parsed[1]["name"], "b");
        assert_eq!(parsed[1]["value"], "2=3");

        let storage_cookies = cookies_from_storage_state(
            &json!({
                "cookies": [
                    {"name": "ok1", "value": "v1", "domain": ".example.com"},
                    {"name": "ok2", "value": "v2", "domain": "sub.example.com"},
                    {"name": "foreign", "value": "v3", "domain": "other.org"},
                    {"name": "", "value": "v4", "domain": "example.com"},
                ]
            }),
            Some("example.com"),
        );
        assert_eq!(storage_cookies.len(), 2);

        let fields = json!([
            {"name": "ok1", "importance": "required"},
            {"name": "missing_req", "importance": "required"},
            {"name": "opt_field", "importance": "optional"},
        ]);
        assert_eq!(
            missing_required_fields(&Value::Array(storage_cookies), &fields),
            vec!["missing_req".to_owned()]
        );

        let validated = validate_auth_source_fields(Some("cookies_replay"), Some(&fields))
            .unwrap()
            .unwrap();
        assert_eq!(validated.len(), 3);
        let err = validate_auth_source_fields(Some("unknown_strat"), None).unwrap_err();
        assert!(err.message.contains("access_strategy"));
        let err = validate_auth_source_fields(
            None,
            Some(&json!([{"name": "dup", "importance": "required"}, {"name": "dup", "importance": "optional"}])),
        )
        .unwrap_err();
        assert!(err.message.contains("duplicate cookie field"));
        let err =
            validate_auth_source_fields(None, Some(&json!([{"name": "x", "importance": "bogus"}])))
                .unwrap_err();
        assert!(err.message.contains("importance must be one of"));

        let row = json!({
            "domain": "example.com",
            "cookies": [{"name": "sid", "value": "secret-cookie"}],
            "proxy": "http://user:pw@proxy.corp.local:8080",
        })
        .as_object()
        .unwrap()
        .clone();
        let spec = json!({
            "aliases": ["ex.com"],
            "access_strategy": "cookies_replay",
            "login_url": "https://example.com/login",
            "fields": [{"name": "sid", "importance": "required"}],
            "risk_note_key": "risk.auth",
        })
        .as_object()
        .unwrap()
        .clone();
        let redacted = redact_auth_source_row(&row, &spec);
        assert!(!redacted.contains_key("cookies"));
        assert!(!redacted.contains_key("proxy"));
        assert_eq!(redacted["cookie_count"], 1);
        assert_eq!(redacted["has_cookies"], true);
        assert_eq!(redacted["has_proxy"], true);
        assert_eq!(redacted["proxy_hint"], "proxy.corp.local");
        assert_eq!(redacted["access_strategy"], "cookies_replay");
        assert_eq!(redacted["login_url"], "https://example.com/login");

        let enriched = with_spec_auth_source_row(&row, &spec);
        assert_eq!(enriched["aliases"], json!(["ex.com"]));
        assert_eq!(enriched["access_strategy"], "cookies_replay");
        assert_eq!(enriched["risk_note_key"], "risk.auth");
    }

    #[test]
    fn netpath_failover_hysteresis_persistence_and_summary() {
        assert_eq!(netpath_bounded_probe_interval(&json!(5.0), 180.0), 30.0);
        assert_eq!(
            netpath_bounded_probe_interval(&json!(999999.0), 180.0),
            6.0 * 3600.0
        );
        assert_eq!(netpath_bounded_probe_interval(&json!("bad"), 180.0), 180.0);
        assert!(netpath_is_ip_literal("127.0.0.1"));
        assert!(netpath_is_ip_literal("::1"));
        assert!(!netpath_is_ip_literal("api.example.com"));
        assert!(netpath_is_exempt_host("localhost"));
        assert!(netpath_is_exempt_host("LOCALHOST.LOCALDOMAIN"));
        assert!(netpath_is_exempt_host("127.0.0.1"));
        assert!(!netpath_is_exempt_host("api.openai.com"));

        // Start with fresh host state; direct gets 2 fast samples -> decision = direct
        let mut state = json!({
            "host": "api.example.com",
            "decision": null,
            "effective": "direct",
            "paths": {
                "direct": {"ewma_ms": null, "samples": 0, "fails": 0, "probe_failures": 0, "next_probe": 0.0},
                "proxy": {"ewma_ms": null, "samples": 0, "fails": 0, "probe_failures": 0, "next_probe": 0.0},
            }
        });
        let r1 = netpath_record_outcome(
            &state,
            true,
            Some(200.0),
            Some("direct"),
            None,
            true,
            1000.0,
            180.0,
            3600.0,
        );
        state = r1["state"].clone();
        assert_eq!(state["decision"], "direct");
        assert_eq!(r1["transition"][0], "default");
        assert_eq!(r1["transition"][1], "direct");

        // Proxy slightly faster (180ms vs 200ms) -> within 0.75 hysteresis margin, stays direct
        let r2 = netpath_record_outcome(
            &state,
            true,
            Some(180.0),
            Some("proxy"),
            None,
            true,
            1001.0,
            180.0,
            3600.0,
        );
        state = r2["state"].clone();
        let r3 = netpath_record_outcome(
            &state,
            true,
            Some(180.0),
            Some("proxy"),
            None,
            true,
            1002.0,
            180.0,
            3600.0,
        );
        state = r3["state"].clone();
        assert_eq!(state["decision"], "direct");
        assert!(r3["transition"].is_null());

        // Direct fails twice -> fails over to proxy and wakes prober
        let r4 = netpath_record_outcome(
            &state,
            false,
            None,
            Some("direct"),
            None,
            true,
            1003.0,
            180.0,
            3600.0,
        );
        assert_eq!(r4["wake_prober"], true);
        state = r4["state"].clone();
        let r5 = netpath_record_outcome(
            &state,
            false,
            None,
            Some("direct"),
            None,
            true,
            1004.0,
            180.0,
            3600.0,
        );
        state = r5["state"].clone();
        assert_eq!(state["decision"], "proxy");
        assert_eq!(r5["transition"][0], "direct");
        assert_eq!(r5["transition"][1], "proxy");

        // Probe failure applies exponential backoff on next_probe
        let r6 = netpath_record_outcome(
            &state,
            false,
            None,
            Some("direct"),
            Some(60.0),
            true,
            1100.0,
            180.0,
            3600.0,
        );
        assert_eq!(r6["state"]["paths"]["direct"]["probe_failures"], 1);
        assert_eq!(r6["state"]["paths"]["direct"]["next_probe"], 1160.0);

        // Restored timestamp clamps future values to `now`
        assert_eq!(
            netpath_restored_timestamp(Some(&json!(5000.0)), 1200.0, None),
            1200.0
        );
        assert_eq!(
            netpath_restored_timestamp(Some(&json!(-10.0)), 1200.0, None),
            0.0
        );

        // netpath_load_states validates store version, skips exempt/duplicate/malformed rows
        let loaded = netpath_load_states(
            &json!({
                "version": 2,
                "hosts": [
                    {
                        "host": "API.Example.com",
                        "sample_url": "https://api.example.com/health",
                        "decision": "proxy",
                        "paths": {
                            "direct": {"ewma_ms": 210.5, "samples": 4, "fails": 2},
                            "proxy": {"ewma_ms": 88.2, "samples": 3, "fails": 0},
                        }
                    },
                    {"host": "localhost", "paths": {}},
                    {"host": "already.seen", "paths": {}},
                    {"host": "corrupt.host", "paths": {"direct": {"ewma_ms": "NaN"}}},
                ]
            }),
            &["already.seen".to_owned()],
            2000.0,
            2,
        );
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0]["host"], "api.example.com");
        assert_eq!(loaded[0]["decision"], "proxy");

        // Version mismatch returns empty
        assert!(
            netpath_load_states(&json!({"version": 99, "hosts": []}), &[], 2000.0, 2).is_empty()
        );

        let summary = netpath_status_summary(&json!({"api.example.com": loaded[0]}), true);
        assert_eq!(summary["enabled"], true);
        assert_eq!(summary["hosts"]["api.example.com"]["decision"], "proxy");
        assert_eq!(summary["hosts"]["api.example.com"]["direct_ms"], 210.5);
        assert_eq!(summary["hosts"]["api.example.com"]["direct_fails"], 2);
    }

    #[test]
    fn proxy_pool_credentials_bypass_domains_and_route_descriptions() {
        assert!(is_subscription_host("API.ANTHROPIC.COM"));
        assert!(!is_subscription_host("example.com"));

        // Sanitize proxy pool with embedded URL auth, structured creds, IPv6, minted ID collision
        let res = sanitize_proxy_pool(&json!([
            {"url": "http://u1:p%201@proxy.one:8080", "name": "US Proxy", "scope": "global"},
            {"url": "https://[2001:db8::1]:3128", "name": "US Proxy", "username": "u2", "password": "pw2"},
            {"url": "proxy.three:9000", "credential_vault": "keep_me", "clear_credential": false},
            {"url": "proxy.four:9000", "credential_vault": "drop_me", "clear_credential": true},
        ]));
        assert_eq!(res["error"], "");
        let entries = res["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["id"], "us-proxy");
        assert_eq!(entries[0]["url"], "http://proxy.one:8080");
        assert_eq!(res["creds"]["us-proxy"], "u1:p 1");
        assert_eq!(entries[1]["id"], "us-proxy-2");
        assert_eq!(entries[1]["url"], "https://[2001:db8::1]:3128");
        assert_eq!(res["creds"]["us-proxy-2"], "u2:pw2");
        assert_eq!(entries[2]["credential_vault"], "keep_me");
        assert!(entries[3].get("credential_vault").is_none());

        // Error cases in sanitize_proxy_pool
        assert!(sanitize_proxy_pool(&json!("not-array"))["error"]
            .as_str()
            .unwrap()
            .contains("must be an array"));
        assert!(
            sanitize_proxy_pool(&json!([{"url": "socks5://1.2.3.4:1080"}]))["error"]
                .as_str()
                .unwrap()
                .contains("http/https only")
        );
        assert!(
            sanitize_proxy_pool(&json!([{"url": "http://p:8080", "password": "only"}]))["error"]
                .as_str()
                .unwrap()
                .contains("username is required")
        );
        assert!(
            sanitize_proxy_pool(&json!([{"url": "http://p:8080", "scope": "invalid"}]))["error"]
                .as_str()
                .unwrap()
                .contains("scope must be one of")
        );
        assert!(sanitize_proxy_pool(&json!([
            {"id": "same", "url": "http://a:80"},
            {"id": "same", "url": "http://b:80"},
        ]))["error"]
            .as_str()
            .unwrap()
            .contains("duplicate id"));

        // Credential injection & scrubbing
        let injected = inject_proxy_credential("http://proxy.one:8080", "usr@a:p/w").unwrap();
        assert_eq!(injected, "http://usr%40a:p%2Fw@proxy.one:8080");
        assert_eq!(
            inject_proxy_credential("http://proxy.one:8080", ":pw"),
            None
        );
        assert_eq!(
            scrub_secret("token=sec123 and tok2", &["sec123".into(), "".into()]),
            "token=*** and tok2"
        );

        // Pool outcome health cooldown & recovery
        let o1 = pool_note_outcome_update(None, false, None, 100.0);
        assert_eq!(o1["marked_unhealthy"], false);
        let o2 = pool_note_outcome_update(Some(&o1["health"]), false, None, 101.0);
        assert_eq!(o2["marked_unhealthy"], true);
        assert_eq!(o2["health"]["cooldown_until"], 161.0);
        let o3 = pool_note_outcome_update(Some(&o2["health"]), true, Some(50.0), 170.0);
        assert_eq!(o3["recovered"], true);
        assert_eq!(o3["health"]["fails"], 0);
        assert_eq!(o3["health"]["ewma_ms"], 50.0);

        // Bypass domains sanitization & matching
        let bp = sanitize_bypass_domains(&json!([
            "*.Corp.Internal",
            ".corp.internal.",
            "https://Exact.Host:8443/x",
            "10.0.0.1",
            "[::1]",
            "",
        ]));
        assert_eq!(bp["error"], "");
        assert_eq!(
            bp["values"],
            json!([".corp.internal", "exact.host", "10.0.0.1", "::1"])
        );
        assert!(host_matches_bypass("svc.corp.internal.", &bp["values"]));
        assert!(host_matches_bypass("corp.internal", &bp["values"]));
        assert!(host_matches_bypass("exact.host", &bp["values"]));
        assert!(!host_matches_bypass("sub.exact.host", &bp["values"]));

        assert!(sanitize_bypass_domains(&json!(["*.10.0.0.1"]))["error"]
            .as_str()
            .unwrap()
            .contains("IP addresses cannot use suffix"));
        assert!(sanitize_bypass_domains(&json!(["bad_label.com"]))["error"]
            .as_str()
            .unwrap()
            .contains("invalid hostname"));

        // describe_proxy_route priority order
        assert_eq!(
            describe_proxy_route(
                "a.com",
                "http://p:80",
                "us",
                false,
                false,
                false,
                false,
                false,
                false,
                false
            ),
            json!({"routeId": "pool:us", "routeMode": "proxy", "decisionReason": "proxy_pool", "poolId": "us"})
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", true, false, false, false, false, false, true)
                ["decisionReason"],
            "local_bypass"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, true, false, false, false, false, true)
                ["decisionReason"],
            "registered_bypass"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, false, true, false, false, false, true)
                ["decisionReason"],
            "configured_bypass"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, false, false, true, false, false, true)
                ["decisionReason"],
            "environment_bypass"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, false, false, false, true, false, true)
                ["decisionReason"],
            "adaptive_direct"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, false, false, false, false, true, true)
                ["decisionReason"],
            "adaptive_or_default_direct"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, false, false, false, false, false, true)
                ["routeMode"],
            "proxy"
        );
        assert_eq!(
            describe_proxy_route("a.com", "", "", false, false, false, false, false, false, false)
                ["decisionReason"],
            "no_proxy_configured"
        );
    }

    #[test]
    fn origin_key_route_ranking_fabric_observations_and_relay_settings() {
        assert_eq!(
            origin_key("wss://API.Example.com/v1"),
            "https://api.example.com:443"
        );
        assert_eq!(
            origin_key("ws://example.com:8080/s"),
            "http://example.com:8080"
        );
        assert_eq!(
            origin_key("https://[2001:db8::1]/x"),
            "https://[2001:db8::1]:443"
        );
        assert_eq!(origin_key("ftp://files.example.com"), "");

        // Preferred route kept when within 1.25x hysteresis of faster route with equal quality
        let routes = json!([
            {"route_id": "r-fast", "priority": 1},
            {"route_id": "r-pref", "priority": 2},
            {"route_id": "r-bad", "priority": 0},
        ]);
        let health = json!({
            "r-fast": {"quality": 2, "ewma_ms": 100.0},
            "r-pref": {"quality": 2, "ewma_ms": 120.0},
            "r-bad": {"quality": 0, "ewma_ms": 50.0},
        });
        let ranked = rank_route_ids(&routes, &health, "r-pref");
        assert_eq!(ranked["preferred"], "r-pref");
        assert_eq!(ranked["ordered"], json!(["r-pref", "r-fast", "r-bad"]));

        // Preferred route dropped when latency exceeds 1.25x hysteresis
        let slow_health = json!({
            "r-fast": {"quality": 2, "ewma_ms": 100.0},
            "r-pref": {"quality": 2, "ewma_ms": 140.0},
            "r-bad": {"quality": 0, "ewma_ms": 50.0},
        });
        let ranked2 = rank_route_ids(&routes, &slow_health, "r-pref");
        assert_eq!(ranked2["preferred"], "r-fast");

        let route_summary = network_routes_status_summary(&json!({
            "routes": {
                "https://api.example.com:443": {
                    "direct": {"healthy": true, "ewma_ms": 42.3, "failures": 0},
                    "proxy:slow": {"healthy": true, "ewma_ms": 180.0, "failures": 1},
                    "proxy:fast": {"healthy": true, "ewma_ms": 90.0, "failures": 0},
                }
            },
            "preferred": {
                "https://api.example.com:443": "proxy:fast",
            }
        }));
        assert_eq!(route_summary["enabled"], true);
        let host_entry = &route_summary["hosts"]["https://api.example.com:443"];
        assert_eq!(host_entry["decision"], "proxy");
        assert_eq!(host_entry["direct_ms"], 42.3);
        assert_eq!(host_entry["proxy_ms"], 90.0);
        assert_eq!(host_entry["direct_fails"], 0);
        assert_eq!(host_entry["proxy_fails"], 0);

        // export_fabric_observations covers all 6 states and deduplicates per origin preferring reachable
        let obs = export_fabric_observations(
            &json!([
                {
                    "origin": "https://api.example.com:443",
                    "has_success": false,
                    "consecutive_failures": 2,
                    "last_failure": 1005.0,
                },
                {
                    "origin": "https://api.example.com:443",
                    "has_success": true,
                    "consecutive_failures": 0,
                    "circuit_until": 900.0,
                    "ewma_ms": 45.67,
                    "last_success": 1000.0,
                    "samples": 3,
                    "request_revision": 2,
                },
                {
                    "origin": "https://policy.example.com:443",
                    "failure_kind": "policy_blocked",
                    "consecutive_failures": 1,
                    "last_failure": 1010.0,
                },
                {
                    "origin": "https://auth.example.com:443",
                    "failure_kind": "proxy_auth",
                    "consecutive_failures": 1,
                },
                {
                    "origin": "http://degraded.example.com:80",
                    "has_success": true,
                    "consecutive_failures": 1,
                },
                {
                    "origin": "https://down.example.com:443",
                    "has_success": false,
                    "consecutive_failures": 2,
                },
                {
                    "origin": "https://fresh.example.com:443",
                    "has_success": false,
                    "consecutive_failures": 0,
                },
            ]),
            "node-home",
            60.0,
            1020.0,
            1_700_000_000.0,
        );
        assert_eq!(obs.len(), 6);
        assert_eq!(obs[0]["target"], "https://api.example.com:443");
        assert_eq!(obs[0]["source_node_id"], "node-home");
        assert_eq!(obs[0]["state"], "reachable");
        assert_eq!(obs[0]["evidence_source"], "real_request");
        assert_eq!(obs[0]["latency_ms"], 45.7);
        assert_eq!(obs[1]["state"], "policy_denied");
        assert_eq!(obs[2]["state"], "auth_required");
        assert_eq!(obs[3]["state"], "degraded");
        assert_eq!(obs[3]["protocol"], "http");
        assert_eq!(obs[4]["state"], "unavailable");
        assert_eq!(obs[5]["state"], "unknown");

        // merge_relay_settings applies defaults, file overrides, and env overrides
        let merged = merge_relay_settings(
            &json!({"signup_enabled": true, "signup_welcome_credit_micro": 5000, "billing_enabled": true}),
            Some(false),
            Some(true),
        );
        assert_eq!(merged["signup_enabled"], true);
        assert_eq!(merged["signup_welcome_credit_micro"], 5000);
        assert_eq!(merged["billing_enabled"], false);
        assert_eq!(merged["model_relay_enabled"], true);
    }
}
