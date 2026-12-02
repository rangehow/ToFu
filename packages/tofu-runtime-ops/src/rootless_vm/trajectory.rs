//! ATIF-v1.7 trajectory projection, privacy redaction, and validation (`rootless_vm/trajectory.py`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{atomic_write_private_json, opt_str, req_str, sha256_bytes, sort_json_value};

const SECRET_KEY_MARKERS: &[&str] = &["API_KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD"];
const ANSWER_KEYS: &[&str] = &["message", "content", "text", "output", "final_output"];

fn credential_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)(https?://)[^/@\s:'"]+:[^/@\s'"]+@"#).unwrap())
}

fn proxy_auth_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(proxy-authorization\s*:\s*(?:basic\s+)?)([^\s'"\\]+)"#).unwrap()
    })
}

fn bearer_auth_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(\bauthorization\s*:\s*bearer\s+)([A-Za-z0-9._~+/-]{12,})").unwrap()
    })
}

fn secret_assignment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(auth|password|passwd|token|secret|api[_-]?key)=([A-Za-z0-9_+./:-]{12,})",
        )
        .unwrap()
    })
}

fn rootless_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\brootless:[0-9a-f]{32,}\b").unwrap())
}

fn openai_token_run_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9_-]+").unwrap())
}

fn redact_openai_secret(value: &str) -> String {
    openai_token_run_re()
        .replace_all(value, |caps: &Captures<'_>| -> String {
            let m = caps.get(0).map(|g| g.as_str()).unwrap_or("");
            if m.starts_with("sk-") && m.len() >= 15 {
                "sk-<redacted>".to_string()
            } else {
                m.to_string()
            }
        })
        .into_owned()
}

pub fn redact_text_inner(value: &str) -> String {
    let s = credential_url_re().replace_all(value, "${1}<redacted>@");
    let s = proxy_auth_re().replace_all(&s, "${1}<redacted>");
    let s = bearer_auth_re().replace_all(&s, "${1}<redacted>");
    let s = secret_assignment_re().replace_all(&s, "${1}=<redacted>");
    let s = rootless_token_re().replace_all(&s, "rootless:<redacted>");
    redact_openai_secret(&s)
}

pub fn redact_answer_text_inner(value: &str) -> String {
    let s = credential_url_re().replace_all(value, "${1}<redacted>@");
    let s = proxy_auth_re().replace_all(&s, "${1}<redacted>");
    let s = bearer_auth_re().replace_all(&s, "${1}<redacted>");
    let s = rootless_token_re().replace_all(&s, "rootless:<redacted>");
    redact_openai_secret(&s)
}

/// Audit-only redaction (mirrors `harbor_tofu_agent._redact_audit_text`).
pub fn redact_audit_text_inner(value: &str) -> String {
    let s = credential_url_re().replace_all(value, "${1}<redacted>@");
    let s = proxy_auth_re().replace_all(&s, "${1}<redacted>");
    let s = secret_assignment_re().replace_all(&s, "${1}=<redacted>");
    rootless_token_re()
        .replace_all(&s, "rootless:<redacted>")
        .into_owned()
}

pub fn redact_audit_value_inner(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_audit_text_inner(s)),
        Value::Array(items) => Value::Array(items.iter().map(redact_audit_value_inner).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_audit_value_inner(v));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn safe_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            let sorted = sort_json_value(other);
            // Match Python's `json.dumps(value, ensure_ascii=False, sort_keys=True)` spacing (", ", ": ")
            python_default_json(&sorted)
        }
    }
}

fn python_default_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        python_default_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(python_default_json).collect();
            format!("[{}]", parts.join(", "))
        }
        _ => serde_json::to_string(value).unwrap_or_default(),
    }
}

fn parse_py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.max(0))
            } else if let Some(u) = n.as_u64() {
                Some(i64::try_from(u).unwrap_or(i64::MAX))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Some((f.trunc() as i64).max(0))
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok().map(|v| v.max(0)),
        _ => None,
    }
}

fn usage_integer(usage: &Map<String, Value>, names: &[&str]) -> Option<i64> {
    let mut observed = false;
    for name in names {
        let Some(val) = usage.get(*name) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let Some(parsed) = parse_py_int(val) else {
            continue;
        };
        observed = true;
        if parsed > 0 {
            return Some(parsed);
        }
    }
    if observed {
        Some(0)
    } else {
        None
    }
}

fn format_round_id(round_index: Option<&Value>) -> String {
    match round_index {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn convert_tool_call(call: &Map<String, Value>, fallback_id: &str) -> Option<Value> {
    let function = call.get("function")?.as_object()?;
    let name = function.get("name")?.as_str()?;
    if name.is_empty() {
        return None;
    }
    let raw_args = function.get("arguments");
    let arguments = match raw_args {
        None => Value::Object(Map::new()),
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::String(s)) => {
            let input = if s.is_empty() { "{}" } else { s.as_str() };
            match serde_json::from_str::<Value>(input) {
                Ok(Value::Object(m)) => Value::Object(m),
                Ok(decoded) => json!({ "value": decoded }),
                Err(_) => json!({ "_invalid_json": s }),
            }
        }
        Some(other) => json!({ "_invalid_json": safe_text(Some(other)) }),
    };
    let call_id = match call.get("id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        _ => fallback_id.to_string(),
    };
    Some(json!({
        "tool_call_id": call_id,
        "function_name": name,
        "arguments": arguments,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn host_audit_to_atif_inner(
    transcript: &[Value],
    instruction: &str,
    system_prompt: &str,
    agent_name: &str,
    agent_version: &str,
    model_name: &str,
    tool_definitions: &[Value],
    session_id: Option<&str>,
    credential_boundary: &str,
    harness_profile: Option<&str>,
) -> Value {
    let mut steps: Vec<Value> = vec![
        json!({ "step_id": 1, "source": "system", "message": system_prompt }),
        json!({ "step_id": 2, "source": "user", "message": instruction }),
    ];
    let mut total_prompt: i64 = 0;
    let mut total_completion: i64 = 0;
    let empty_map = Map::new();

    for row in transcript {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let Some(assistant) = row_obj.get("assistant").and_then(Value::as_object) else {
            continue;
        };
        let round_index = row_obj.get("round");
        let usage = row_obj
            .get("usage")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let prompt_tokens = usage_integer(usage, &["input_tokens", "prompt_tokens"]);
        let completion_tokens = usage_integer(usage, &["output_tokens", "completion_tokens"]);
        total_prompt += prompt_tokens.unwrap_or(0);
        total_completion += completion_tokens.unwrap_or(0);

        let mut calls: Vec<Value> = Vec::new();
        let mut call_ids: HashSet<String> = HashSet::new();
        if let Some(arr) = assistant.get("tool_calls").and_then(Value::as_array) {
            let round_str = format_round_id(round_index);
            for (call_index, candidate) in arr.iter().enumerate() {
                if let Some(cand_obj) = candidate.as_object() {
                    let fallback = format!("round-{round_str}-call-{call_index}");
                    if let Some(converted) = convert_tool_call(cand_obj, &fallback) {
                        if let Some(cid) = converted.get("tool_call_id").and_then(Value::as_str) {
                            call_ids.insert(cid.to_string());
                        }
                        calls.push(converted);
                    }
                }
            }
        }

        let mut observations: Vec<Value> = Vec::new();
        for candidate in transcript {
            let Some(cand_obj) = candidate.as_object() else {
                continue;
            };
            if cand_obj.get("round") != round_index || !cand_obj.contains_key("result") {
                continue;
            }
            let call_id = match cand_obj.get("tool_call_id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if !call_ids.contains(&call_id) {
                continue;
            }
            let mut obs = Map::new();
            obs.insert("source_call_id".into(), Value::String(call_id));
            obs.insert(
                "content".into(),
                Value::String(safe_text(cand_obj.get("result"))),
            );
            if let Some(timeout) = cand_obj.get("effective_timeout_sec") {
                if !timeout.is_null() {
                    obs.insert("extra".into(), json!({ "effective_timeout_sec": timeout }));
                }
            }
            observations.push(Value::Object(obs));
        }

        let mut step = Map::new();
        step.insert("step_id".into(), json!(steps.len() + 1));
        step.insert("source".into(), json!("agent"));
        step.insert("model_name".into(), json!(model_name));
        step.insert(
            "message".into(),
            Value::String(safe_text(assistant.get("content"))),
        );
        step.insert("llm_call_count".into(), json!(1));
        if !calls.is_empty() {
            step.insert("tool_calls".into(), Value::Array(calls));
        }
        if !observations.is_empty() {
            step.insert("observation".into(), json!({ "results": observations }));
        }
        let mut metrics = Map::new();
        if let Some(pt) = prompt_tokens {
            metrics.insert("prompt_tokens".into(), json!(pt));
        }
        if let Some(ct) = completion_tokens {
            metrics.insert("completion_tokens".into(), json!(ct));
        }
        let mut metric_extra = Map::new();
        if let Some(dispatch) = usage.get("_dispatch").filter(|v| v.is_object()) {
            metric_extra.insert("dispatch".into(), dispatch.clone());
        }
        if let Some(hreq) = usage.get("_harness_request").filter(|v| v.is_object()) {
            metric_extra.insert("harness_request".into(), hreq.clone());
        }
        if !metric_extra.is_empty() {
            metrics.insert("extra".into(), Value::Object(metric_extra));
        }
        if !metrics.is_empty() {
            step.insert("metrics".into(), Value::Object(metrics));
        }
        match assistant.get("reasoning_content") {
            Some(Value::Object(m)) if m.get("redacted").and_then(Value::as_bool) == Some(true) => {
                step.insert(
                    "extra".into(),
                    json!({ "reasoning_content_redacted": Value::Object(m.clone()) }),
                );
            }
            Some(Value::String(s)) if !s.is_empty() => {
                step.insert(
                    "extra".into(),
                    json!({
                        "reasoning_content_redacted": {
                            "redacted": true,
                            "characters": s.chars().count(),
                            "sha256": sha256_bytes(s.as_bytes()),
                        }
                    }),
                );
            }
            _ => {}
        }
        steps.push(Value::Object(step));
    }

    let mut agent_extra = Map::new();
    agent_extra.insert("credential_boundary".into(), json!(credential_boundary));
    if let Some(hp) = harness_profile {
        if !hp.is_empty() {
            agent_extra.insert("harness_profile".into(), json!(hp));
        }
    }

    let mut payload = Map::new();
    payload.insert("schema_version".into(), json!("ATIF-v1.7"));
    payload.insert(
        "agent".into(),
        json!({
            "name": agent_name,
            "version": agent_version,
            "model_name": model_name,
            "tool_definitions": tool_definitions,
            "extra": Value::Object(agent_extra),
        }),
    );
    let total_steps = steps.len();
    payload.insert("steps".into(), Value::Array(steps));
    payload.insert(
        "notes".into(),
        json!(
            "Explicit model reasoning is intentionally redacted; provider routing \
             and usage evidence remain in metrics.extra.dispatch."
        ),
    );
    payload.insert(
        "final_metrics".into(),
        json!({
            "total_prompt_tokens": total_prompt,
            "total_completion_tokens": total_completion,
            "total_steps": total_steps,
        }),
    );
    if let Some(sid) = session_id {
        if !sid.is_empty() {
            payload.insert("session_id".into(), json!(sid));
        }
    }
    Value::Object(payload)
}

fn sanitize_visit(value: &Value, key: Option<&str>) -> Value {
    if key == Some("reasoning_content") {
        if let Value::String(s) = value {
            if !s.is_empty() {
                return Value::Null;
            }
        }
    }
    match value {
        Value::String(s) => {
            if let Some(k) = key {
                let upper = k.to_ascii_uppercase();
                if SECRET_KEY_MARKERS.iter().any(|m| upper.contains(m)) {
                    return Value::String("<redacted>".to_string());
                }
                if ANSWER_KEYS.contains(&k) {
                    return Value::String(redact_answer_text_inner(s));
                }
            }
            Value::String(redact_text_inner(s))
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|i| sanitize_visit(i, None)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), sanitize_visit(v, Some(k.as_str())));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

pub fn sanitize_collected_trajectory_inner(payload: &Value) -> Value {
    let mut reasoning_step_ids: Vec<Value> = Vec::new();
    if let Some(steps) = payload.get("steps").and_then(Value::as_array) {
        for step in steps {
            if let Some(obj) = step.as_object() {
                if let Some(Value::String(rc)) = obj.get("reasoning_content") {
                    if !rc.is_empty() {
                        let sid = obj.get("step_id").cloned().unwrap_or(Value::Null);
                        if !reasoning_step_ids.contains(&sid) {
                            reasoning_step_ids.push(sid);
                        }
                    }
                }
            }
        }
    }

    let mut sanitized = sanitize_visit(payload, None);
    if let Some(steps) = sanitized.get_mut("steps").and_then(Value::as_array_mut) {
        for step in steps {
            let Some(obj) = step.as_object_mut() else {
                continue;
            };
            let sid = obj.get("step_id").cloned().unwrap_or(Value::Null);
            if !reasoning_step_ids.contains(&sid) {
                continue;
            }
            obj.remove("reasoning_content");
            let extra = obj
                .entry("extra".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(extra_obj) = extra.as_object_mut() {
                extra_obj
                    .entry("reasoning_content_redacted".to_string())
                    .or_insert_with(|| json!({ "redacted": true }));
            }
        }
    }
    sanitized
}

pub fn validate_atif_inner(payload: &Value) -> OpsResult<()> {
    let Some(obj) = payload.as_object() else {
        return Err(OpsError::value_error(
            "trajectory is missing a supported ATIF schema_version",
        ));
    };
    let schema_ok = obj
        .get("schema_version")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("ATIF-v1."));
    if !schema_ok {
        return Err(OpsError::value_error(
            "trajectory is missing a supported ATIF schema_version",
        ));
    }
    let agent_ok = obj
        .get("agent")
        .and_then(Value::as_object)
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .is_some();
    if !agent_ok {
        return Err(OpsError::value_error(
            "trajectory is missing agent identity",
        ));
    }
    let Some(steps) = obj.get("steps").and_then(Value::as_array) else {
        return Err(OpsError::value_error(
            "trajectory must contain at least one step",
        ));
    };
    if steps.is_empty() {
        return Err(OpsError::value_error(
            "trajectory must contain at least one step",
        ));
    }
    for (idx, step) in steps.iter().enumerate() {
        let expected = (idx + 1) as i64;
        let ok = step
            .as_object()
            .and_then(|s| s.get("step_id"))
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
            == Some(expected);
        if !ok {
            return Err(OpsError::value_error(
                "trajectory step ids must be sequential from 1",
            ));
        }
    }
    Ok(())
}

pub fn normalize_usage_from_host_audit_inner(payload: &Value, host_transcript: &[Value]) -> Value {
    let mut result = payload.clone();
    let assistant_rows: Vec<&Map<String, Value>> = host_transcript
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| row.get("assistant").is_some_and(Value::is_object))
        .collect();

    let Some(steps) = result.get_mut("steps").and_then(Value::as_array_mut) else {
        return payload.clone();
    };
    let agent_indices: Vec<usize> = steps
        .iter()
        .enumerate()
        .filter_map(|(i, step)| {
            let obj = step.as_object()?;
            if obj.get("source").and_then(Value::as_str) == Some("agent") {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    if agent_indices.is_empty() || agent_indices.len() != assistant_rows.len() {
        return result;
    }

    let empty_map = Map::new();
    let mut normalized = false;
    let mut total_prompt_tokens: i64 = 0;
    let mut total_completion_tokens: i64 = 0;

    for (step_idx, row) in agent_indices.into_iter().zip(assistant_rows) {
        let usage = row
            .get("usage")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let prompt_tokens = usage_integer(usage, &["input_tokens", "prompt_tokens"]);
        let completion_tokens = usage_integer(usage, &["output_tokens", "completion_tokens"]);
        let Some(step_obj) = steps[step_idx].as_object_mut() else {
            return payload.clone();
        };
        let metrics_val = step_obj
            .entry("metrics".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(metrics) = metrics_val.as_object_mut() else {
            return payload.clone();
        };
        if let Some(pt) = prompt_tokens {
            if metrics.get("prompt_tokens") != Some(&json!(pt)) {
                normalized = true;
            }
            metrics.insert("prompt_tokens".into(), json!(pt));
        }
        let retained_pt = usage_integer(metrics, &["prompt_tokens"]).unwrap_or(0);
        total_prompt_tokens += retained_pt;

        if let Some(ct) = completion_tokens {
            if metrics.get("completion_tokens") != Some(&json!(ct)) {
                normalized = true;
            }
            metrics.insert("completion_tokens".into(), json!(ct));
        }
        let retained_ct = usage_integer(metrics, &["completion_tokens"]).unwrap_or(0);
        total_completion_tokens += retained_ct;
    }

    let Some(res_obj) = result.as_object_mut() else {
        return payload.clone();
    };
    let fm_val = res_obj
        .entry("final_metrics".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(fm) = fm_val.as_object_mut() else {
        return payload.clone();
    };
    if fm.get("total_prompt_tokens") != Some(&json!(total_prompt_tokens))
        || fm.get("total_completion_tokens") != Some(&json!(total_completion_tokens))
    {
        normalized = true;
    }
    fm.insert("total_prompt_tokens".into(), json!(total_prompt_tokens));
    fm.insert(
        "total_completion_tokens".into(),
        json!(total_completion_tokens),
    );
    if normalized {
        if let Some(agent) = res_obj.get_mut("agent").and_then(Value::as_object_mut) {
            let extra = agent
                .entry("extra".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(extra_obj) = extra.as_object_mut() {
                extra_obj.insert("usage_normalized_from_host_audit".into(), Value::Bool(true));
            }
        }
    }
    result
}

fn build_atif_from_payload(payload: &Value) -> OpsResult<Value> {
    let transcript = payload
        .get("transcript")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("missing array 'transcript'"))?;
    let instruction = req_str(payload, "instruction")?;
    let system_prompt = req_str(payload, "system_prompt")?;
    let agent_name = req_str(payload, "agent_name")?;
    let agent_version = req_str(payload, "agent_version")?;
    let model_name = req_str(payload, "model_name")?;
    let tool_definitions = payload
        .get("tool_definitions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let session_id = opt_str(payload, "session_id");
    let credential_boundary = opt_str(payload, "credential_boundary").unwrap_or("host-only");
    let harness_profile = opt_str(payload, "harness_profile");
    Ok(host_audit_to_atif_inner(
        transcript,
        instruction,
        system_prompt,
        agent_name,
        agent_version,
        model_name,
        tool_definitions,
        session_id,
        credential_boundary,
        harness_profile,
    ))
}

pub fn op_host_audit_to_atif(payload: &Value) -> OpsResult<Value> {
    build_atif_from_payload(payload)
}

pub fn op_persist_host_atif(payload: &Value) -> OpsResult<Value> {
    let logs_dir = req_str(payload, "logs_dir")?;
    let atif = build_atif_from_payload(payload)?;
    let path = Path::new(logs_dir).join("trajectory.json");
    atomic_write_private_json(&path, &atif, false, false)?;
    Ok(json!({ "path": path.to_string_lossy() }))
}

pub fn op_sanitize_collected_trajectory(payload: &Value) -> OpsResult<Value> {
    let doc = payload
        .get("payload")
        .ok_or_else(|| OpsError::value_error("missing 'payload'"))?;
    Ok(sanitize_collected_trajectory_inner(doc))
}

pub fn op_validate_atif(payload: &Value) -> OpsResult<Value> {
    let doc = payload
        .get("payload")
        .ok_or_else(|| OpsError::value_error("missing 'payload'"))?;
    validate_atif_inner(doc)?;
    Ok(json!({ "ok": true }))
}

pub fn op_normalize_usage(payload: &Value) -> OpsResult<Value> {
    let doc = payload
        .get("payload")
        .ok_or_else(|| OpsError::value_error("missing 'payload'"))?;
    let transcript = payload
        .get("host_transcript")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("missing array 'host_transcript'"))?;
    Ok(normalize_usage_from_host_audit_inner(doc, transcript))
}

pub fn op_write_collected_trajectory(payload: &Value) -> OpsResult<Value> {
    let path_str = req_str(payload, "path")?;
    let doc = payload
        .get("payload")
        .ok_or_else(|| OpsError::value_error("missing 'payload'"))?;
    let collected = match payload.get("host_transcript").and_then(Value::as_array) {
        Some(ht) => normalize_usage_from_host_audit_inner(doc, ht),
        None => doc.clone(),
    };
    let sanitized = sanitize_collected_trajectory_inner(&collected);
    validate_atif_inner(&sanitized)?;
    atomic_write_private_json(Path::new(path_str), &sanitized, false, false)?;
    Ok(json!({ "ok": true }))
}

pub fn op_redact_text(payload: &Value) -> OpsResult<Value> {
    let text = req_str(payload, "value")?;
    let answer_mode = payload
        .get("answer_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let redacted = if answer_mode {
        redact_answer_text_inner(text)
    } else {
        redact_text_inner(text)
    };
    Ok(Value::String(redacted))
}
