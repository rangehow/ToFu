//! Configuration normalization, lifecycle transitions, and assignment envelopes
//! for `cost_experiments`.

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::experiments::{builtins, contracts};
use crate::server_config::static_document;

use super::{
    bad_request, parse_bounded_int, py_str_or_empty, py_truthy, safe_int, transition_error,
    ParsedInt,
};

pub(crate) const DEFAULT_EXPERIMENT_ID: &str = "context-cost-v1";

pub(crate) fn shipped_spec() -> &'static Value {
    &static_document()["default_cost_experiment"]["spec"]
}

pub(crate) fn context_cost_spec(parameters: &Value) -> CoreUtilsResult<Value> {
    let raw = builtins::build_context_cost_raw_spec(parameters)?;
    let prepared = contracts::prepare_spec_resolution(&raw)?;
    // The shipped spec pins the provider fingerprints used in existing outcomes.
    // Configuration changes allocation and analysis settings, not the providers.
    let native = shipped_spec();
    let arms = raw["arms"]
        .as_array()
        .ok_or_else(|| CoreUtilsError::value_error("context-cost specification has no arms"))?;
    let installed = native["arms"]
        .as_array()
        .ok_or_else(|| CoreUtilsError::value_error("context-cost providers are unavailable"))?;
    let resolved_arms = arms
        .iter()
        .map(|arm| {
            let mut resolved = installed
                .iter()
                .find(|candidate| {
                    candidate["id"] == arm["id"]
                        && candidate["strategy"]["pluginId"] == arm["strategy"]["pluginId"]
                        && candidate["strategy"]["strategyId"] == arm["strategy"]["strategyId"]
                        && candidate["strategy"]["pluginVersion"]
                            == arm["strategy"]["pluginVersion"]
                })
                .cloned()
                .ok_or_else(|| {
                    CoreUtilsError::value_error("context-cost strategy is unavailable")
                })?;
            resolved["allocationBps"] = arm["allocationBps"].clone();
            resolved["strategy"]["config"] = arm["strategy"]["config"].clone();
            Ok(resolved)
        })
        .collect::<CoreUtilsResult<Vec<_>>>()?;
    contracts::finalize_spec_resolution(&json!({
        "prepared": prepared,
        "resolvedArms": resolved_arms,
        "resolvedMetrics": native["metrics"],
        "resolvedAnalyzer": native["analyzer"],
    }))
}

/// Normalize the context-cost configuration using the installed provider pins.
pub fn normalize_config(raw: &Value, strict: bool) -> CoreUtilsResult<Value> {
    let parsed = op_normalize_config_parse(&json!({"raw": raw, "strict": strict}))?;
    let current = context_cost_spec(&json!({
        "experiment_id": parsed["experiment_id"],
        "traffic_percent": parsed["traffic_percent"],
        "treatment_percent": parsed["treatment_percent"],
        "minimum_sample_size": parsed["min_sample_size"],
    }))?;
    let persisted = if parsed["needs_validate_spec"] == true {
        contracts::validate_resolved_spec(&raw["spec"], None).map(Some)
    } else {
        Ok(None)
    };
    let invalid = persisted.is_err();
    if strict {
        if let Err(error) = &persisted {
            return Err(bad_request(
                format!("invalid persisted experiment spec: {error}"),
                "spec",
            ));
        }
    }
    let normalized = op_normalize_config_finalize(&json!({
        "strict": strict,
        "parsed": parsed,
        "current_spec": current,
        "persisted_spec": persisted.unwrap_or_default(),
        "persisted_spec_invalid": invalid,
    }))?;
    Ok(normalized["config"].clone())
}

/// Validate a save against the current document while its writer holds the lock.
/// Return only an effective change so an unchanged Save preserves the file.
pub fn update_config(
    previous: Option<&Value>,
    raw: &Value,
    transition_time: i64,
) -> CoreUtilsResult<Option<Value>> {
    let current = normalize_config(raw, true)?;
    let previous = previous
        .filter(|value| value.as_object().is_some_and(|fields| !fields.is_empty()))
        .map(|value| normalize_config(value, false))
        .transpose()?;
    let updated = op_validate_transition(&json!({
        "previous": previous,
        "current": current,
        "transition_time": transition_time,
    }))?;
    let effective_previous = match previous {
        Some(value) => value,
        None => normalize_config(&Value::Null, false)?,
    };
    Ok((updated != effective_previous).then_some(updated))
}

fn is_valid_experiment_id(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn default_arm_policies() -> Value {
    json!({
        "control": {"mcpToolExposure": "inline"},
        "optimized": {"mcpToolExposure": "auto"},
    })
}

fn push_log(logs: &mut Vec<Value>, level: &str, message: String) {
    logs.push(json!({
        "level": level,
        "message": message,
    }));
}

struct BoundedSpec<'a> {
    field: &'a str,
    default: i64,
    minimum: i64,
    maximum: i64,
    strict: bool,
}

fn bounded_number(
    raw: Option<&Value>,
    spec: &BoundedSpec<'_>,
    logs: &mut Vec<Value>,
) -> CoreUtilsResult<i64> {
    let Some(val) = raw else {
        return Ok(spec.default);
    };
    if val.is_null() {
        return Ok(spec.default);
    }
    if val.is_boolean() {
        if spec.strict {
            return Err(bad_request(
                format!("{} must be an integer", spec.field),
                spec.field,
            ));
        }
        return Ok(spec.default);
    }
    match parse_bounded_int(val) {
        ParsedInt::Invalid => {
            if spec.strict {
                return Err(bad_request(
                    format!("{} must be an integer", spec.field),
                    spec.field,
                ));
            }
            push_log(
                logs,
                "warning",
                format!(
                    "[CostExperiment] invalid {}={}; using {}",
                    spec.field, val, spec.default
                ),
            );
            Ok(spec.default)
        }
        ParsedInt::OutOfRange => {
            if spec.strict {
                return Err(bad_request(
                    format!(
                        "{} must be between {} and {}",
                        spec.field, spec.minimum, spec.maximum
                    ),
                    spec.field,
                ));
            }
            push_log(
                logs,
                "warning",
                format!(
                    "[CostExperiment] out-of-range {}={}; using {}",
                    spec.field, val, spec.default
                ),
            );
            Ok(spec.default)
        }
        ParsedInt::Value(v) => {
            if v < spec.minimum || v > spec.maximum {
                if spec.strict {
                    return Err(bad_request(
                        format!(
                            "{} must be between {} and {}",
                            spec.field, spec.minimum, spec.maximum
                        ),
                        spec.field,
                    ));
                }
                push_log(
                    logs,
                    "warning",
                    format!(
                        "[CostExperiment] out-of-range {}={}; using {}",
                        spec.field, val, spec.default
                    ),
                );
                return Ok(spec.default);
            }
            Ok(v)
        }
    }
}

pub(crate) fn op_normalize_config_parse(payload: &Value) -> CoreUtilsResult<Value> {
    let strict = payload
        .get("strict")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_is_dict = payload
        .get("raw_is_dict")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| payload.get("raw").is_some_and(Value::is_object));

    let empty_map = Map::new();
    let raw_map: &Map<String, Value> = if raw_is_dict {
        match payload.get("raw").and_then(Value::as_object) {
            Some(m) => m,
            None => {
                if strict {
                    return Err(bad_request("cost_experiment must be a JSON object", ""));
                }
                &empty_map
            }
        }
    } else {
        if strict {
            return Err(bad_request("cost_experiment must be a JSON object", ""));
        }
        &empty_map
    };

    let mut logs: Vec<Value> = Vec::new();

    let mut enabled = match raw_map.get("enabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            if strict {
                return Err(bad_request("enabled must be a boolean", "enabled"));
            }
            false
        }
    };

    let mut lifecycle_invalid_reason = String::new();
    let lifecycle: String = match raw_map.get("lifecycle") {
        Some(val) if !val.is_null() => match val.as_str() {
            Some(lc @ ("draft" | "running" | "sealed")) => {
                if lc == "sealed" && enabled {
                    if strict {
                        return Err(bad_request(
                            "a sealed experiment cannot be enabled; choose a new experiment_id",
                            "enabled",
                        ));
                    }
                    lifecycle_invalid_reason = "sealed_experiment_reopened".to_owned();
                    enabled = false;
                    "sealed".to_owned()
                } else if enabled {
                    "running".to_owned()
                } else if lc == "sealed" {
                    "sealed".to_owned()
                } else {
                    "draft".to_owned()
                }
            }
            _ => {
                if strict {
                    return Err(bad_request(
                        "lifecycle must be draft, running, or sealed",
                        "lifecycle",
                    ));
                }
                push_log(
                    &mut logs,
                    "error",
                    format!("[CostExperiment] invalid lifecycle={val}; disabling"),
                );
                lifecycle_invalid_reason = "invalid_lifecycle".to_owned();
                enabled = false;
                "draft".to_owned()
            }
        },
        _ => {
            if enabled {
                "running".to_owned()
            } else {
                "draft".to_owned()
            }
        }
    };

    let mut experiment_id = match raw_map.get("experiment_id") {
        Some(v) if py_truthy(v) => py_str_or_empty(Some(v)).trim().to_owned(),
        _ => DEFAULT_EXPERIMENT_ID.to_owned(),
    };
    if !is_valid_experiment_id(&experiment_id) {
        if strict {
            return Err(bad_request(
                "experiment_id must contain 1-80 letters, numbers, dot, underscore, or hyphen characters",
                "experiment_id",
            ));
        }
        push_log(
            &mut logs,
            "warning",
            format!(
                "[CostExperiment] invalid experiment_id={experiment_id:?}; using {DEFAULT_EXPERIMENT_ID}"
            ),
        );
        experiment_id = DEFAULT_EXPERIMENT_ID.to_owned();
    }

    let traffic_percent = bounded_number(
        raw_map.get("traffic_percent"),
        &BoundedSpec {
            field: "traffic_percent",
            default: 10,
            minimum: 0,
            maximum: 100,
            strict,
        },
        &mut logs,
    )?;
    let treatment_percent = bounded_number(
        raw_map.get("treatment_percent"),
        &BoundedSpec {
            field: "treatment_percent",
            default: 50,
            minimum: 0,
            maximum: 100,
            strict,
        },
        &mut logs,
    )?;
    let empty_arm = enabled && (treatment_percent == 0 || treatment_percent == 100);
    if empty_arm && strict {
        return Err(bad_request(
            "treatment_percent must be between 1 and 99 when enabled",
            "treatment_percent",
        ));
    }
    let min_sample_size = bounded_number(
        raw_map.get("min_sample_size"),
        &BoundedSpec {
            field: "min_sample_size",
            default: 20,
            minimum: 2,
            maximum: 10_000,
            strict,
        },
        &mut logs,
    )?;
    let started_at_ms = bounded_number(
        raw_map.get("started_at_ms"),
        &BoundedSpec {
            field: "started_at_ms",
            default: 0,
            minimum: 0,
            maximum: 9_999_999_999_999,
            strict,
        },
        &mut logs,
    )?;
    let sealed_at_ms = bounded_number(
        raw_map.get("sealed_at_ms"),
        &BoundedSpec {
            field: "sealed_at_ms",
            default: 0,
            minimum: 0,
            maximum: 9_999_999_999_999,
            strict,
        },
        &mut logs,
    )?;

    let mut needs_validate_spec = false;
    let mut stale_derived_fields = false;
    if let Some(spec_map) = raw_map.get("spec").and_then(Value::as_object) {
        let spec_exp_id = py_str_or_empty(spec_map.get("experimentId"));
        if spec_exp_id == experiment_id {
            needs_validate_spec = true;
        } else {
            stale_derived_fields = true;
        }
    }

    let raw_spec_digest = if stale_derived_fields {
        String::new()
    } else {
        py_str_or_empty(raw_map.get("spec_digest"))
            .trim()
            .to_owned()
    };

    Ok(json!({
        "enabled": enabled,
        "lifecycle": lifecycle,
        "experiment_id": experiment_id,
        "traffic_percent": traffic_percent,
        "treatment_percent": treatment_percent,
        "min_sample_size": min_sample_size,
        "started_at_ms": started_at_ms,
        "sealed_at_ms": sealed_at_ms,
        "lifecycle_invalid_reason": lifecycle_invalid_reason,
        "empty_arm": empty_arm,
        "needs_validate_spec": needs_validate_spec,
        "stale_derived_fields": stale_derived_fields,
        "raw_spec_digest": raw_spec_digest,
        "logs": logs,
    }))
}

pub(crate) fn op_normalize_config_finalize(payload: &Value) -> CoreUtilsResult<Value> {
    let parsed = payload
        .get("parsed")
        .and_then(Value::as_object)
        .ok_or_else(|| bad_request("parsed config is required", ""))?;
    let strict = payload
        .get("strict")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let capability_failed = payload
        .get("capability_failed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let persisted_spec_invalid = payload
        .get("persisted_spec_invalid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let arms = payload
        .get("arm_policies")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(default_arm_policies);

    let enabled = parsed
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lifecycle = parsed
        .get("lifecycle")
        .and_then(Value::as_str)
        .unwrap_or("draft")
        .to_owned();
    let experiment_id = parsed
        .get("experiment_id")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_EXPERIMENT_ID)
        .to_owned();
    let traffic_percent = parsed
        .get("traffic_percent")
        .and_then(Value::as_i64)
        .unwrap_or(10);
    let treatment_percent = parsed
        .get("treatment_percent")
        .and_then(Value::as_i64)
        .unwrap_or(50);
    let min_sample_size = parsed
        .get("min_sample_size")
        .and_then(Value::as_i64)
        .unwrap_or(20);
    let started_at_ms = parsed
        .get("started_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let sealed_at_ms = parsed
        .get("sealed_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut logs: Vec<Value> = Vec::new();

    if capability_failed {
        let final_lifecycle = if lifecycle == "running" {
            "sealed".to_owned()
        } else {
            lifecycle
        };
        let config = json!({
            "enabled": false,
            "lifecycle": final_lifecycle,
            "experiment_id": experiment_id,
            "traffic_percent": traffic_percent,
            "treatment_percent": treatment_percent,
            "min_sample_size": min_sample_size,
            "started_at_ms": started_at_ms,
            "sealed_at_ms": sealed_at_ms,
            "assignment_unit": "conversation",
            "sticky": true,
            "arms": arms,
            "invalid_reason": "capability_resolution_failed",
        });
        return Ok(json!({ "config": config, "logs": logs }));
    }

    let current_spec = payload
        .get("current_spec")
        .filter(|v| v.is_object())
        .ok_or_else(|| bad_request("current_spec is required", ""))?;
    let persisted_spec = payload.get("persisted_spec").filter(|v| v.is_object());

    let lifecycle_invalid_reason = parsed
        .get("lifecycle_invalid_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let empty_arm = parsed
        .get("empty_arm")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut invalid_reason = if !lifecycle_invalid_reason.is_empty() {
        lifecycle_invalid_reason.to_owned()
    } else if empty_arm {
        "empty_experiment_arm".to_owned()
    } else {
        String::new()
    };

    if persisted_spec_invalid {
        invalid_reason = "invalid_persisted_spec".to_owned();
    }

    let mut supplied_digest = parsed
        .get("raw_spec_digest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if let Some(p_spec) = persisted_spec {
        let persisted_digest = p_spec
            .get("specDigest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !supplied_digest.is_empty() && supplied_digest != persisted_digest {
            if strict {
                return Err(bad_request(
                    "spec_digest does not match the persisted spec",
                    "spec_digest",
                ));
            }
            invalid_reason = "invalid_persisted_spec".to_owned();
        }
        supplied_digest = persisted_digest;
    }

    let current_digest = current_spec
        .get("specDigest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !supplied_digest.is_empty() && supplied_digest != current_digest {
        if strict {
            return Err(bad_request(
                "experiment specification changed; choose a new experiment_id",
                "experiment_id",
            ));
        }
        if invalid_reason.is_empty() {
            invalid_reason = "strategy_spec_changed".to_owned();
        }
        push_log(
            &mut logs,
            "error",
            format!(
                "[CostExperiment] spec drift for experiment={experiment_id}; disabling old run"
            ),
        );
    }

    let effective_spec = persisted_spec.unwrap_or(current_spec);
    let contract_version = effective_spec
        .get("contractVersion")
        .cloned()
        .unwrap_or(Value::Null);
    let effective_digest = effective_spec
        .get("specDigest")
        .cloned()
        .unwrap_or(Value::Null);

    let mut result = Map::new();
    result.insert("enabled".into(), Value::Bool(enabled));
    result.insert("lifecycle".into(), Value::String(lifecycle));
    result.insert("experiment_id".into(), Value::String(experiment_id));
    result.insert("traffic_percent".into(), Value::from(traffic_percent));
    result.insert("treatment_percent".into(), Value::from(treatment_percent));
    result.insert("min_sample_size".into(), Value::from(min_sample_size));
    result.insert("started_at_ms".into(), Value::from(started_at_ms));
    result.insert("sealed_at_ms".into(), Value::from(sealed_at_ms));
    result.insert(
        "assignment_unit".into(),
        Value::String("conversation".into()),
    );
    result.insert("sticky".into(), Value::Bool(true));
    result.insert("arms".into(), arms);
    result.insert("contract_version".into(), contract_version);
    result.insert("spec_digest".into(), effective_digest);
    result.insert("resolved_spec_digest".into(), Value::String(current_digest));
    result.insert("spec".into(), effective_spec.clone());

    if !invalid_reason.is_empty() {
        result.insert("enabled".into(), Value::Bool(false));
        if result.get("lifecycle").and_then(Value::as_str) == Some("running") {
            result.insert("lifecycle".into(), Value::String("sealed".into()));
        }
        result.insert("invalid_reason".into(), Value::String(invalid_reason));
    }

    Ok(json!({
        "config": Value::Object(result),
        "logs": logs,
    }))
}

pub(crate) fn op_validate_transition(payload: &Value) -> CoreUtilsResult<Value> {
    let transition_time = payload
        .get("transition_time")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut current = payload
        .get("current")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| bad_request("current config must be an object", ""))?;
    let current_enabled = current
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let Some(previous) = payload.get("previous").and_then(Value::as_object) else {
        current.insert(
            "lifecycle".into(),
            Value::String(if current_enabled { "running" } else { "draft" }.into()),
        );
        current.insert(
            "started_at_ms".into(),
            Value::from(if current_enabled { transition_time } else { 0 }),
        );
        current.insert("sealed_at_ms".into(), Value::from(0_i64));
        return Ok(Value::Object(current));
    };

    if previous.get("experiment_id") != current.get("experiment_id") {
        current.insert(
            "lifecycle".into(),
            Value::String(if current_enabled { "running" } else { "draft" }.into()),
        );
        current.insert(
            "started_at_ms".into(),
            Value::from(if current_enabled { transition_time } else { 0 }),
        );
        current.insert("sealed_at_ms".into(), Value::from(0_i64));
        return Ok(Value::Object(current));
    }

    let immutable_fields = [
        "traffic_percent",
        "treatment_percent",
        "min_sample_size",
        "spec_digest",
    ];
    let mut changed: Vec<&str> = Vec::new();
    for field in immutable_fields {
        if previous.get(field) != current.get(field) {
            changed.push(field);
        }
    }
    if !changed.is_empty() {
        return Err(transition_error(format!(
            "change experiment_id before changing immutable experiment fields: {}",
            changed.join(", ")
        )));
    }

    let prev_enabled = previous
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let previous_lifecycle = previous
        .get("lifecycle")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if prev_enabled { "running" } else { "draft" });

    let prev_started = previous
        .get("started_at_ms")
        .cloned()
        .unwrap_or_else(|| Value::from(0_i64));
    let prev_sealed = previous
        .get("sealed_at_ms")
        .cloned()
        .unwrap_or_else(|| Value::from(0_i64));

    if previous_lifecycle == "sealed" {
        if current_enabled {
            return Err(transition_error(
                "sealed experiment IDs cannot be restarted; choose a new experiment_id",
            ));
        }
        current.insert("lifecycle".into(), Value::String("sealed".into()));
        current.insert("started_at_ms".into(), prev_started);
        current.insert("sealed_at_ms".into(), prev_sealed);
    } else if previous_lifecycle == "running" {
        current.insert(
            "lifecycle".into(),
            Value::String(if current_enabled { "running" } else { "sealed" }.into()),
        );
        current.insert("started_at_ms".into(), prev_started);
        if current_enabled {
            current.insert("sealed_at_ms".into(), prev_sealed);
        } else {
            let started_i = safe_int(previous.get("started_at_ms"));
            current.insert(
                "sealed_at_ms".into(),
                Value::from(transition_time.max(started_i)),
            );
        }
    } else {
        current.insert(
            "lifecycle".into(),
            Value::String(if current_enabled { "running" } else { "draft" }.into()),
        );
        current.insert(
            "started_at_ms".into(),
            Value::from(if current_enabled { transition_time } else { 0 }),
        );
        current.insert("sealed_at_ms".into(), Value::from(0_i64));
    }

    Ok(Value::Object(current))
}

#[cfg(test)]
fn base_envelope(cfg: &Map<String, Value>) -> Map<String, Value> {
    let exp_id = cfg
        .get("experiment_id")
        .cloned()
        .unwrap_or_else(|| Value::String(DEFAULT_EXPERIMENT_ID.into()));
    let mut base = Map::new();
    base.insert(
        "contractVersion".into(),
        cfg.get("contract_version").cloned().unwrap_or(Value::Null),
    );
    base.insert("experimentId".into(), exp_id.clone());
    base.insert("experiment_id".into(), exp_id);
    base.insert(
        "specDigest".into(),
        cfg.get("spec_digest").cloned().unwrap_or(Value::Null),
    );
    base.insert(
        "assignmentUnit".into(),
        Value::String("conversation".into()),
    );
    base.insert("status".into(), Value::String("off".into()));
    base.insert(
        "exposureStatus".into(),
        Value::String("not_applicable".into()),
    );
    base
}

#[cfg(test)]
pub(crate) fn op_assignment_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| bad_request("config must be an object", ""))?;
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("assign");
    let enabled = cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let conv_id = py_str_or_empty(payload.get("conv_id")).trim().to_owned();
    let owner_missing = payload
        .get("owner_missing")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut env = base_envelope(cfg);
    match mode {
        "assign" => {
            if !enabled {
                return Ok(json!({
                    "proceed": false,
                    "assignment": Value::Object(env),
                }));
            }
            if conv_id.is_empty() {
                env.insert("status".into(), Value::String("excluded".into()));
                env.insert(
                    "reason".into(),
                    Value::String("missing_conversation_id".into()),
                );
                return Ok(json!({
                    "proceed": false,
                    "assignment": Value::Object(env),
                }));
            }
            Ok(json!({
                "proceed": true,
                "conv_id": conv_id,
            }))
        }
        "missing_owner_assign" => {
            env.insert("status".into(), Value::String("excluded".into()));
            env.insert("exposureStatus".into(), Value::String("not_applied".into()));
            env.insert(
                "reason".into(),
                Value::String("missing_owner_identity".into()),
            );
            Ok(json!({ "assignment": Value::Object(env) }))
        }
        "apply" => {
            if !enabled {
                return Ok(json!({
                    "proceed": false,
                    "attach": false,
                }));
            }
            if owner_missing {
                env.insert("status".into(), Value::String("excluded".into()));
                env.insert("exposureStatus".into(), Value::String("not_applied".into()));
                env.insert(
                    "reason".into(),
                    Value::String("missing_owner_identity".into()),
                );
                return Ok(json!({
                    "proceed": false,
                    "attach": true,
                    "assignment": Value::Object(env),
                }));
            }
            if conv_id.is_empty() {
                env.insert("status".into(), Value::String("excluded".into()));
                env.insert("exposureStatus".into(), Value::String("not_applied".into()));
                env.insert(
                    "reason".into(),
                    Value::String("missing_conversation_id".into()),
                );
                return Ok(json!({
                    "proceed": false,
                    "attach": true,
                    "assignment": Value::Object(env),
                }));
            }
            Ok(json!({
                "proceed": true,
                "conv_id": conv_id,
            }))
        }
        "application_failed" => {
            env.insert("status".into(), Value::String("application_failed".into()));
            env.insert("exposureStatus".into(), Value::String("failed".into()));
            env.insert(
                "reason".into(),
                Value::String("experiment_capability_unavailable".into()),
            );
            Ok(json!({ "assignment": Value::Object(env) }))
        }
        other => Err(bad_request(
            format!("unknown assignment envelope mode: {other}"),
            "mode",
        )),
    }
}
