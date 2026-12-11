//! Browser Bridge protocol version and strict capability negotiation (`packages/tofu-browser/src`).

use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::error::BrowserError;

pub const PROTOCOL_VERSION: i64 = 2;

pub const ALL_CAPABILITIES: &[&str] = &[
    "click",
    "cookie_match",
    "cookie_presence",
    "deep_collect",
    "devtools_console",
    "downloads",
    "execute",
    "file_export",
    "fill",
    "frame_authority",
    "iframes",
    "js_debugger",
    "navigate",
    "network_body",
    "network_capture",
    "press",
    "read",
    "research_hints",
    "research_origin_guard",
    "screenshot",
    "scroll",
    "select",
    "snapshot",
    "tabs",
    "upload",
    "wait",
];

pub const RESEARCH_CAPABILITIES: &[&str] =
    &["deep_collect", "network_body", "research_origin_guard"];

pub fn is_known_capability(cap: &str) -> bool {
    ALL_CAPABILITIES.binary_search(&cap).is_ok()
}

pub fn normalize_protocol_version(val: Option<&Value>) -> Result<i64, BrowserError> {
    let err = || {
        BrowserError::protocol_rejected(format!("Browser protocol {PROTOCOL_VERSION} is required"))
    };
    let v = match val {
        Some(Value::Bool(_)) | None | Some(Value::Null) => return Err(err()),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f as i64
                } else {
                    return Err(err());
                }
            } else {
                return Err(err());
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| err())?,
        _ => return Err(err()),
    };
    if v != PROTOCOL_VERSION {
        return Err(err());
    }
    Ok(v)
}

pub fn normalize_capabilities(
    values: Option<&Value>,
    protocol_version: Option<&Value>,
) -> Result<Vec<String>, BrowserError> {
    normalize_protocol_version(protocol_version)?;
    let arr = match values {
        Some(Value::Array(items)) => items,
        _ => {
            return Err(BrowserError::protocol_rejected(
                "Browser capabilities must be an array",
            ))
        }
    };
    let mut normalized = BTreeSet::new();
    let mut unknown = BTreeSet::new();
    for item in arr {
        let s = match item {
            Value::String(st) => st.trim().to_owned(),
            Value::Null => "None".to_owned(),
            Value::Bool(b) => {
                if *b {
                    "True".to_owned()
                } else {
                    "False".to_owned()
                }
            }
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        };
        if s.is_empty() {
            continue;
        }
        if is_known_capability(&s) {
            normalized.insert(s);
        } else {
            unknown.insert(s);
        }
    }
    if !unknown.is_empty() {
        let joined: Vec<String> = unknown.into_iter().collect();
        return Err(BrowserError::protocol_rejected(format!(
            "Unknown browser capabilities: {}",
            joined.join(", ")
        )));
    }
    Ok(normalized.into_iter().collect())
}

pub fn client_protocol_snapshot(
    client_id: &str,
    row: Option<&Value>,
) -> Result<Value, BrowserError> {
    let cid = client_id.trim();
    if cid.is_empty() {
        return Ok(json!({
            "client_id": "",
            "protocol_version": 0,
            "capabilities": [],
            "profile": "",
        }));
    }
    let obj = match row {
        Some(Value::Object(m)) if !m.is_empty() => m,
        _ => {
            return Ok(json!({
                "client_id": "",
                "protocol_version": 0,
                "capabilities": [],
                "profile": "",
            }));
        }
    };
    let version = obj
        .get("protocol_version")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let version_val = Value::Number(version.into());
    let caps = normalize_capabilities(obj.get("capabilities"), Some(&version_val))?;
    let profile = obj
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(json!({
        "client_id": cid,
        "protocol_version": version,
        "capabilities": caps,
        "profile": profile,
    }))
}

pub fn check_capabilities(info: &Value, required: &[String]) -> Result<(), BrowserError> {
    let available: BTreeSet<String> = info
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut missing = BTreeSet::new();
    for req in required {
        if !available.contains(req) {
            missing.insert(req.clone());
        }
    }
    if !missing.is_empty() {
        let client_id = info.get("client_id").and_then(Value::as_str).unwrap_or("");
        let version = info
            .get("protocol_version")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return Err(BrowserError::upgrade_required(
            missing.into_iter().collect(),
            client_id,
            version,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_and_caps() {
        assert_eq!(normalize_protocol_version(Some(&json!(2))).unwrap(), 2);
        assert!(normalize_protocol_version(Some(&json!(1))).is_err());
        assert!(normalize_protocol_version(Some(&json!(true))).is_err());
        let caps = normalize_capabilities(Some(&json!(["read", "tabs", "read"])), Some(&json!(2)))
            .unwrap();
        assert_eq!(caps, vec!["read".to_owned(), "tabs".to_owned()]);
        assert!(normalize_capabilities(Some(&json!(["bogus"])), Some(&json!(2))).is_err());
    }
}
