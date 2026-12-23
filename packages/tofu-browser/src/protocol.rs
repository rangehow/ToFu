//! Browser Bridge protocol version and strict capability negotiation (`packages/tofu-browser/src`).

use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::error::BrowserError;

pub const PROTOCOL_VERSION: i64 = 2;

pub const ALL_CAPABILITIES: &[&str] = &[
    "batch",
    "click",
    "cookie_match",
    "cookie_presence",
    "deep_collect",
    "devtools_console",
    "dialog",
    "downloads",
    "drag",
    "execute",
    "file_export",
    "fill",
    "form_inspect",
    "frame_authority",
    "hover",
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
    "shadow_dom",
    "snapshot",
    "snapshot_identity",
    "som_overlay",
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
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= (i64::MIN as f64)
                    && f <= (i64::MAX as f64)
                {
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
    fn protocol_version_requires_exact_v2_and_rejects_other_types() {
        assert_eq!(normalize_protocol_version(Some(&json!(2))).unwrap(), 2);
        assert_eq!(normalize_protocol_version(Some(&json!(2.0))).unwrap(), 2);
        assert_eq!(normalize_protocol_version(Some(&json!(" 2 "))).unwrap(), 2);

        for invalid in [
            None,
            Some(Value::Null),
            Some(json!(1)),
            Some(json!(3)),
            Some(json!(true)),
            Some(json!("two")),
            Some(json!([2])),
            Some(json!({"v": 2})),
        ] {
            let err = normalize_protocol_version(invalid.as_ref()).unwrap_err();
            assert_eq!(err.error_type, "BrowserProtocolRejected");
            assert_eq!(err.message, "Browser protocol 2 is required");
        }
    }

    #[test]
    fn capabilities_dedup_sort_and_reject_unknown_or_non_array() {
        assert!(ALL_CAPABILITIES.windows(2).all(|w| w[0] < w[1]));
        for cap in RESEARCH_CAPABILITIES {
            assert!(is_known_capability(cap), "missing research cap {cap}");
        }
        assert!(!is_known_capability("nonexistent_cap"));

        let caps = normalize_capabilities(
            Some(&json!([" tabs ", "read", "", "read", "click"])),
            Some(&json!(2)),
        )
        .unwrap();
        assert_eq!(caps, vec!["click", "read", "tabs"]);

        let non_arr = normalize_capabilities(Some(&json!("read")), Some(&json!(2))).unwrap_err();
        assert_eq!(non_arr.error_type, "BrowserProtocolRejected");
        assert_eq!(non_arr.message, "Browser capabilities must be an array");

        let unknown = normalize_capabilities(
            Some(&json!(["read", "zebra", "alpha", 9, true, null])),
            Some(&json!(2)),
        )
        .unwrap_err();
        assert_eq!(unknown.error_type, "BrowserProtocolRejected");
        assert_eq!(
            unknown.message,
            "Unknown browser capabilities: 9, None, True, alpha, zebra"
        );

        let bad_ver = normalize_capabilities(Some(&json!(["read"])), Some(&json!(1))).unwrap_err();
        assert_eq!(bad_ver.error_type, "BrowserProtocolRejected");
        assert_eq!(bad_ver.message, "Browser protocol 2 is required");
    }

    #[test]
    fn client_protocol_snapshot_and_check_capabilities_report_upgrade_required() {
        let empty = client_protocol_snapshot("   ", Some(&json!({"protocol_version": 2}))).unwrap();
        assert_eq!(
            empty,
            json!({"client_id": "", "protocol_version": 0, "capabilities": [], "profile": ""})
        );
        let no_row = client_protocol_snapshot("c1", None).unwrap();
        assert_eq!(no_row["protocol_version"], 0);

        let snap = client_protocol_snapshot(
            " dev-1 ",
            Some(&json!({
                "protocol_version": 2,
                "capabilities": ["tabs", "read", "tabs"],
                "profile": "Work",
            })),
        )
        .unwrap();
        assert_eq!(
            snap,
            json!({
                "client_id": "dev-1",
                "protocol_version": 2,
                "capabilities": ["read", "tabs"],
                "profile": "Work",
            })
        );

        assert_eq!(
            check_capabilities(&snap, &["read".into(), "tabs".into()]).unwrap(),
            ()
        );

        let upgrade =
            check_capabilities(&snap, &["screenshot".into(), "click".into(), "read".into()])
                .unwrap_err();
        assert_eq!(upgrade.error_type, "BrowserUpgradeRequired");
        let extra = upgrade.extra.as_ref().unwrap();
        assert_eq!(
            extra.missing.as_deref(),
            Some(&["click".to_owned(), "screenshot".to_owned()][..])
        );
        assert_eq!(extra.client_id.as_deref(), Some("dev-1"));
        assert_eq!(extra.protocol_version, Some(2));
        assert_eq!(
            upgrade.to_response_map()["missing"],
            json!(["click", "screenshot"])
        );

        let bad_snap = client_protocol_snapshot(
            "dev-1",
            Some(&json!({"protocol_version": 1, "capabilities": ["read"]})),
        )
        .unwrap_err();
        assert_eq!(bad_snap.error_type, "BrowserProtocolRejected");
        assert_eq!(bad_snap.message, "Browser protocol 2 is required");

        // Fractional float versions must be rejected instead of truncating to 2.
        assert!(normalize_protocol_version(Some(&json!(2.5))).is_err());
        assert!(normalize_protocol_version(Some(&json!(2.99))).is_err());
        assert_eq!(normalize_protocol_version(Some(&json!(2.0))).unwrap(), 2);
    }

    #[test]
    fn extension_advertised_capabilities_are_all_known_to_protocol() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .unwrap();
        let bg = std::fs::read_to_string(root.join("browser_extension/background.js")).unwrap();
        let start = bg
            .find("const BROWSER_CAPABILITIES = [")
            .expect("BROWSER_CAPABILITIES declaration in background.js");
        let after = &bg[start..];
        let end = after
            .find("];")
            .expect("closing ]; for BROWSER_CAPABILITIES");
        let block = &after[..end];
        let mut caps = Vec::new();
        let mut rest = block;
        while let Some(open) = rest.find('\'') {
            let tail = &rest[open + 1..];
            let Some(close) = tail.find('\'') else {
                break;
            };
            caps.push(&tail[..close]);
            rest = &tail[close + 1..];
        }
        assert!(
            !caps.is_empty(),
            "parsed zero capabilities from background.js"
        );
        let unknown: Vec<&str> = caps
            .iter()
            .copied()
            .filter(|cap| !is_known_capability(cap))
            .collect();
        assert!(
            unknown.is_empty(),
            "background.js advertises capabilities unknown to protocol.rs: {unknown:?}"
        );
    }
}
