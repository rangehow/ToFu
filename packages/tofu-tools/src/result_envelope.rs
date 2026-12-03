//! Bounded tool-result evidence and sparse model-delivery contracts.
//!
//! Mirrors `lib/tools/result_envelope.py`.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::json_exact::dump_python_json;
use crate::programmatic::MAX_OUTPUT_BYTES;
use crate::result_projections::{compact_text_field_value, load_text_field};

pub const TOOL_RESULT_CONTRACT_VERSION: &str = "tofu.tool-result/v2";
pub const TOOL_RESULT_EVIDENCE_CONTRACT_VERSION: &str = "tofu.tool-result-evidence/v1";

fn compact_json(value: &Value) -> String {
    dump_python_json(value, false, true)
}

fn nonnegative_int(value: Option<&Value>) -> u64 {
    let Some(v) = value else {
        return 0;
    };
    if let Some(u) = v.as_u64() {
        return u;
    }
    if let Some(i) = v.as_i64() {
        return i.max(0) as u64;
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            return f as u64;
        }
        return 0;
    }
    if let Some(s) = v.as_str() {
        if let Ok(i) = s.trim().parse::<i64>() {
            return i.max(0) as u64;
        }
    }
    0
}

fn valid_program_input_ref(r: &str) -> bool {
    let Some(hex_part) = r.strip_prefix("input_") else {
        return false;
    };
    hex_part.len() == 32
        && hex_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn validate_program_input_dict(value: &Value) -> Option<Map<String, Value>> {
    let obj = value.as_object()?;
    let keys_without_ret: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "retentionCoverage")
        .collect();
    let has_base = ["ref", "bytes", "sourceCoverage", "scope"]
        .iter()
        .all(|k| keys_without_ret.contains(k));
    if !has_base {
        return None;
    }
    let valid_key_set = match keys_without_ret.len() {
        4 => true,
        5 => keys_without_ret.contains(&"read"),
        6 => keys_without_ret.contains(&"read") && keys_without_ret.contains(&"jsonType"),
        _ => false,
    };
    if !valid_key_set {
        return None;
    }
    if let Some(rc) = obj.get("retentionCoverage") {
        if rc.as_str() != Some("complete") {
            return None;
        }
    }
    if obj.get("scope").and_then(Value::as_str) != Some("task_turn") {
        return None;
    }
    let ref_s = obj.get("ref")?.as_str()?;
    if !valid_program_input_ref(ref_s) {
        return None;
    }
    let bytes_val = obj.get("bytes")?;
    if bytes_val.is_boolean() {
        return None;
    }
    let received_bytes = bytes_val.as_i64()?;
    if !(0..=MAX_OUTPUT_BYTES as i64).contains(&received_bytes) {
        return None;
    }
    let source_coverage = obj.get("sourceCoverage")?.as_str()?;
    if !matches!(source_coverage, "unknown" | "complete") {
        return None;
    }
    let json_type = match obj.get("jsonType") {
        None => None,
        Some(Value::Null) => return None,
        Some(Value::String(s))
            if matches!(
                s.as_str(),
                "array" | "object" | "string" | "number" | "boolean" | "null"
            ) =>
        {
            Some(s.clone())
        }
        Some(_) => return None,
    };
    let read_expr = format!("tools.result({{\"ref\":\"{ref_s}\"}})");
    if let Some(read_val) = obj.get("read") {
        if read_val.as_str() != Some(read_expr.as_str()) {
            return None;
        }
    }
    let mut out = Map::new();
    out.insert("ref".into(), Value::String(ref_s.to_string()));
    out.insert("read".into(), Value::String(read_expr));
    out.insert("bytes".into(), Value::Number(received_bytes.into()));
    out.insert(
        "sourceCoverage".into(),
        Value::String(source_coverage.to_string()),
    );
    out.insert("retentionCoverage".into(), Value::String("complete".into()));
    out.insert("scope".into(), Value::String("task_turn".into()));
    if let Some(jt) = json_type {
        out.insert("jsonType".into(), Value::String(jt));
    }
    Some(out)
}

fn sparse_recovery_projection(recovery: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in recovery {
        if k == "observation" && v.as_str() == Some("new") {
            continue;
        }
        if k == "historicalRecovery" && v == &Value::Bool(false) {
            continue;
        }
        if k == "kind" && v.as_str() == Some("source") {
            continue;
        }
        if k == "arguments" {
            let empty = match v {
                Value::Null => true,
                Value::Object(m) => m.is_empty(),
                Value::Array(a) => a.is_empty(),
                Value::String(s) => s.is_empty(),
                Value::Bool(b) => !b,
                _ => false,
            };
            if empty {
                continue;
            }
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

pub fn model_projection(value: &Map<String, Value>) -> (String, &'static str) {
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("ok");
    let summary = value.get("summary").and_then(Value::as_str).unwrap_or("");
    let items: Vec<Value> = value
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let truncated = value
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if status == "ok" && !truncated {
        if items.is_empty() {
            return (summary.to_string(), "text");
        }
        if summary == "Tool returned a structured result." && items.len() == 1 {
            return (compact_json(&items[0]), "json_value");
        }
        if summary == format!("Tool returned {} items.", items.len()) {
            return (compact_json(&Value::Array(items)), "json_value");
        }
        let mut payload = Map::new();
        if !summary.is_empty() {
            payload.insert("summary".into(), Value::String(summary.to_string()));
        }
        if !items.is_empty() {
            payload.insert("items".into(), Value::Array(items));
        }
        return (compact_json(&Value::Object(payload)), "summary_items");
    }

    if status == "error" {
        let error = value.get("error").and_then(Value::as_object);
        let mut payload = Map::new();
        payload.insert("status".into(), Value::String("error".into()));
        let code = error
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let message = error
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let next_action = error
            .and_then(|e| e.get("next_action"))
            .and_then(Value::as_str)
            .or_else(|| {
                error
                    .and_then(|e| e.get("nextAction"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .trim();
        if !code.is_empty() {
            payload.insert("code".into(), Value::String(code.to_string()));
        }
        if !message.is_empty() {
            payload.insert("message".into(), Value::String(message.to_string()));
        }
        if let Some(retryable) = error
            .and_then(|e| e.get("retryable"))
            .and_then(Value::as_bool)
        {
            payload.insert("retryable".into(), Value::Bool(retryable));
        }
        if !next_action.is_empty() {
            payload.insert("nextAction".into(), Value::String(next_action.to_string()));
        }
        if !summary.is_empty() && summary != code && summary != message {
            payload.insert("summary".into(), Value::String(summary.to_string()));
        }
        if !items.is_empty() {
            payload.insert("items".into(), Value::Array(items));
        }
        for key in ["artifactRef", "truncated"] {
            if let Some(v) = value.get(key) {
                let truthy = match v {
                    Value::Null | Value::Bool(false) => false,
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                };
                if truthy {
                    payload.insert(key.into(), v.clone());
                }
            }
        }
        let cursor = value.get("cursor").and_then(Value::as_str).unwrap_or("");
        if !cursor.is_empty() && cursor != "0" {
            payload.insert("cursor".into(), Value::String(cursor.to_string()));
        }
        if let Some(recovery) = value.get("recovery").and_then(Value::as_object) {
            let sparse = sparse_recovery_projection(recovery);
            if !sparse.is_empty() {
                payload.insert("recovery".into(), Value::Object(sparse));
            }
        }
        let orig = compact_json(&Value::Object(payload.clone()));
        return (
            compact_text_field_value(&payload, "summary", Some(&orig), true),
            "error",
        );
    }

    let mut payload = Map::new();
    payload.insert("status".into(), Value::String("partial".into()));
    if !summary.is_empty() {
        payload.insert("summary".into(), Value::String(summary.to_string()));
    }
    if !items.is_empty() {
        payload.insert("items".into(), Value::Array(items));
    }
    let artifact_ref = value
        .get("artifactRef")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cursor = value.get("cursor").and_then(Value::as_str).unwrap_or("");
    if !artifact_ref.is_empty() {
        payload.insert(
            "artifactRef".into(),
            Value::String(artifact_ref.to_string()),
        );
    }
    if !cursor.is_empty() && cursor != "0" {
        payload.insert("cursor".into(), Value::String(cursor.to_string()));
    }
    if let Some(recovery) = value.get("recovery").and_then(Value::as_object) {
        let sparse = sparse_recovery_projection(recovery);
        if !sparse.is_empty() {
            payload.insert("recovery".into(), Value::Object(sparse));
        }
    }
    if truncated {
        payload.insert("truncated".into(), Value::Bool(true));
        if let Some(pi) = value.get("programInput") {
            if let Some(valid_pi) = validate_program_input_dict(pi) {
                payload.insert("programInput".into(), Value::Object(valid_pi));
            }
        }
    }
    let orig = compact_json(&Value::Object(payload.clone()));
    (
        compact_text_field_value(&payload, "summary", Some(&orig), true),
        "partial",
    )
}

pub fn evidence_projection(
    value: &Map<String, Value>,
    model_text: &str,
    envelope_text: &str,
    projection_kind: &str,
) -> Map<String, Value> {
    let freshness = value.get("freshness").and_then(Value::as_object);
    let mut ev = Map::new();
    ev.insert(
        "contractVersion".into(),
        Value::String(TOOL_RESULT_EVIDENCE_CONTRACT_VERSION.into()),
    );
    ev.insert(
        "resultContractVersion".into(),
        Value::String(TOOL_RESULT_CONTRACT_VERSION.into()),
    );
    ev.insert(
        "status".into(),
        Value::String(
            value
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("ok")
                .to_string(),
        ),
    );
    ev.insert(
        "projectionKind".into(),
        Value::String(projection_kind.to_string()),
    );
    ev.insert(
        "truncated".into(),
        Value::Bool(
            value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    );
    ev.insert(
        "rawBytes".into(),
        Value::Number(nonnegative_int(value.get("rawBytes")).into()),
    );
    ev.insert(
        "visibleBytes".into(),
        Value::Number(model_text.len().into()),
    );
    ev.insert(
        "envelopeBytes".into(),
        Value::Number(envelope_text.len().into()),
    );
    ev.insert(
        "evidenceId".into(),
        Value::String(
            value
                .get("evidenceId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    for key in [
        "resultId",
        "executionStatus",
        "sourceCoverage",
        "retentionCoverage",
        "viewCoverage",
    ] {
        if let Some(v) = value.get(key) {
            ev.insert(key.into(), v.clone());
        }
    }
    let artifact_ref = value
        .get("artifactRef")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cursor = value.get("cursor").and_then(Value::as_str).unwrap_or("");
    if !artifact_ref.is_empty() {
        ev.insert(
            "artifactRef".into(),
            Value::String(artifact_ref.to_string()),
        );
    }
    if !cursor.is_empty() {
        ev.insert("cursor".into(), Value::String(cursor.to_string()));
    }
    let observed_at_ms = nonnegative_int(freshness.and_then(|f| f.get("observedAtMs")));
    let world_version = freshness
        .and_then(|f| f.get("worldVersion"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if observed_at_ms > 0 || !world_version.is_empty() {
        ev.insert(
            "freshness".into(),
            json!({
                "observedAtMs": observed_at_ms,
                "worldVersion": world_version,
            }),
        );
    }
    if let Some(error) = value.get("error").and_then(Value::as_object) {
        ev.insert("error".into(), Value::Object(error.clone()));
    }
    ev
}

pub fn split_trusted_envelope(envelope_text: &str) -> (String, Option<Map<String, Value>>) {
    let Ok(Value::Object(value)) = serde_json::from_str::<Value>(envelope_text) else {
        return (envelope_text.to_string(), None);
    };
    if value.get("contractVersion").and_then(Value::as_str) != Some(TOOL_RESULT_CONTRACT_VERSION) {
        return (envelope_text.to_string(), None);
    }
    let (model_text, projection_kind) = model_projection(&value);
    let ev = evidence_projection(&value, &model_text, envelope_text, projection_kind);
    (model_text, Some(ev))
}

pub fn with_program_input_text(
    envelope_text: &str,
    program_input: Option<&Value>,
) -> Option<String> {
    let Ok(Value::Object(mut value)) = serde_json::from_str::<Value>(envelope_text) else {
        return None;
    };
    if value.get("contractVersion").and_then(Value::as_str) != Some(TOOL_RESULT_CONTRACT_VERSION) {
        return None;
    }
    value.remove("programInput");
    if value.get("status").and_then(Value::as_str) != Some("error") {
        if let Some(pi) = program_input {
            if let Some(valid_pi) = validate_program_input_dict(pi) {
                value.insert("programInput".into(), Value::Object(valid_pi));
            }
        }
    }
    let (proj, _) = model_projection(&value);
    value.insert("visibleBytes".into(), Value::Number(proj.len().into()));
    Some(compact_json(&Value::Object(value)))
}

pub fn sparse_result_items(value: &Value) -> Option<Vec<Value>> {
    let obj = value.as_object()?;
    let items = obj.get("items")?.as_array()?;
    match obj.get("contractVersion") {
        Some(Value::String(s)) if s == TOOL_RESULT_CONTRACT_VERSION => Some(items.clone()),
        None | Some(Value::Null) if obj.get("summary").is_some_and(Value::is_string) => {
            Some(items.clone())
        }
        _ => None,
    }
}

pub fn tool_error_next_action(value: Option<&str>) -> String {
    let trimmed = value.unwrap_or("").trim();
    let base = if trimmed.is_empty() {
        "Inspect the error and current tool contract. Correct rejected arguments or use another authorized approach. Before repeating an operation that may have run, verify its outcome. Continue independent work; report any remaining blocker."
    } else {
        trimmed
    };
    base.chars().take(300).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedToolError {
    pub code: String,
    pub retryable: bool,
    pub next_action: String,
    pub message: String,
}

pub fn tool_result_error_from_value(value: &Value) -> Option<ParsedToolError> {
    let owned: Value;
    let target: &Value = if let Some(s) = value.as_str() {
        owned = match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => load_text_field(s, "summary")?,
        };
        &owned
    } else {
        value
    };
    let obj = target.as_object()?;
    if obj.get("status").and_then(Value::as_str) != Some("error") {
        return None;
    }
    let error_obj = if obj.get("contractVersion").and_then(Value::as_str)
        == Some(TOOL_RESULT_CONTRACT_VERSION)
    {
        obj.get("error")?.as_object()?
    } else if obj.contains_key("code")
        && (obj.contains_key("nextAction") || obj.contains_key("next_action"))
    {
        obj
    } else {
        return None;
    };
    let retryable = error_obj.get("retryable")?.as_bool()?;
    let code = error_obj
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if code.is_empty() {
        return None;
    }
    let next_action = error_obj
        .get("next_action")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| error_obj.get("nextAction").and_then(Value::as_str))
        .unwrap_or("");
    let message = error_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(ParsedToolError {
        code: code.chars().take(96).collect(),
        retryable,
        next_action: next_action.chars().take(300).collect(),
        message: message.chars().take(500).collect(),
    })
}

pub fn tool_result_observation(
    content_text: &str,
    evidence: Option<&Map<String, Value>>,
) -> Option<Value> {
    let mut parsed: Option<Value> = serde_json::from_str(content_text).ok();
    if let Some(Value::Object(ref obj)) = parsed {
        if obj.get("contractVersion").and_then(Value::as_str) == Some(TOOL_RESULT_CONTRACT_VERSION)
        {
            return parsed;
        }
    }
    let ev = evidence?;
    if ev.get("contractVersion").and_then(Value::as_str)
        != Some(TOOL_RESULT_EVIDENCE_CONTRACT_VERSION)
    {
        return None;
    }
    let status = ev
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("ok");
    let mut observation = Map::new();
    observation.insert(
        "contractVersion".into(),
        Value::String(TOOL_RESULT_CONTRACT_VERSION.into()),
    );
    observation.insert("status".into(), Value::String(status.to_string()));
    observation.insert("summary".into(), Value::String(String::new()));
    observation.insert("items".into(), Value::Array(Vec::new()));
    observation.insert(
        "artifactRef".into(),
        Value::String(
            ev.get("artifactRef")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    observation.insert(
        "cursor".into(),
        Value::String(
            ev.get("cursor")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    observation.insert(
        "truncated".into(),
        Value::Bool(
            ev.get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    );
    observation.insert(
        "rawBytes".into(),
        Value::Number(nonnegative_int(ev.get("rawBytes")).into()),
    );
    observation.insert(
        "visibleBytes".into(),
        Value::Number(nonnegative_int(ev.get("visibleBytes")).into()),
    );
    observation.insert(
        "freshness".into(),
        ev.get("freshness")
            .and_then(Value::as_object)
            .map(|m| Value::Object(m.clone()))
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    observation.insert(
        "evidenceId".into(),
        Value::String(
            ev.get("evidenceId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    observation.insert(
        "error".into(),
        ev.get("error")
            .and_then(Value::as_object)
            .map(|m| Value::Object(m.clone()))
            .unwrap_or(Value::Null),
    );

    let projection_kind = ev
        .get("projectionKind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("text");
    if matches!(projection_kind, "error" | "partial")
        && !parsed.as_ref().is_some_and(Value::is_object)
    {
        parsed = load_text_field(content_text, "summary");
    }
    if projection_kind == "text" {
        observation.insert("summary".into(), Value::String(content_text.to_string()));
        return Some(Value::Object(observation));
    }
    if projection_kind == "json_value" {
        match parsed {
            Some(Value::Array(arr)) => {
                observation.insert(
                    "summary".into(),
                    Value::String(format!("Tool returned {} items.", arr.len())),
                );
                observation.insert("items".into(), Value::Array(arr));
            }
            Some(Value::Object(obj)) => {
                observation.insert(
                    "summary".into(),
                    Value::String("Tool returned a structured result.".into()),
                );
                observation.insert("items".into(), Value::Array(vec![Value::Object(obj)]));
            }
            _ => {
                observation.insert("summary".into(), Value::String(content_text.to_string()));
            }
        }
        return Some(Value::Object(observation));
    }
    let Some(Value::Object(parsed_obj)) = parsed else {
        observation.insert("summary".into(), Value::String(content_text.to_string()));
        return Some(Value::Object(observation));
    };

    if let Some(rec) = parsed_obj.get("recovery").and_then(Value::as_object) {
        let mut recovery = rec.clone();
        recovery
            .entry("kind".to_string())
            .or_insert_with(|| Value::String("source".into()));
        recovery
            .entry("observation".to_string())
            .or_insert_with(|| Value::String("new".into()));
        recovery
            .entry("historicalRecovery".to_string())
            .or_insert_with(|| Value::Bool(false));
        observation.insert("recovery".into(), Value::Object(recovery));
    }

    if projection_kind == "error" {
        if let Some(items) = parsed_obj.get("items").and_then(Value::as_array) {
            observation.insert("items".into(), Value::Array(items.clone()));
        }
        let code = parsed_obj.get("code").and_then(Value::as_str).unwrap_or("");
        let retryable_val = parsed_obj.get("retryable").cloned().unwrap_or(Value::Null);
        let next_action = parsed_obj
            .get("nextAction")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| parsed_obj.get("next_action").and_then(Value::as_str))
            .unwrap_or("");
        let message = parsed_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !code.is_empty() && retryable_val.is_boolean() {
            observation.insert(
                "error".into(),
                json!({
                    "code": code,
                    "retryable": retryable_val,
                    "next_action": next_action,
                    "message": message,
                }),
            );
        }
        let summary = parsed_obj
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(if !message.is_empty() {
                Some(message)
            } else {
                None
            })
            .unwrap_or(code);
        observation.insert("summary".into(), Value::String(summary.to_string()));
        return Some(Value::Object(observation));
    }

    observation.insert(
        "summary".into(),
        Value::String(
            parsed_obj
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    if let Some(items) = parsed_obj.get("items").and_then(Value::as_array) {
        observation.insert("items".into(), Value::Array(items.clone()));
    }
    if let Some(ar) = parsed_obj
        .get("artifactRef")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        observation.insert("artifactRef".into(), Value::String(ar.to_string()));
    }
    if let Some(cur) = parsed_obj
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        observation.insert("cursor".into(), Value::String(cur.to_string()));
    }
    Some(Value::Object(observation))
}

pub fn legacy_evidence_id(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("ev_{}", &digest[..24])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_error_and_reconstructs_observation() {
        let env = json!({
            "contractVersion": TOOL_RESULT_CONTRACT_VERSION,
            "status": "error",
            "summary": "bad input",
            "items": [],
            "artifactRef": "",
            "cursor": "0",
            "truncated": false,
            "rawBytes": 9,
            "visibleBytes": 0,
            "freshness": {"observedAtMs": 0, "worldVersion": ""},
            "evidenceId": "ev_1",
            "error": {
                "code": "invalid_arg",
                "retryable": false,
                "next_action": "Fix it.",
                "message": "bad input"
            }
        });
        let raw = compact_json(&env);
        let (model_text, ev_opt) = split_trusted_envelope(&raw);
        let ev = ev_opt.unwrap();
        let parsed_err = tool_result_error_from_value(&Value::String(model_text.clone())).unwrap();
        assert_eq!(parsed_err.code, "invalid_arg");
        assert!(!parsed_err.retryable);
        let obs = tool_result_observation(&model_text, Some(&ev)).unwrap();
        assert_eq!(obs["error"]["code"], "invalid_arg");
    }
}
