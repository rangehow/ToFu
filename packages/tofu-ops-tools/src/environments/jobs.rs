#![forbid(unsafe_code)]
//! Batch compute job validation, state transitions, catalog validation, and ZIP source guards.

use crate::environments::json_schema::{
    as_schema_i128, as_strict_i64, as_strict_u64, canonical_json, canonical_value, env_err,
    seal_value, validate_schema,
};
use crate::environments::schemas::job_schema;
use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const COMPUTE_CATALOG_SCHEMA_STR: &str =
    include_str!("../../../tofu-environments/tofu_environments/compute_catalog.schema.json");

pub fn compute_catalog_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(COMPUTE_CATALOG_SCHEMA_STR)
            .expect("embedded compute_catalog.schema.json must be valid JSON")
    })
}

pub fn validate_job_spec_value(spec: &Value) -> RpcResult<Value> {
    if !validate_schema(spec, job_schema(), None) {
        return Err(env_err(
            "invalid_job_spec",
            "Job specification does not match API v1",
            false,
        ));
    }
    canonical_json(spec)?;
    let clean = canonical_value(spec);
    let gpu_count = as_schema_i128(&clean["resources"]["gpu_count"]).unwrap_or(0);
    let runtime_seconds = as_schema_i128(&clean["limits"]["runtime_seconds"]).unwrap_or(0);
    let gpu_seconds = as_schema_i128(&clean["limits"]["gpu_seconds"]).unwrap_or(0);
    let attempts = clean
        .get("recovery")
        .and_then(|r| r.get("max_attempts"))
        .and_then(as_schema_i128)
        .unwrap_or(1);
    let worst = gpu_count
        .saturating_mul(runtime_seconds)
        .saturating_mul(attempts);
    if worst > gpu_seconds {
        return Err(env_err(
            "invalid_job_spec",
            "Worst-case runtime across all admitted attempts exceeds total GPU-seconds budget",
            false,
        ));
    }
    Ok(clean)
}

pub fn job_validate_spec(payload: &Value) -> RpcResult<Value> {
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    validate_job_spec_value(spec)
}

pub fn validate_reference_value(value: &Value) -> RpcResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(env_err(
            "provider_protocol",
            "Typed job reference required",
            true,
        ));
    };
    if obj.len() != 2 || !obj.contains_key("kind") || !obj.contains_key("id") {
        return Err(env_err(
            "provider_protocol",
            "Typed job reference required",
            true,
        ));
    }
    for k in ["kind", "id"] {
        let ok = obj
            .get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256);
        if !ok {
            return Err(env_err(
                "provider_protocol",
                "Bounded job reference required",
                true,
            ));
        }
    }
    canonical_json(value)?;
    Ok(canonical_value(value))
}

pub fn job_validate_reference(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    validate_reference_value(value)
}

pub fn job_validate_catalog(payload: &Value) -> RpcResult<Value> {
    let provider_id = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let result = payload.get("result").unwrap_or(&Value::Null);
    let raw = serde_json::to_string(result).map_err(|_| {
        env_err(
            "catalog_invalid",
            "Provider catalog failed bounded contract validation",
            false,
        )
    })?;
    if raw.len() > 65_536
        || !validate_schema(result, compute_catalog_schema(), None)
        || result.get("provider").and_then(Value::as_str) != Some(provider_id)
    {
        return Err(env_err(
            "catalog_invalid",
            "Provider catalog failed bounded contract validation",
            false,
        ));
    }
    Ok(result.clone())
}

pub fn job_verify_record(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("record").unwrap_or(&Value::Null);
    let operation_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let project_root = payload
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    canonical_json(raw)?;
    let record = canonical_value(raw);
    let plan = record.get("plan").unwrap_or(&Value::Null);
    if !operation_id.starts_with("job-")
        || plan.get("scope").and_then(Value::as_str) != Some(scope)
        || plan.get("project_root").and_then(Value::as_str) != Some(project_root)
    {
        return Err(env_err(
            "scope_changed",
            "Job belongs to another project scope",
            false,
        ));
    }
    let expected_hash = record
        .get("plan_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    if seal_value(plan)? != expected_hash {
        return Err(env_err(
            "plan_corrupt",
            "Job plan seal does not match",
            false,
        ));
    }
    Ok(record)
}

pub fn job_plan_record(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("prepare");
    match mode {
        "prepare" => {
            let Some(req_id) = payload
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty() && r.chars().count() <= 128)
            else {
                return Err(env_err(
                    "invalid_request",
                    "Bounded request identifier required",
                    false,
                ));
            };
            let provider_id = payload.get("provider_id").and_then(Value::as_str);
            if !provider_id.is_some_and(|p| !p.is_empty() && p.chars().count() <= 64) {
                return Err(env_err(
                    "invalid_provider",
                    "Bounded provider identifier required",
                    false,
                ));
            }
            let clean = validate_job_spec_value(payload.get("spec").unwrap_or(&Value::Null))?;
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            let op_seal = seal_value(&json!([scope, req_id]))?;
            let operation_id = format!("job-{}", &op_seal[..32]);
            Ok(json!({
                "clean_spec": clean,
                "operation_id": operation_id
            }))
        }
        "build" => {
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            let project_root = payload
                .get("project_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider_id = payload
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let operation_id = payload
                .get("operation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let clean_spec = payload.get("clean_spec").unwrap_or(&Value::Null);
            let admission = payload.get("admission").unwrap_or(&Value::Null);
            let plan = json!({
                "scope": scope,
                "project_root": project_root,
                "provider": provider_id,
                "spec": clean_spec,
                "admission": admission
            });
            let digest = seal_value(&plan)?;
            let record = json!({
                "operation_id": operation_id,
                "plan": plan,
                "plan_hash": digest,
                "phase": "planned",
                "reference": null,
                "error": ""
            });
            Ok(json!({
                "plan_hash": digest,
                "record": record
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown job_plan_record mode: {mode}"
        ))),
    }
}

pub fn job_transition_submit(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("claim");
    match mode {
        "claim" => {
            let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let revalidated = payload.get("revalidated_admission").unwrap_or(&Value::Null);
            let expected = record
                .get("plan")
                .and_then(|p| p.get("admission"))
                .unwrap_or(&Value::Null);
            if canonical_value(revalidated) != canonical_value(expected) {
                return Err(env_err(
                    "provider_changed",
                    "Job admission changed; replan required",
                    false,
                ));
            }
            if let Value::Object(ref mut map) = record {
                map.insert("phase".to_string(), Value::String("submitting".to_string()));
            }
            Ok(json!({ "record": canonical_value(&record) }))
        }
        "outcome" => {
            if let Some(err_obj) = payload.get("error").and_then(Value::as_object) {
                let is_env = err_obj
                    .get("is_env_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let uncertain = err_obj
                    .get("uncertain")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let code = err_obj
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("external_outcome_unknown");
                return Ok(json!({
                    "phase": if is_env && !uncertain { "failed" } else { "uncertain" },
                    "error": code
                }));
            }
            let reference = payload.get("reference").unwrap_or(&Value::Null);
            match validate_reference_value(reference) {
                Ok(clean_ref) => Ok(json!({
                    "reference": clean_ref,
                    "phase": "queued"
                })),
                Err(err) => Ok(json!({
                    "phase": "uncertain",
                    "error": err.code.as_deref().unwrap_or("provider_protocol")
                })),
            }
        }
        _ => Err(RpcError::value_error(format!(
            "unknown job_transition_submit mode: {mode}"
        ))),
    }
}

pub fn job_transition_cancel(payload: &Value) -> RpcResult<Value> {
    let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
    let plan_hash = payload
        .get("plan_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let phase = record
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let has_ref = record.get("reference").is_some_and(|r| !r.is_null());

    if !matches!(
        phase.as_str(),
        "planned" | "submitting" | "uncertain" | "queued" | "running" | "failed"
    ) || (phase == "failed" && !has_ref)
    {
        return Ok(json!({ "action": "return", "record": record }));
    }
    let intent = record.get("cancellation").and_then(Value::as_object);
    if intent.is_some_and(|i| i.get("state").and_then(Value::as_str) != Some("rejected")) {
        return Ok(json!({ "action": "progress", "record": record }));
    }
    if let Value::Object(ref mut map) = record {
        map.insert(
            "cancellation".to_string(),
            json!({ "plan_hash": plan_hash, "state": "requested" }),
        );
        if phase == "planned" {
            map.insert("phase".to_string(), Value::String("cancelled".to_string()));
        }
    }
    Ok(json!({ "action": "put", "record": canonical_value(&record) }))
}

pub fn job_transition_progress_cancel(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("claim");
    match mode {
        "claim" => {
            let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let plan_hash = record
                .get("plan_hash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let intent = record.get("cancellation").cloned().unwrap_or(Value::Null);
            let claimed_expected = json!({ "plan_hash": plan_hash, "state": "claimed" });
            if intent == claimed_expected {
                return Ok(json!({ "action": "noop", "record": record }));
            }
            let requested_expected = json!({ "plan_hash": plan_hash, "state": "requested" });
            if intent != requested_expected {
                return Err(env_err(
                    "approval_required",
                    "Recorded exact job cancellation authorization required",
                    false,
                ));
            }
            let previous = record
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let has_ref = record.get("reference").is_some_and(|r| !r.is_null());
            if !matches!(previous.as_str(), "queued" | "running" | "failed") || !has_ref {
                return Ok(json!({ "action": "noop", "record": record }));
            }
            if let Value::Object(ref mut map) = record {
                if previous == "failed" {
                    let exit_code = map.get("exit_code").cloned().unwrap_or(Value::Null);
                    let err_val = map.get("error").cloned().unwrap_or(Value::Null);
                    map.insert(
                        "execution_failure_before_cancellation".to_string(),
                        json!({
                            "phase": previous,
                            "exit_code": exit_code,
                            "error": err_val
                        }),
                    );
                }
                map.insert("phase".to_string(), Value::String("cancelling".to_string()));
                if let Some(Value::Object(ref mut c)) = map.get_mut("cancellation") {
                    c.insert("state".to_string(), Value::String("claimed".to_string()));
                }
            }
            Ok(json!({
                "action": "claim",
                "previous": previous,
                "record": canonical_value(&record)
            }))
        }
        "settle_error" => {
            let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let previous = payload
                .get("previous")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rejected = payload
                .get("rejected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let code = payload
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("cancel_outcome_unknown");
            if let Value::Object(ref mut map) = record {
                map.insert(
                    "phase".to_string(),
                    Value::String(
                        if rejected {
                            previous
                        } else {
                            "cancel_uncertain"
                        }
                        .to_string(),
                    ),
                );
                if rejected {
                    if let Some(Value::Object(ref mut c)) = map.get_mut("cancellation") {
                        c.insert("state".to_string(), Value::String("rejected".to_string()));
                    }
                }
                map.insert("error".to_string(), Value::String(code.to_string()));
            }
            Ok(json!({ "record": canonical_value(&record) }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown job_transition_progress_cancel mode: {mode}"
        ))),
    }
}

pub fn job_reconcile_reference(payload: &Value) -> RpcResult<Value> {
    let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
    let reference = validate_reference_value(payload.get("reference").unwrap_or(&Value::Null))?;
    if let Value::Object(ref mut map) = record {
        map.insert("reference".to_string(), reference);
        map.insert("phase".to_string(), Value::String("queued".to_string()));
    }
    Ok(json!({ "record": canonical_value(&record) }))
}

pub fn job_status_transition(payload: &Value) -> RpcResult<Value> {
    let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
    let raw_snapshot = payload.get("snapshot").unwrap_or(&Value::Null);
    canonical_json(raw_snapshot)?;
    let mut snapshot = canonical_value(raw_snapshot);
    let Some(snap_obj) = snapshot.as_object_mut() else {
        return Err(env_err("provider_protocol", "Invalid job status", false));
    };
    let discrepancies = snap_obj.shift_remove("discrepancies");
    if snap_obj.len() != 2 || !snap_obj.contains_key("state") || !snap_obj.contains_key("exit_code")
    {
        return Err(env_err("provider_protocol", "Invalid job status", false));
    }
    let state = snap_obj
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !matches!(
        state.as_str(),
        "queued" | "running" | "succeeded" | "failed" | "cancelled"
    ) {
        return Err(env_err("provider_protocol", "Invalid job status", false));
    }
    if let Some(ref disc) = discrepancies {
        let valid_disc = matches!(state.as_str(), "succeeded" | "failed" | "cancelled")
            && disc.as_array().is_some_and(|arr| {
                !arr.is_empty()
                    && arr.iter().all(|item| {
                        item.as_object().is_some_and(|m| {
                            m.len() == 2
                                && m.get("code")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.is_empty())
                                && m.get("message").and_then(Value::as_str).is_some()
                        })
                    })
            });
        if !valid_disc {
            return Err(env_err(
                "provider_protocol",
                "Discrepancies are typed evidence of a terminal status",
                false,
            ));
        }
    }
    let exit_code_val = snap_obj.get("exit_code").cloned().unwrap_or(Value::Null);
    if !exit_code_val.is_null() && as_strict_i64(&exit_code_val).is_none() {
        return Err(env_err(
            "provider_protocol",
            "Exit code must be an integer or null",
            false,
        ));
    }
    if state == "succeeded" && as_strict_i64(&exit_code_val) != Some(0) {
        return Err(env_err(
            "provider_protocol",
            "Success requires proven zero exit code",
            false,
        ));
    }
    let current_phase = record.get("phase").and_then(Value::as_str).unwrap_or("");
    if matches!(current_phase, "cancelling" | "cancel_uncertain")
        && matches!(state.as_str(), "queued" | "running")
    {
        return Ok(json!({ "changed": false, "record": record }));
    }
    if let Value::Object(ref mut map) = record {
        map.insert("phase".to_string(), Value::String(state));
        map.insert("exit_code".to_string(), exit_code_val);
        if let Some(disc) = discrepancies {
            map.insert("discrepancies".to_string(), disc);
        }
    }
    Ok(json!({ "changed": true, "record": canonical_value(&record) }))
}

fn posix_parts(name: &str) -> Vec<String> {
    name.split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(ToString::to_string)
        .collect()
}

pub fn job_validate_outputs_receipt(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("paths");
    match mode {
        "paths" => {
            let outputs = payload
                .get("outputs")
                .and_then(Value::as_array)
                .ok_or_else(|| env_err("invalid_output", "Relative output path required", false))?;
            let mut parsed = Vec::with_capacity(outputs.len());
            for item in outputs {
                let name = item.as_str().unwrap_or("");
                let parts = posix_parts(name);
                if name.starts_with('/')
                    || parts.iter().any(|p| p == "..")
                    || parts.is_empty()
                    || name.contains('\\')
                {
                    return Err(env_err(
                        "invalid_output",
                        "Relative output path required",
                        false,
                    ));
                }
                let Some((file_name, parent_parts)) = parts.split_last() else {
                    return Err(env_err(
                        "invalid_output",
                        "Relative output path required",
                        false,
                    ));
                };
                parsed.push(json!({
                    "name": name,
                    "parent_parts": parent_parts,
                    "file_name": file_name
                }));
            }
            Ok(Value::Array(parsed))
        }
        "finalize" => {
            let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let receipts = canonical_value(payload.get("receipts").unwrap_or(&Value::Null));
            if let Some(previous) = record.get("outputs") {
                if !previous.is_null() && canonical_value(previous) != receipts {
                    return Err(env_err(
                        "output_changed",
                        "Terminal job outputs differ from sealed receipts",
                        false,
                    ));
                }
            }
            if let Value::Object(ref mut map) = record {
                map.insert("outputs".to_string(), receipts.clone());
            }
            let op_id = payload
                .get("operation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let directory = payload
                .get("directory")
                .and_then(Value::as_str)
                .unwrap_or("");
            let total_bytes = payload.get("total_bytes").cloned().unwrap_or(json!(0));
            let durable = payload
                .get("durable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reference = record.get("reference").cloned().unwrap_or(Value::Null);
            Ok(json!({
                "record": canonical_value(&record),
                "result": {
                    "operation_id": op_id,
                    "reference": reference,
                    "directory": directory,
                    "outputs": receipts,
                    "total_bytes": total_bytes,
                    "durable": durable
                }
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown job_validate_outputs_receipt mode: {mode}"
        ))),
    }
}

pub fn job_view(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("record").unwrap_or(&Value::Null);
    let durable = payload
        .get("durable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    canonical_json(raw)?;
    let mut record = canonical_value(raw);
    if let Value::Object(ref mut map) = record {
        map.insert("durable".to_string(), Value::Bool(durable));
    }
    Ok(record)
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Split URI matching Python `urllib.parse.urlsplit` for scheme, netloc, and path.
fn split_uri(raw: &str) -> (String, String, String) {
    // Strip fragment then query.
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);

    let mut scheme = String::new();
    let mut rest = without_query;
    if let Some(colon) = without_query.find(':') {
        let candidate = &without_query[..colon];
        let mut chars = candidate.chars();
        if chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            scheme = candidate.to_ascii_lowercase();
            rest = &without_query[colon + 1..];
        }
    }
    let (netloc, path) = if let Some(after_slashes) = rest.strip_prefix("//") {
        if let Some(slash_idx) = after_slashes.find('/') {
            (
                after_slashes[..slash_idx].to_string(),
                after_slashes[slash_idx..].to_string(),
            )
        } else {
            (after_slashes.to_string(), String::new())
        }
    } else {
        (String::new(), rest.to_string())
    };
    (scheme, netloc, path)
}

pub fn job_source_validate_request(payload: &Value) -> RpcResult<Value> {
    let byte_limit = payload
        .get("byte_limit")
        .and_then(as_strict_i64)
        .filter(|&v| v >= 1);
    let file_limit = payload
        .get("file_limit")
        .and_then(as_strict_i64)
        .filter(|&v| v >= 1);
    if byte_limit.is_none() || file_limit.is_none() {
        return Err(env_err(
            "source_limits_required",
            "Positive source byte/file bounds required",
            false,
        ));
    }
    let project_root = payload
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    if project_root.is_empty() {
        return Err(env_err(
            "project_root_required",
            "Source reads require an explicit project root",
            false,
        ));
    }
    let root = fs::canonicalize(project_root)
        .map_err(|e| RpcError::file_not_found(format!("project root unavailable: {e}")))?;
    let uri = payload
        .get("source_uri")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (scheme, netloc, raw_path) = split_uri(uri);
    if (!scheme.is_empty() && scheme != "file") || !netloc.is_empty() {
        return Err(env_err(
            "source_uri_unsupported",
            "This source port accepts owned local ZIP archives",
            false,
        ));
    }
    let decoded = percent_decode_path(&raw_path);
    let candidate = PathBuf::from(&decoded);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    let resolved = fs::canonicalize(&joined)
        .map_err(|e| RpcError::file_not_found(format!("source archive unavailable: {e}")))?;
    if !resolved.starts_with(&root) {
        return Err(env_err(
            "source_outside_project",
            "Source must belong to the actor project",
            false,
        ));
    }
    let destination = payload
        .get("destination")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dest_path = Path::new(destination);
    let staging_ok = match fs::symlink_metadata(dest_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_dir() => {
            fs::read_dir(dest_path)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(false)
        }
        _ => false,
    };
    if !staging_ok {
        return Err(env_err(
            "staging_invalid",
            "Caller must supply an empty private staging directory",
            false,
        ));
    }
    Ok(json!({
        "source_path": resolved.to_string_lossy(),
        "root_path": root.to_string_lossy()
    }))
}

pub fn job_source_validate_entries(payload: &Value) -> RpcResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("entries list required"))?;
    let byte_limit = payload
        .get("byte_limit")
        .and_then(as_strict_u64)
        .unwrap_or(0);
    let file_limit = payload
        .get("file_limit")
        .and_then(as_strict_u64)
        .unwrap_or(0) as usize;
    let forbidden: HashSet<String> = payload
        .get("reserved")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    if entries.len() > file_limit {
        return Err(env_err(
            "source_limit",
            "Archive entry count exceeds bound",
            false,
        ));
    }

    const S_IFMT: u64 = 0o170000;
    const S_IFDIR: u64 = 0o040000;
    const S_IFREG: u64 = 0o100000;

    let mut names: HashSet<String> = HashSet::new();
    let mut files: Vec<Value> = Vec::new();
    let mut total: u64 = 0;

    for (idx, entry) in entries.iter().enumerate() {
        let name = entry.get("filename").and_then(Value::as_str).unwrap_or("");
        let parts = posix_parts(name);
        if parts.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.contains('\0')
            || parts.iter().any(|p| p == "..")
            || parts.iter().any(|p| p.contains(':'))
        {
            return Err(env_err(
                "source_path_invalid",
                "Archive contains an unsafe path",
                false,
            ));
        }
        let clean = parts.join("/");
        if names.contains(&clean) || forbidden.contains(&clean) || forbidden.contains(&parts[0]) {
            return Err(env_err(
                "source_path_invalid",
                "Duplicate or reserved archive path",
                false,
            ));
        }
        names.insert(clean.clone());
        let external_attr = entry
            .get("external_attr")
            .and_then(as_strict_u64)
            .unwrap_or(0);
        let mode = external_attr >> 16;
        let kind = mode & S_IFMT;
        let is_dir = entry
            .get("is_dir")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_dir {
            if kind != 0 && kind != S_IFDIR {
                return Err(env_err(
                    "source_type_invalid",
                    "Invalid archive directory",
                    false,
                ));
            }
            continue;
        }
        let flag_bits = entry.get("flag_bits").and_then(as_strict_u64).unwrap_or(0);
        if (kind != 0 && kind != S_IFREG) || (flag_bits & 1) != 0 {
            return Err(env_err(
                "source_type_invalid",
                "Only unencrypted regular source files allowed",
                false,
            ));
        }
        let file_size = entry.get("file_size").and_then(as_strict_u64).unwrap_or(0);
        total = total.saturating_add(file_size);
        let chmod_mode: u32 = if (mode & 0o111) != 0 { 0o700 } else { 0o600 };
        files.push(json!({
            "index": idx,
            "name": clean,
            "parts": parts,
            "file_size": file_size,
            "chmod_mode": chmod_mode
        }));
        if total > byte_limit || files.len() > file_limit {
            return Err(env_err(
                "source_limit",
                "Expanded source exceeds byte/file bound",
                false,
            ));
        }
    }

    if files.is_empty() {
        return Err(env_err(
            "source_empty",
            "Source archive contains no files",
            false,
        ));
    }
    Ok(json!({ "files": files }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_job_spec() -> Value {
        json!({
            "version": 1,
            "project": "demo",
            "command": ["python3", "gpu_smoke.py"],
            "source": {"sha256": "a".repeat(64), "uri": "artifact:source"},
            "resources": {"cpu": 2, "memory_gib": 8, "gpu_count": 1},
            "limits": {"runtime_seconds": 180, "gpu_seconds": 180, "result_bytes": 1048576},
            "outputs": ["smoke-result.json"],
            "provider_options": {}
        })
    }

    #[test]
    fn job_spec_enforces_all_attempt_gpu_budget() {
        let mut spec = sample_job_spec();
        assert!(validate_job_spec_value(&spec).is_ok());
        spec["recovery"] = json!({
            "max_attempts": 3,
            "restart_safe": true,
            "allowed_reason": "scheduler_preemption"
        });
        assert_eq!(
            validate_job_spec_value(&spec).unwrap_err().code.as_deref(),
            Some("invalid_job_spec")
        );
        spec["limits"]["gpu_seconds"] = json!(540);
        assert!(validate_job_spec_value(&spec).is_ok());
    }

    #[test]
    fn job_status_rejects_unproven_success_and_bad_discrepancies() {
        let rec = json!({"phase": "queued"});
        let err = job_status_transition(&json!({
            "record": rec,
            "snapshot": {"state": "succeeded", "exit_code": false}
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("provider_protocol"));

        let err2 = job_status_transition(&json!({
            "record": rec,
            "snapshot": {"state": "running", "exit_code": null, "discrepancies": [{"code": "x", "message": "y"}]}
        }))
        .unwrap_err();
        assert_eq!(err2.code.as_deref(), Some("provider_protocol"));

        let ok = job_status_transition(&json!({
            "record": rec,
            "snapshot": {"state": "succeeded", "exit_code": 0, "discrepancies": [{"code": "over", "message": "m"}]}
        }))
        .unwrap();
        assert_eq!(ok["changed"], true);
        assert_eq!(ok["record"]["phase"], "succeeded");
    }

    #[test]
    fn source_entries_reject_traversal_and_symlink() {
        let err = job_source_validate_entries(&json!({
            "entries": [{"filename": "../escape", "is_dir": false, "external_attr": 0, "flag_bits": 0, "file_size": 3}],
            "byte_limit": 4096,
            "file_limit": 10,
            "reserved": []
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("source_path_invalid"));

        let symlink_attr = (0o120777_u64) << 16;
        let err2 = job_source_validate_entries(&json!({
            "entries": [{"filename": "link", "is_dir": false, "external_attr": symlink_attr, "flag_bits": 0, "file_size": 3}],
            "byte_limit": 4096,
            "file_limit": 10,
            "reserved": []
        }))
        .unwrap_err();
        assert_eq!(err2.code.as_deref(), Some("source_type_invalid"));
    }
}
