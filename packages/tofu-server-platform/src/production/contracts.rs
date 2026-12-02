#![forbid(unsafe_code)]
//! Media-neutral content contracts (`lib/production/contracts.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{
    compact_ws, payload_obj, py_int, py_str, py_str_or_empty, py_truthy,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

const FINDING_SEVERITIES: &[&str] = &["blocker", "major", "minor"];
const CREATIVE_MODES: &[&str] = &["standard", "director"];
const DEFAULT_CREATIVE_MODE: &str = "director";
const MEDIA_QUERY_KINDS: &[&str] = &["image", "video", "gif", "webpage"];

fn source_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^S\d+$").expect("valid source id regex"))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.contracts.normalise_creative_mode" => op_normalise_creative_mode(payload),
        "production.contracts.normalise_source_ids" => op_normalise_source_ids(payload),
        "production.contracts.normalise_narrative_core" => op_normalise_narrative_core(payload),
        "production.contracts.normalise_asset_briefs" => op_normalise_asset_briefs(payload),
        "production.contracts.normalise_media_queries" => op_normalise_media_queries(payload),
        "production.contracts.normalise_findings" => op_normalise_findings(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn op_normalise_creative_mode(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let default_str = py_str_or_empty(obj.get("default"));
    let default_raw = if default_str.is_empty() {
        DEFAULT_CREATIVE_MODE.to_string()
    } else {
        default_str
    };
    let mut fallback = default_raw.trim().to_lowercase();
    if !CREATIVE_MODES.contains(&fallback.as_str()) {
        fallback = DEFAULT_CREATIVE_MODE.to_string();
    }
    let mode = py_str_or_empty(obj.get("value")).trim().to_lowercase();
    let chosen = if CREATIVE_MODES.contains(&mode.as_str()) {
        mode
    } else {
        fallback
    };
    Ok(Value::String(chosen))
}

fn op_normalise_source_ids(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let cap = py_int(obj.get("limit"), 6).max(0) as usize;
    if cap == 0 {
        return Ok(Value::Array(Vec::new()));
    }
    let Some(values) = obj.get("raw").and_then(Value::as_array) else {
        return Ok(Value::Array(Vec::new()));
    };
    let allowed: HashSet<String> = obj
        .get("valid_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(py_str).collect())
        .unwrap_or_default();
    let re = source_id_re();
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let sid = py_str_or_empty(Some(value)).trim().to_uppercase();
        if !re.is_match(&sid) {
            continue;
        }
        if !allowed.is_empty() && !allowed.contains(&sid) {
            continue;
        }
        if !out.contains(&sid) {
            out.push(sid);
        }
        if out.len() >= cap {
            break;
        }
    }
    Ok(Value::Array(out.into_iter().map(Value::String).collect()))
}

fn op_normalise_narrative_core(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let roles: Vec<String> = obj
        .get("allowed_roles")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(py_str).collect())
        .unwrap_or_default();
    let fallback_role = py_str_or_empty(obj.get("fallback_role"));
    let fallback_why = py_str_or_empty(obj.get("fallback_why"));
    let mut role = py_str_or_empty(obj.get("narrative_role"))
        .trim()
        .to_lowercase();
    if !roles.iter().any(|r| r == &role) {
        if roles.iter().any(|r| r == &fallback_role) {
            role = fallback_role;
        } else {
            role = roles.first().cloned().unwrap_or_default();
        }
    }
    let why_raw = compact_ws(&py_str_or_empty(obj.get("narrative_why")), 280);
    let why = if why_raw.is_empty() {
        compact_ws(&fallback_why, 280)
    } else {
        why_raw
    };
    Ok(json!({
        "narrative_role": role,
        "narrative_why": why,
    }))
}

fn op_normalise_asset_briefs(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let roles: Vec<String> = obj
        .get("allowed_roles")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(py_str).collect())
        .unwrap_or_default();
    let fallback_role = py_str_or_empty(obj.get("fallback_role"));
    let fallback = if roles.iter().any(|r| r == &fallback_role) {
        fallback_role
    } else {
        roles.last().cloned().unwrap_or_default()
    };
    let cap = py_int(obj.get("max_items"), 3).max(0) as usize;
    let prompt_limit = py_int(obj.get("prompt_limit"), 1200).max(0) as usize;
    let mut out: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();
    let Some(raw) = obj.get("raw").and_then(Value::as_array) else {
        return Ok(json!({"items": out, "warnings": warnings}));
    };
    if cap == 0 {
        return Ok(json!({"items": out, "warnings": warnings}));
    }
    for item in raw {
        let Some(map) = item.as_object() else {
            continue;
        };
        let prompt = compact_ws(&py_str_or_empty(map.get("prompt")), prompt_limit);
        if prompt.is_empty() {
            continue;
        }
        let mut role = py_str_or_empty(map.get("role")).trim().to_lowercase();
        if !roles.iter().any(|r| r == &role) {
            warnings.push(json!({"role": role, "fallback": fallback}));
            role = fallback.clone();
        }
        let mut brief = Map::new();
        brief.insert("role".to_string(), Value::String(role));
        brief.insert("prompt".to_string(), Value::String(prompt));
        let st_src = match map.get("semantic_target") {
            Some(v) if py_truthy(v) => Some(v),
            _ => map.get("supports"),
        };
        let semantic_target = compact_ws(&py_str_or_empty(st_src), 280);
        if !semantic_target.is_empty() {
            brief.insert(
                "semantic_target".to_string(),
                Value::String(semantic_target),
            );
        }
        out.push(Value::Object(brief));
        if out.len() >= cap {
            break;
        }
    }
    Ok(json!({"items": out, "warnings": warnings}))
}

fn op_normalise_media_queries(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let cap = py_int(obj.get("max_items"), 4).max(0) as usize;
    let mut out: Vec<Value> = Vec::new();
    let Some(raw) = obj.get("raw").and_then(Value::as_array) else {
        return Ok(Value::Array(out));
    };
    if cap == 0 {
        return Ok(Value::Array(out));
    }
    for item in raw {
        let Some(map) = item.as_object() else {
            continue;
        };
        let query = compact_ws(&py_str_or_empty(map.get("query")), 500);
        let st_src = match map.get("semantic_target") {
            Some(v) if py_truthy(v) => Some(v),
            _ => map.get("must_show"),
        };
        let semantic_target = compact_ws(&py_str_or_empty(st_src), 280);
        if query.is_empty() || semantic_target.is_empty() {
            continue;
        }
        let raw_kind = py_str_or_empty(map.get("kind"));
        let mut kind = if raw_kind.is_empty() {
            "image".to_string()
        } else {
            raw_kind.trim().to_lowercase()
        };
        if !MEDIA_QUERY_KINDS.contains(&kind.as_str()) {
            kind = "image".to_string();
        }
        let mut req = Map::new();
        req.insert("kind".to_string(), Value::String(kind));
        req.insert("query".to_string(), Value::String(query));
        req.insert(
            "semantic_target".to_string(),
            Value::String(semantic_target),
        );
        let source_url = compact_ws(&py_str_or_empty(map.get("source_url")), 4096);
        if source_url.starts_with("https://") || source_url.starts_with("http://") {
            req.insert("source_url".to_string(), Value::String(source_url));
        }
        let license_hint = compact_ws(&py_str_or_empty(map.get("license_hint")), 160);
        if !license_hint.is_empty() {
            req.insert("license_hint".to_string(), Value::String(license_hint));
        }
        out.push(Value::Object(req));
        if out.len() >= cap {
            break;
        }
    }
    Ok(Value::Array(out))
}

fn op_normalise_findings(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let allowed: HashSet<String> = obj
        .get("valid_checks")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(py_str).collect())
        .unwrap_or_default();
    let mut out: Vec<Value> = Vec::new();
    let Some(raw) = obj.get("raw").and_then(Value::as_array) else {
        return Ok(Value::Array(out));
    };
    for item in raw {
        let Some(map) = item.as_object() else {
            continue;
        };
        let issue = compact_ws(&py_str_or_empty(map.get("issue")), 400);
        if issue.is_empty() {
            continue;
        }
        let mut check = py_str_or_empty(map.get("check"));
        if !allowed.is_empty() && !allowed.contains(&check) {
            check.clear();
        }
        let sev_raw = py_str_or_empty(map.get("severity"));
        let mut severity = if sev_raw.is_empty() {
            "minor".to_string()
        } else {
            sev_raw.trim().to_lowercase()
        };
        if !FINDING_SEVERITIES.contains(&severity.as_str()) {
            severity = "minor".to_string();
        }
        out.push(json!({
            "check": check,
            "element": compact_ws(&py_str_or_empty(map.get("element")), 200),
            "issue": issue,
            "severity": severity,
            "fix": compact_ws(&py_str_or_empty(map.get("fix")), 400),
        }));
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contracts_roundtrip() {
        let m = dispatch(
            "production.contracts.normalise_creative_mode",
            &json!({"value": "unknown", "default": "standard"}),
        )
        .unwrap();
        assert_eq!(m, json!("standard"));

        let sids = dispatch(
            "production.contracts.normalise_source_ids",
            &json!({"raw": ["S2", "bad", "S2", "S1"], "valid_ids": ["S1", "S2"], "limit": 6}),
        )
        .unwrap();
        assert_eq!(sids, json!(["S2", "S1"]));

        let core = dispatch(
            "production.contracts.normalise_narrative_core",
            &json!({
                "narrative_role": "invented",
                "narrative_why": "  prove   it  ",
                "allowed_roles": ["hook", "evidence"],
                "fallback_role": "evidence",
                "fallback_why": "Ground the claim."
            }),
        )
        .unwrap();
        assert_eq!(
            core,
            json!({"narrative_role": "evidence", "narrative_why": "prove it"})
        );
    }
}
