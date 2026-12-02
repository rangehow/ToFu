//! Provider headers sanitization, gateway profile validation/matching, and local credential contracts.

use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use url::Url;

use crate::error::{RpcError, RpcResult};

const FORBIDDEN_EXTRA_HEADERS: &[&str] = &[
    "authorization",
    "content-length",
    "cookie",
    "host",
    "proxy-authorization",
    "set-cookie",
    "transfer-encoding",
    "x-api-key",
];
const MAX_EXTRA_HEADERS: usize = 16;
const MAX_HEADER_VALUE_LEN: usize = 2048;
const CREDENTIAL_HEADER_MARKERS: &[&str] = &[
    "auth",
    "key",
    "token",
    "secret",
    "password",
    "cookie",
    "credential",
];

const GATEWAY_PROFILE_CONTRACT: &str = "tofu.gateway-profile/v1";
const LOCAL_CREDENTIAL_CONTRACT: &str = "tofu.local-credential/v1";

fn header_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[!#$%&'*+.^_`|~0-9A-Za-z-]+$").expect("valid regex"))
}

pub fn is_credential_header(name: &str) -> bool {
    let lowered = name.trim().to_lowercase();
    CREDENTIAL_HEADER_MARKERS
        .iter()
        .any(|m| lowered.contains(m))
}

fn is_forbidden_header(lowered: &str) -> bool {
    FORBIDDEN_EXTRA_HEADERS.contains(&lowered)
}

pub fn op_is_credential_header(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(is_credential_header(name)))
}

pub fn op_split_header_secrecy(payload: &Value) -> RpcResult<Value> {
    let mut envelope = Map::new();
    let mut connection = Map::new();
    if let Some(headers) = payload.get("headers").and_then(Value::as_object) {
        for (name, val) in headers {
            let lowered = name.trim().to_lowercase();
            let vstr = match val {
                Value::String(s) => s.clone(),
                Value::Null => "None".to_owned(),
                Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
                _ => val.to_string(),
            };
            if is_credential_header(name) || is_forbidden_header(&lowered) {
                envelope.insert(name.clone(), Value::String(vstr));
            } else {
                connection.insert(name.clone(), Value::String(vstr));
            }
        }
    }
    Ok(json!({
        "envelope": Value::Object(envelope),
        "connection": Value::Object(connection),
    }))
}

pub fn op_merge_header_layers(payload: &Value) -> RpcResult<Value> {
    let layers = payload
        .get("layers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut effective: IndexMap<String, (String, Value)> = IndexMap::new();
    for layer in layers {
        let Some(obj) = layer.as_object() else {
            continue;
        };
        for (name, val) in obj {
            let key = if name.is_ascii() {
                name.to_ascii_lowercase()
            } else {
                name.clone()
            };
            effective.insert(key, (name.clone(), val.clone()));
        }
    }
    let mut out = Map::new();
    for (_k, (name, val)) in effective {
        out.insert(name, val);
    }
    Ok(Value::Object(out))
}

fn py_repr_str(s: &str) -> String {
    if !s.contains('\'') {
        format!("'{s}'")
    } else if !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

pub fn op_sanitise_extra_headers(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    if raw.is_null() {
        return Ok(json!({"clean": {}, "error": Value::Null}));
    }
    let Some(obj) = raw.as_object() else {
        return Ok(json!({"clean": {}, "error": "`extra_headers` must be an object"}));
    };
    if obj.is_empty() {
        return Ok(json!({"clean": {}, "error": Value::Null}));
    }
    if obj.len() > MAX_EXTRA_HEADERS {
        return Ok(json!({
            "clean": {},
            "error": format!("`extra_headers` has too many entries (max {MAX_EXTRA_HEADERS})"),
        }));
    }
    let mut clean = Map::new();
    for (name, val) in obj {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(json!({
                "clean": Value::Object(clean),
                "error": "`extra_headers` keys must be non-empty strings",
            }));
        }
        if is_forbidden_header(&trimmed.to_lowercase()) {
            let forbidden_repr: Vec<String> = FORBIDDEN_EXTRA_HEADERS
                .iter()
                .map(|s| format!("'{s}'"))
                .collect();
            return Ok(json!({
                "clean": Value::Object(clean),
                "error": format!(
                    "`extra_headers[{}]` is reserved; forbidden names: [{}]",
                    py_repr_str(name),
                    forbidden_repr.join(", ")
                ),
            }));
        }
        let normalized_value = match val {
            Value::String(s) => s.clone(),
            Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
            Value::Number(n) => n.to_string(),
            _ => {
                return Ok(json!({
                    "clean": Value::Object(clean),
                    "error": format!(
                        "`extra_headers[{}]` must be a scalar (string/number/bool)",
                        py_repr_str(name)
                    ),
                }));
            }
        };
        if normalized_value.chars().count() > MAX_HEADER_VALUE_LEN {
            return Ok(json!({
                "clean": Value::Object(clean),
                "error": format!(
                    "`extra_headers[{}]` value too long (max {MAX_HEADER_VALUE_LEN})",
                    py_repr_str(name)
                ),
            }));
        }
        clean.insert(trimmed.to_owned(), Value::String(normalized_value));
    }
    Ok(json!({"clean": Value::Object(clean), "error": Value::Null}))
}

// ── Gateway profiles ───────────────────────────────────────────────────────

const KNOWN_GATEWAY_TRAITS: &[&str] = &[
    "blocked_term_sanitize",
    "anthropic_claude_tool_name_budget_bytes",
    "claude_cache_multipliers",
    "image_generation_api",
    "anthropic_system_identity",
    "working_directory_header",
];

pub fn validate_gateway_trait(name: &str, value: &Value) -> bool {
    match name {
        "blocked_term_sanitize" => value.as_bool() == Some(true),
        "anthropic_claude_tool_name_budget_bytes" => {
            !value.is_boolean() && value.as_i64().map(|n| n > 0).unwrap_or(false)
        }
        "claude_cache_multipliers" => {
            let Some(obj) = value.as_object() else {
                return false;
            };
            if obj.is_empty() {
                return false;
            }
            let allowed: HashSet<&str> =
                HashSet::from(["cacheWriteMul", "cacheWrite1hMul", "cacheReadMul"]);
            obj.iter().all(|(k, v)| {
                allowed.contains(k.as_str())
                    && !v.is_boolean()
                    && v.as_f64()
                        .map(|f| f.is_finite() && f >= 0.0)
                        .unwrap_or(false)
            })
        }
        "image_generation_api" => value.as_str() == Some("friday_async"),
        "anthropic_system_identity" => {
            let Some(obj) = value.as_object() else {
                return false;
            };
            if obj.len() != 2 {
                return false;
            }
            let Some(text) = obj.get("text").and_then(Value::as_str) else {
                return false;
            };
            let Some(prefix) = obj.get("accepted_prefix").and_then(Value::as_str) else {
                return false;
            };
            !text.trim().is_empty()
                && !prefix.trim().is_empty()
                && text.to_lowercase().starts_with(&prefix.to_lowercase())
        }
        "working_directory_header" => value
            .as_str()
            .map(|s| header_name_re().is_match(s))
            .unwrap_or(false),
        _ => false,
    }
}

pub fn op_validate_gateway_trait(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let val = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::Bool(validate_gateway_trait(name, val)))
}

fn parse_string_list(
    obj: &Map<String, Value>,
    field: &str,
    source: &str,
) -> RpcResult<Vec<String>> {
    let Some(val) = obj.get(field) else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err(RpcError::value_error(format!(
            "{source}: {field} must be a list of non-empty strings"
        )));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(RpcError::value_error(format!(
                "{source}: {field} must be a list of non-empty strings"
            )));
        };
        if s.is_empty() {
            return Err(RpcError::value_error(format!(
                "{source}: {field} must be a list of non-empty strings"
            )));
        }
        out.push(s.to_lowercase());
    }
    Ok(out)
}

pub fn op_parse_gateway_profile(payload: &Value) -> RpcResult<Value> {
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let Some(obj) = raw.as_object() else {
        return Err(RpcError::value_error(format!(
            "{source}: not a {GATEWAY_PROFILE_CONTRACT} document"
        )));
    };
    if obj.get("contract").and_then(Value::as_str) != Some(GATEWAY_PROFILE_CONTRACT) {
        return Err(RpcError::value_error(format!(
            "{source}: not a {GATEWAY_PROFILE_CONTRACT} document"
        )));
    }
    let Some(profile_id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(RpcError::value_error(format!(
            "{source}: id must be a non-empty string"
        )));
    };
    let Some(raw_traits) = obj.get("traits").and_then(Value::as_object) else {
        return Err(RpcError::value_error(format!(
            "{source}: traits must be an object"
        )));
    };
    let mut traits = Map::new();
    let mut skipped: Vec<String> = Vec::new();
    for (name, val) in raw_traits {
        if KNOWN_GATEWAY_TRAITS.contains(&name.as_str()) && validate_gateway_trait(name, val) {
            traits.insert(name.clone(), val.clone());
        } else {
            skipped.push(name.clone());
        }
    }
    let hosts = parse_string_list(obj, "hosts", source)?;
    let provider_ids = parse_string_list(obj, "provider_ids", source)?;
    Ok(json!({
        "profile": {
            "id": profile_id,
            "hosts": hosts,
            "provider_ids": provider_ids,
            "traits": Value::Object(traits),
            "source": source,
        },
        "skipped_traits": skipped,
    }))
}

fn host_matches(host: &str, patterns: &[Value]) -> bool {
    patterns.iter().filter_map(Value::as_str).any(|p| {
        if let Some(bare) = p.strip_prefix('.') {
            host == bare || host.ends_with(p)
        } else {
            host == p
        }
    })
}

fn provider_matches(provider_id: &str, patterns: &[Value]) -> bool {
    patterns.iter().filter_map(Value::as_str).any(|p| {
        if let Some(prefix) = p.strip_suffix('*') {
            provider_id.starts_with(prefix)
        } else {
            provider_id == p
        }
    })
}

fn extract_hostname(base_url: &str) -> String {
    if base_url.is_empty() {
        return String::new();
    }
    Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default()
}

pub fn op_gateway_trait(payload: &Value) -> RpcResult<Value> {
    let trait_name = payload.get("trait").and_then(Value::as_str).unwrap_or("");
    if !KNOWN_GATEWAY_TRAITS.contains(&trait_name) {
        return Err(RpcError::key_error(format!(
            "unknown gateway trait '{}'",
            trait_name
        )));
    }
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider_id = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let host = extract_hostname(base_url);
    let profiles = payload
        .get("profiles")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for profile in profiles {
        let Some(pobj) = profile.as_object() else {
            continue;
        };
        let Some(traits) = pobj.get("traits").and_then(Value::as_object) else {
            continue;
        };
        let Some(val) = traits.get(trait_name) else {
            continue;
        };
        let pids = pobj
            .get("provider_ids")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let hosts = pobj
            .get("hosts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if (!provider_id.is_empty() && provider_matches(&provider_id, pids))
            || (!host.is_empty() && host_matches(&host, hosts))
        {
            return Ok(val.clone());
        }
    }
    Ok(Value::Null)
}

// ── Local credentials ──────────────────────────────────────────────────────

pub fn op_parse_local_credential(payload: &Value) -> RpcResult<Value> {
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let Some(obj) = raw.as_object() else {
        return Err(RpcError::value_error(format!(
            "{source}: not a {LOCAL_CREDENTIAL_CONTRACT} document"
        )));
    };
    if obj.get("contract").and_then(Value::as_str) != Some(LOCAL_CREDENTIAL_CONTRACT) {
        return Err(RpcError::value_error(format!(
            "{source}: not a {LOCAL_CREDENTIAL_CONTRACT} document"
        )));
    }
    let fields = [
        "config_path",
        "field",
        "format",
        "template_key",
        "token_pattern",
    ];
    let mut vals: Map<String, Value> = Map::new();
    for f in fields {
        let Some(s) = obj.get(f).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(RpcError::value_error(format!(
                "{source}: ['config_path', 'field', 'format', 'template_key', 'token_pattern'] must be non-empty strings"
            )));
        };
        vals.insert(f.to_owned(), Value::String(s.to_owned()));
    }
    let fmt = vals["format"].as_str().unwrap_or("");
    if !matches!(fmt, "yaml" | "json") {
        return Err(RpcError::value_error(format!(
            "{source}: format must be one of ['json', 'yaml']"
        )));
    }
    let cli = obj.get("cli").and_then(Value::as_object);
    let command: Vec<String> = match cli.and_then(|c| c.get("command")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut parts = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
                    return Err(RpcError::value_error(format!(
                        "{source}: cli.command must be a list of non-empty strings"
                    )));
                };
                parts.push(s.to_owned());
            }
            parts
        }
        _ => {
            return Err(RpcError::value_error(format!(
                "{source}: cli.command must be a list of non-empty strings"
            )));
        }
    };
    let link = cli
        .and_then(|c| c.get("login_url_pattern"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(json!({
        "template_key": vals["template_key"],
        "config_path": vals["config_path"],
        "format": fmt,
        "field": vals["field"],
        "token_pattern": vals["token_pattern"],
        "cli_command": command,
        "login_url_pattern": link,
    }))
}

pub fn op_secret_envelope(payload: &Value) -> RpcResult<Value> {
    let api_key = payload.get("api_key").and_then(Value::as_str).unwrap_or("");
    let doc = json!({
        "format": "tofu.credential-secret/v1",
        "api_key": api_key,
        "oauth": "",
        "extra_headers": {},
    });
    Ok(Value::String(
        crate::token_counter::base_and_heuristic::py_json_dumps(&doc),
    ))
}
