//! Deterministic owner-scoped assignment, provider pinning, and metric value validation.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::validate_resolved_spec;
use super::registry::plugin_error;

fn required_identity(val: Option<&Value>, field: &str) -> CoreUtilsResult<String> {
    let raw = match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreUtilsError::value_error(format!(
            "{field} is required for experiment assignment"
        )));
    }
    Ok(trimmed.to_owned())
}

fn subject_digest(owner: &str, assignment_unit: &str, unit: &str) -> String {
    let material = format!("{owner}\0{assignment_unit}\0{unit}");
    hex::encode(Sha256::digest(material.as_bytes()))
}

fn bucket(experiment_id: &str, lane: &str, subject_digest: &str) -> u64 {
    let material = format!("{experiment_id}\0{lane}\0{subject_digest}");
    let digest = Sha256::digest(material.as_bytes());
    let head = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    head % 10_000
}

fn assign_from_resolved(
    resolved: &Map<String, Value>,
    owner_id: Option<&Value>,
    unit_id: Option<&Value>,
) -> CoreUtilsResult<Value> {
    let contract_version = resolved
        .get("contractVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let experiment_id = resolved
        .get("experimentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let spec_digest = resolved
        .get("specDigest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let assignment_unit = resolved
        .get("assignmentUnit")
        .and_then(Value::as_str)
        .unwrap_or("");
    let assignment_algorithm = resolved
        .get("assignmentAlgorithm")
        .and_then(Value::as_str)
        .unwrap_or("");
    let enrollment_bps = resolved
        .get("enrollmentBps")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let owner = required_identity(owner_id, "owner_id")?;
    let unit = required_identity(unit_id, "unit_id")?;
    let subj = subject_digest(&owner, assignment_unit, &unit);
    let enrollment_bucket = bucket(experiment_id, "enrollment", &subj);

    let mut assignment = Map::with_capacity(14);
    assignment.insert(
        "contractVersion".into(),
        Value::String(contract_version.to_owned()),
    );
    assignment.insert(
        "experimentId".into(),
        Value::String(experiment_id.to_owned()),
    );
    assignment.insert("specDigest".into(), Value::String(spec_digest.to_owned()));
    assignment.insert(
        "assignmentUnit".into(),
        Value::String(assignment_unit.to_owned()),
    );
    assignment.insert(
        "assignmentAlgorithm".into(),
        Value::String(assignment_algorithm.to_owned()),
    );
    assignment.insert("subjectDigest".into(), Value::String(subj.clone()));
    assignment.insert("status".into(), Value::String("not_enrolled".to_owned()));
    assignment.insert(
        "exposureStatus".into(),
        Value::String("not_applicable".to_owned()),
    );
    assignment.insert(
        "enrollmentBucket".into(),
        Value::Number(enrollment_bucket.into()),
    );

    if (enrollment_bucket as i64) >= enrollment_bps {
        return Ok(Value::Object(assignment));
    }

    let arm_bucket = bucket(experiment_id, "arm", &subj);
    let arms = resolved
        .get("arms")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CoreUtilsError::value_error("experiment arm allocation did not cover the assignment")
        })?;
    let mut allocation_end: i64 = 0;
    let mut selected: Option<&Map<String, Value>> = None;
    for arm in arms {
        if let Some(arm_map) = arm.as_object() {
            allocation_end += arm_map
                .get("allocationBps")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if (arm_bucket as i64) < allocation_end {
                selected = Some(arm_map);
                break;
            }
        }
    }
    let Some(arm) = selected else {
        return Err(CoreUtilsError::value_error(
            "experiment arm allocation did not cover the assignment",
        ));
    };

    let strategy = arm.get("strategy").cloned().unwrap_or(Value::Null);
    let policy = strategy
        .get("config")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let arm_id = arm.get("id").and_then(Value::as_str).unwrap_or("");

    assignment.insert("status".into(), Value::String("assigned".to_owned()));
    assignment.insert("exposureStatus".into(), Value::String("pending".to_owned()));
    assignment.insert("arm".into(), Value::String(arm_id.to_owned()));
    assignment.insert("armBucket".into(), Value::Number(arm_bucket.into()));
    assignment.insert("strategy".into(), strategy);
    assignment.insert("policy".into(), policy);
    Ok(Value::Object(assignment))
}

/// Deterministic owner-scoped experiment assignment (optionally validating the spec first).
pub fn assign_experiment(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "assign payload must be an object",
        ));
    };
    let spec = map.get("spec").unwrap_or(&Value::Null);
    let validated = map
        .get("validated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resolved = if validated {
        spec.clone()
    } else {
        validate_resolved_spec(spec, None)?
    };
    let Some(resolved_map) = resolved.as_object() else {
        return Err(CoreUtilsError::value_error(
            "resolved spec must be an object",
        ));
    };
    assign_from_resolved(resolved_map, map.get("owner_id"), map.get("unit_id"))
}

/// Verify an installed provider matches the version and digest pinned in a resolved spec.
pub fn check_provider_identity(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(plugin_error("provider identity payload must be an object"));
    };
    let reference = map.get("reference").and_then(Value::as_object);
    let ref_version = reference
        .and_then(|r| r.get("pluginVersion"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ref_digest = reference
        .and_then(|r| r.get("implementationDigest"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = map.get("version").and_then(Value::as_str).unwrap_or("");
    let digest = map
        .get("implementation_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if ref_version != version || ref_digest != digest {
        return Err(plugin_error(
            "installed experiment capability differs from resolved specification",
        ));
    }
    Ok(Value::Bool(true))
}

/// Apply exposure status transition (`excluded`, `failed`, or `applied`) to an assignment record.
pub fn finalize_assignment(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "finalize_assignment payload must be an object",
        ));
    };
    let mut assignment = map
        .get("assignment")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| CoreUtilsError::value_error("assignment must be an object"))?;
    let outcome = map.get("outcome").and_then(Value::as_str).unwrap_or("");
    match outcome {
        "excluded" => {
            let reason = map.get("reason").and_then(Value::as_str).unwrap_or("");
            assignment.insert("status".into(), Value::String("excluded".to_owned()));
            assignment.insert(
                "exposureStatus".into(),
                Value::String("not_applied".to_owned()),
            );
            assignment.insert("reason".into(), Value::String(reason.to_owned()));
        }
        "failed" => {
            assignment.insert(
                "status".into(),
                Value::String("application_failed".to_owned()),
            );
            assignment.insert("exposureStatus".into(), Value::String("failed".to_owned()));
            assignment.insert(
                "reason".into(),
                Value::String("strategy_application_failed".to_owned()),
            );
        }
        "applied" => {
            let now_ms = map
                .get("now_ms")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as i64)
                });
            assignment.insert("exposureStatus".into(), Value::String("applied".to_owned()));
            assignment.insert("exposedAt".into(), Value::Number(now_ms.into()));
        }
        _ => {
            return Err(CoreUtilsError::value_error(format!(
                "unknown assignment outcome: {outcome}"
            )));
        }
    }
    Ok(Value::Object(assignment))
}

/// Validate a resolved spec and return its strategy lookup plan for hot-path compilation.
pub fn compile_application_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let resolved = validate_resolved_spec(spec, None)?;
    let strategies: Vec<Value> = resolved
        .get("arms")
        .and_then(Value::as_array)
        .map(|arms| {
            arms.iter()
                .filter_map(|arm| arm.get("strategy").cloned())
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "resolved": resolved,
        "strategies": strategies,
    }))
}

/// Validate a resolved spec and return its metric lookup plan for compiled extraction.
pub fn compile_metric_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let resolved = validate_resolved_spec(spec, None)?;
    let metrics: Vec<Value> = resolved
        .get("metrics")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let pid = item.get("pluginId").and_then(Value::as_str).unwrap_or("");
                    let mid = item.get("metricId").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "key": format!("{pid}/{mid}"),
                        "reference": item,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "resolved": resolved,
        "metrics": metrics,
    }))
}

/// Validate and normalize extracted metric values (`None`, `bool`, or finite float).
pub fn validate_metric_values(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(values) = payload.get("values").and_then(Value::as_object) else {
        return Err(CoreUtilsError::type_error("values must be an object"));
    };
    let mut out = Map::with_capacity(values.len());
    for (key, value) in values {
        let normalized = match value {
            Value::Null => Value::Null,
            Value::Bool(b) => Value::Bool(*b),
            Value::Number(n) => {
                let Some(f) = n.as_f64() else {
                    return Err(plugin_error(
                        "experiment metric extractor returned a non-finite value",
                    ));
                };
                if !f.is_finite() {
                    return Err(plugin_error(
                        "experiment metric extractor returned a non-finite value",
                    ));
                }
                let num = Number::from_f64(f).ok_or_else(|| {
                    plugin_error("experiment metric extractor returned a non-finite value")
                })?;
                Value::Number(num)
            }
            Value::Object(m)
                if m.len() == 1 && m.get("__nonfinite__") == Some(&Value::Bool(true)) =>
            {
                return Err(plugin_error(
                    "experiment metric extractor returned a non-finite value",
                ));
            }
            _ => {
                return Err(plugin_error(
                    "experiment metric extractor returned a non-numeric value",
                ));
            }
        };
        out.insert(key.clone(), normalized);
    }
    Ok(Value::Object(out))
}
