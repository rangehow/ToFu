#![forbid(unsafe_code)]
//! EnvironmentService workflow state machine, record verification, and transitions.

use crate::environments::contracts::validate_spec_value;
use crate::environments::json_schema::{canonical_json, canonical_value, env_err, seal_value};
use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

fn is_inflight(phase: &str) -> bool {
    matches!(
        phase,
        "creating_image" | "starting_build" | "creating_workspace" | "activating_workspace"
    )
}

pub fn service_validate_catalog(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("query");
    match mode {
        "query" => {
            let project = payload.get("project").and_then(Value::as_str);
            let query = payload.get("query").and_then(Value::as_str);
            let valid = project.is_some_and(|p| !p.is_empty() && p.chars().count() <= 128)
                && query.is_some_and(|q| q.chars().count() <= 256);
            if !valid {
                return Err(env_err(
                    "invalid_catalog_query",
                    "Bounded project and search query required",
                    false,
                ));
            }
            Ok(json!({ "ok": true }))
        }
        "result" => {
            let raw = payload.get("result").unwrap_or(&Value::Null);
            canonical_json(raw)?;
            Ok(canonical_value(raw))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown service_validate_catalog mode: {mode}"
        ))),
    }
}

pub fn service_plan_record(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("validate");
    match mode {
        "validate" => {
            let req_id = payload.get("request_id").and_then(Value::as_str);
            if !req_id.is_some_and(|r| !r.is_empty() && r.chars().count() <= 128) {
                return Err(env_err(
                    "invalid_request",
                    "A bounded request identifier is required",
                    false,
                ));
            }
            let provider_id = payload.get("provider_id").and_then(Value::as_str);
            if !provider_id.is_some_and(|p| !p.is_empty() && p.chars().count() <= 64) {
                return Err(env_err(
                    "invalid_provider",
                    "A bounded provider identifier is required",
                    false,
                ));
            }
            let spec = payload.get("spec").unwrap_or(&Value::Null);
            let clean = validate_spec_value(spec)?;
            Ok(json!({ "clean_spec": clean }))
        }
        "build" => {
            let provider_id = payload
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let clean_spec = payload.get("clean_spec").unwrap_or(&Value::Null);
            let evidence = payload.get("evidence").unwrap_or(&Value::Null);
            let project_root = payload
                .get("project_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            let request_id = payload
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let approved = json!({
                "provider": provider_id,
                "spec": clean_spec,
                "evidence": evidence,
                "project_root": project_root,
                "scope": scope
            });
            let digest = seal_value(&approved)?;
            let op_seal = seal_value(&json!([scope, request_id]))?;
            let operation_id = op_seal[..32].to_string();
            let record = json!({
                "operation_id": operation_id,
                "plan_hash": digest,
                "plan": approved,
                "phase": "planned",
                "image_id": "",
                "workspace_id": "",
                "error": ""
            });
            Ok(json!({
                "operation_id": operation_id,
                "plan_hash": digest,
                "record": record
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown service_plan_record mode: {mode}"
        ))),
    }
}

pub fn service_verify_record(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("record").unwrap_or(&Value::Null);
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let project_root = payload
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    canonical_json(raw)?;
    let record = canonical_value(raw);
    let plan = record.get("plan").unwrap_or(&Value::Null);
    if plan.get("scope").and_then(Value::as_str) != Some(scope)
        || plan.get("project_root").and_then(Value::as_str) != Some(project_root)
    {
        return Err(env_err(
            "scope_changed",
            "Operation belongs to a different project scope",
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
            "Immutable plan seal does not match",
            false,
        ));
    }
    Ok(record)
}

pub fn service_apply_transition(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("check");
    match mode {
        "check_approval" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let plan_hash = payload
                .get("plan_hash")
                .and_then(Value::as_str)
                .unwrap_or("");
            let record_hash = record
                .get("plan_hash")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(approved_plan) = payload.get("approved_plan") {
                if !approved_plan.is_null() && seal_value(approved_plan)? != record_hash {
                    return Err(env_err(
                        "approval_scope_changed",
                        "Presented approval plan does not match immutable scope",
                        false,
                    ));
                }
            }
            if record_hash != plan_hash {
                return Err(env_err(
                    "approval_required",
                    "Exact plan authorization is required",
                    false,
                ));
            }
            Ok(json!({ "ok": true }))
        }
        "plan_stage" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let phase = record.get("phase").and_then(Value::as_str).unwrap_or("");
            if is_inflight(phase) || phase == "uncertain" {
                return Ok(json!({ "action": "noop" }));
            }
            let transition = match phase {
                "planned" => Some(("creating_image", "image_created")),
                "image_created" => Some(("starting_build", "building")),
                "image_ready" => Some(("creating_workspace", "workspace_created")),
                "workspace_created" => Some(("activating_workspace", "activating")),
                _ => None,
            };
            let Some((inflight, done)) = transition else {
                return Ok(json!({ "action": "noop" }));
            };
            Ok(json!({
                "action": "claim",
                "phase": phase,
                "inflight": inflight,
                "done": done
            }))
        }
        "prepare_claim" => {
            let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let revalidated = payload.get("revalidated_evidence").unwrap_or(&Value::Null);
            let expected = record
                .get("plan")
                .and_then(|p| p.get("evidence"))
                .unwrap_or(&Value::Null);
            if canonical_value(revalidated) != canonical_value(expected) {
                return Err(env_err(
                    "provider_changed",
                    "Provider admission changed; create a new plan",
                    false,
                ));
            }
            let inflight = payload
                .get("inflight")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let timeout = payload
                .get("operation_timeout")
                .and_then(Value::as_f64)
                .unwrap_or(600.0);
            let bounded = timeout.clamp(1.0, 3600.0);
            let claim_until = now + bounded + 10.0;
            if let Value::Object(ref mut map) = record {
                map.insert("phase".to_string(), Value::String(inflight.to_string()));
                map.insert("claim_until".to_string(), json!(claim_until));
            }
            canonical_json(&record)?;
            Ok(json!({ "record": canonical_value(&record) }))
        }
        "settle" => {
            let mut record = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
            let inflight = payload
                .get("inflight")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut done = payload
                .get("done")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let err_obj = payload.get("error").and_then(Value::as_object);

            if let Some(err) = err_obj {
                let is_env = err
                    .get("is_env_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let uncertain = err
                    .get("uncertain")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let code = err
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("external_outcome_unknown");
                if let Value::Object(ref mut map) = record {
                    map.insert(
                        "phase".to_string(),
                        Value::String(
                            if is_env && !uncertain {
                                "failed"
                            } else {
                                "uncertain"
                            }
                            .to_string(),
                        ),
                    );
                    map.insert(
                        "uncertain_phase".to_string(),
                        Value::String(inflight.to_string()),
                    );
                    map.insert("error".to_string(), Value::String(code.to_string()));
                }
                return Ok(json!({ "record": canonical_value(&record) }));
            }

            let mut protocol_error = false;
            if let Value::Object(ref mut map) = record {
                if phase == "planned" {
                    let id_val = payload.get("image_id").unwrap_or(&Value::Null);
                    match id_val.as_str() {
                        Some(s) if !s.is_empty() && s.chars().count() <= 512 => {
                            map.insert("image_id".to_string(), Value::String(s.to_string()));
                        }
                        _ => protocol_error = true,
                    }
                } else if phase == "image_ready" {
                    let id_val = payload.get("workspace_id").unwrap_or(&Value::Null);
                    match id_val.as_str() {
                        Some(s) if !s.is_empty() && s.chars().count() <= 512 => {
                            map.insert("workspace_id".to_string(), Value::String(s.to_string()));
                        }
                        _ => protocol_error = true,
                    }
                } else if phase == "workspace_created"
                    && !payload
                        .get("activated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    done = "workspace_created".to_string();
                }

                if !protocol_error {
                    for field in ["image_id", "workspace_id"] {
                        if let Some(s) = map.get(field).and_then(Value::as_str) {
                            if s.chars().count() > 512 {
                                protocol_error = true;
                                break;
                            }
                        }
                    }
                }

                if protocol_error {
                    map.insert("phase".to_string(), Value::String("uncertain".to_string()));
                    map.insert(
                        "uncertain_phase".to_string(),
                        Value::String(inflight.to_string()),
                    );
                    map.insert(
                        "error".to_string(),
                        Value::String("provider_protocol".to_string()),
                    );
                } else {
                    map.insert("phase".to_string(), Value::String(done));
                }
            }
            Ok(json!({ "record": canonical_value(&record) }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown service_apply_transition mode: {mode}"
        ))),
    }
}

pub fn service_status_transition(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("decide");
    match mode {
        "decide" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let phase = record.get("phase").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let claim_until = record
                .get("claim_until")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if is_inflight(phase) && now < claim_until {
                return Ok(json!({ "action": "noop" }));
            }
            if is_inflight(phase) || phase == "uncertain" {
                return Ok(json!({ "action": "reconcile" }));
            }
            if matches!(phase, "building" | "activating") {
                return Ok(json!({ "action": "poll", "phase": phase }));
            }
            Ok(json!({ "action": "noop" }))
        }
        "apply_reconcile" => {
            let original = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let mut record = original.clone();
            let phase = record
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let reconciled = payload.get("reconciled").unwrap_or(&Value::Null);

            if reconciled.is_null() {
                if let Value::Object(ref mut map) = record {
                    map.insert("phase".to_string(), Value::String("uncertain".to_string()));
                }
            } else {
                let Some(rec_obj) = reconciled.as_object() else {
                    return Err(env_err(
                        "provider_protocol",
                        "Invalid reconciliation evidence",
                        false,
                    ));
                };
                for key in rec_obj.keys() {
                    if !matches!(key.as_str(), "phase" | "image_id" | "workspace_id") {
                        return Err(env_err(
                            "provider_protocol",
                            "Invalid reconciliation evidence",
                            false,
                        ));
                    }
                }
                let origin = record
                    .get("uncertain_phase")
                    .and_then(Value::as_str)
                    .unwrap_or(&phase);
                let next_phase = rec_obj.get("phase").and_then(Value::as_str).unwrap_or("");
                let allowed = match origin {
                    "creating_image" => matches!(next_phase, "image_created"),
                    "starting_build" => matches!(next_phase, "building" | "image_ready"),
                    "creating_workspace" | "activating_workspace" => {
                        matches!(next_phase, "workspace_created" | "activating")
                    }
                    _ => false,
                };
                if !allowed {
                    return Err(env_err(
                        "provider_protocol",
                        "Invalid reconciliation phase",
                        false,
                    ));
                }
                for field in ["image_id", "workspace_id"] {
                    if let Some(val) = rec_obj.get(field) {
                        let existing = record[field].as_str().filter(|id| !id.is_empty());
                        let ok = val.as_str().is_some_and(|s| {
                            !s.is_empty()
                                && s.chars().count() <= 512
                                && existing.is_none_or(|id| id == s)
                        });
                        if !ok {
                            return Err(env_err(
                                "provider_protocol",
                                "Invalid reconciled resource identifier",
                                false,
                            ));
                        }
                    }
                }
                let required = if matches!(origin, "creating_workspace" | "activating_workspace") {
                    "workspace_id"
                } else {
                    "image_id"
                };
                if !rec_obj
                    .get(required)
                    .or_else(|| record.get(required))
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
                {
                    return Err(env_err(
                        "provider_protocol",
                        "Reconciliation requires the exact resource identifier",
                        false,
                    ));
                }
                if let Value::Object(ref mut map) = record {
                    for (k, v) in rec_obj {
                        map.insert(k.clone(), v.clone());
                    }
                    map.insert("error".to_string(), Value::String(String::new()));
                }
            }
            let updated = canonical_value(&record);
            let changed = updated != original;
            Ok(json!({ "record": updated, "changed": changed }))
        }
        "apply_snapshot" => {
            let original = canonical_value(payload.get("record").unwrap_or(&Value::Null));
            let mut record = original.clone();
            let phase = record
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            let connection = payload.get("connection").unwrap_or(&Value::Null);
            if let Value::Object(ref mut map) = record {
                if state == "ready" {
                    map.insert(
                        "phase".to_string(),
                        Value::String(
                            if phase == "building" {
                                "image_ready"
                            } else {
                                "ready"
                            }
                            .to_string(),
                        ),
                    );
                    if phase == "activating" {
                        map.insert("connection".to_string(), canonical_value(connection));
                    }
                } else if state == "failed" {
                    map.insert("phase".to_string(), Value::String("failed".to_string()));
                    map.insert(
                        "error".to_string(),
                        Value::String("provider_failed".to_string()),
                    );
                }
            }
            let updated = canonical_value(&record);
            let changed = updated != original;
            Ok(json!({ "record": updated, "changed": changed }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown service_status_transition mode: {mode}"
        ))),
    }
}

pub fn service_view(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("record").unwrap_or(&Value::Null);
    let durable = payload
        .get("durable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    canonical_json(raw)?;
    let mut record = canonical_value(raw);
    let next_action = match record.get("phase").and_then(Value::as_str).unwrap_or("") {
        "planned" | "image_created" | "image_ready" | "workspace_created" => "apply",
        _ => "status",
    };
    if let Value::Object(ref mut map) = record {
        map.insert("durable".to_string(), Value::Bool(durable));
        map.insert(
            "next_action".to_string(),
            Value::String(next_action.to_string()),
        );
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciliation_blocks_stage_skipping() {
        let rec = json!({
            "phase": "uncertain",
            "uncertain_phase": "creating_image",
            "error": "lost_reply"
        });
        let err = service_status_transition(&json!({
            "mode": "apply_reconcile",
            "record": rec,
            "reconciled": {"phase": "ready", "workspace_id": "bad"}
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("provider_protocol"));
        assert!(err.message.contains("phase"));

        let ok = service_status_transition(&json!({
            "mode": "apply_reconcile",
            "record": rec,
            "reconciled": {"phase": "image_created", "image_id": "img-1"}
        }))
        .unwrap();
        assert_eq!(ok["changed"], true);
        assert_eq!(ok["record"]["phase"], "image_created");
        assert_eq!(ok["record"]["error"], "");
    }
}
