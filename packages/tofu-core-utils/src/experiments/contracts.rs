//! Canonical JSON, SHA-256 spec digests, and `tofu.experiment/v1` contract validation.

use std::collections::HashSet;

use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const CONTRACT_VERSION: &str = "tofu.experiment/v1";
pub const ASSIGNMENT_ALGORITHM: &str = "sha256-owner-unit-v1";

const ANALYSIS_FIELDS: &[&str] = &[
    "minimumSampleSizePerArm",
    "maximumAssignmentUnits",
    "minimumPricingCoverage",
    "confidence",
    "srmAlpha",
    "qualityNoninferiorityMargin",
    "maximumLatencyRegressionRatio",
    "stoppingRule",
];

const RAW_SPEC_FIELDS: &[&str] = &[
    "contractVersion",
    "experimentId",
    "assignmentUnit",
    "enrollmentBps",
    "arms",
    "metrics",
    "primaryMetric",
    "analyzer",
    "analysis",
];

const RESOLVED_ROOT_FIELDS: &[&str] = &[
    "contractVersion",
    "experimentId",
    "assignmentUnit",
    "assignmentAlgorithm",
    "enrollmentBps",
    "arms",
    "metrics",
    "primaryMetric",
    "analyzer",
    "analysis",
];

pub(crate) fn contract_error(msg: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("ExperimentContractError", msg)
}

pub(crate) fn is_valid_identifier(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn is_valid_version(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'_' | b'-'))
}

pub(crate) fn is_valid_digest(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 64 && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_decimal_digits_and_exp(raw: &str) -> (String, i32) {
    let (mantissa, explicit_exp) = match raw.find(['e', 'E']) {
        Some(idx) => {
            let exp_val = raw[idx + 1..].parse::<i32>().unwrap_or(0);
            (&raw[..idx], exp_val)
        }
        None => (raw, 0),
    };
    let mut digits = String::with_capacity(mantissa.len());
    let mut dot_pos: Option<usize> = None;
    for ch in mantissa.chars() {
        if ch == '.' {
            dot_pos = Some(digits.len());
        } else {
            digits.push(ch);
        }
    }
    let int_len = dot_pos.unwrap_or(digits.len()) as i32;
    let leading_zeros = digits.bytes().take_while(|&b| b == b'0').count();
    let trimmed = digits[leading_zeros..].trim_end_matches('0');
    if trimmed.is_empty() {
        return ("0".to_owned(), 0);
    }
    let exp = explicit_exp + int_len - 1 - (leading_zeros as i32);
    (trimmed.to_owned(), exp)
}

/// Format a finite `f64` identically to CPython's `json.dumps`.
pub(crate) fn format_python_float(v: f64) -> CoreUtilsResult<String> {
    if !v.is_finite() {
        return Err(contract_error("experiment values must be finite JSON"));
    }
    if v == 0.0 {
        return Ok(if v.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        });
    }
    let negative = v.is_sign_negative();
    let abs_v = v.abs();
    let raw = serde_json::to_string(&abs_v)
        .map_err(|_| contract_error("experiment values must be finite JSON"))?;
    let (digits, exp) = parse_decimal_digits_and_exp(&raw);

    let mut out = String::with_capacity(digits.len() + 12);
    if negative {
        out.push('-');
    }
    if (-4..16).contains(&exp) {
        if exp < 0 {
            out.push_str("0.");
            for _ in 0..((-exp - 1) as usize) {
                out.push('0');
            }
            out.push_str(&digits);
        } else {
            let split = (exp as usize) + 1;
            if split < digits.len() {
                out.push_str(&digits[..split]);
                out.push('.');
                out.push_str(&digits[split..]);
            } else {
                out.push_str(&digits);
                for _ in 0..(split - digits.len()) {
                    out.push('0');
                }
                out.push_str(".0");
            }
        }
    } else {
        if digits.len() == 1 {
            out.push_str(&digits);
        } else {
            out.push_str(&digits[..1]);
            out.push('.');
            out.push_str(&digits[1..]);
        }
        if exp >= 0 {
            out.push_str(&format!("e+{exp:02}"));
        } else {
            let abs_exp = exp.unsigned_abs();
            out.push_str(&format!("e-{abs_exp:02}"));
        }
    }
    Ok(out)
}

fn write_canonical_json(value: &Value, out: &mut String) -> CoreUtilsResult<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_python_float(f)?);
            } else {
                return Err(contract_error("experiment values must be finite JSON"));
            }
        }
        Value::String(s) => {
            let encoded = serde_json::to_string(s)
                .map_err(|_| contract_error("experiment values must be finite JSON"))?;
            out.push_str(&encoded);
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                let encoded_key = serde_json::to_string(k)
                    .map_err(|_| contract_error("experiment values must be finite JSON"))?;
                out.push_str(&encoded_key);
                out.push(':');
                write_canonical_json(&map[*k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

pub fn canonical_json(value: &Value) -> CoreUtilsResult<String> {
    let mut out = String::new();
    write_canonical_json(value, &mut out)?;
    Ok(out)
}

pub fn canonical_clone(value: &Value) -> CoreUtilsResult<Value> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(value.clone()),
        Value::Number(n) => {
            if n.as_i64().is_some() || n.as_u64().is_some() {
                Ok(value.clone())
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Ok(value.clone())
                } else {
                    Err(contract_error("experiment values must be finite JSON"))
                }
            } else {
                Err(contract_error("experiment values must be finite JSON"))
            }
        }
        Value::Array(arr) => {
            let mut items = Vec::with_capacity(arr.len());
            for item in arr {
                items.push(canonical_clone(item)?);
            }
            Ok(Value::Array(items))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::with_capacity(map.len());
            for k in keys {
                out.insert(k.clone(), canonical_clone(&map[k])?);
            }
            Ok(Value::Object(out))
        }
    }
}

pub fn document_digest(value: &Value) -> CoreUtilsResult<String> {
    let encoded = canonical_json(value)?;
    Ok(hex::encode(Sha256::digest(encoded.as_bytes())))
}

pub(crate) fn py_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn py_str_or_default(val: Option<&Value>, default: &str) -> String {
    if !py_truthy(val) {
        return default.to_owned();
    }
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| default.to_owned()),
        None => default.to_owned(),
    }
}

fn validate_identifier(value: Option<&Value>, field: &str) -> CoreUtilsResult<String> {
    let Some(Value::String(s)) = value else {
        return Err(contract_error(format!(
            "{field} must be a string identifier"
        )));
    };
    let trimmed = s.trim();
    if !is_valid_identifier(trimmed) {
        return Err(contract_error(format!("{field} is not a valid identifier")));
    }
    Ok(trimmed.to_owned())
}

fn validate_integer(
    value: Option<&Value>,
    field: &str,
    minimum: i64,
    maximum: i64,
) -> CoreUtilsResult<i64> {
    let Some(Value::Number(n)) = value else {
        return Err(contract_error(format!("{field} must be an integer")));
    };
    let result = if let Some(i) = n.as_i64() {
        i
    } else if let Some(u) = n.as_u64() {
        if maximum < 0 || u > (maximum as u64) {
            return Err(contract_error(format!(
                "{field} must be between {minimum} and {maximum}"
            )));
        }
        u as i64
    } else if let Some(f) = n.as_f64() {
        if !f.is_finite() || f.fract() != 0.0 {
            return Err(contract_error(format!("{field} must be an integer")));
        }
        if !((minimum as f64)..=(maximum as f64)).contains(&f) {
            return Err(contract_error(format!(
                "{field} must be between {minimum} and {maximum}"
            )));
        }
        f as i64
    } else {
        return Err(contract_error(format!("{field} must be an integer")));
    };
    if !(minimum..=maximum).contains(&result) {
        return Err(contract_error(format!(
            "{field} must be between {minimum} and {maximum}"
        )));
    }
    Ok(result)
}

fn validate_finite_number(
    value: Option<&Value>,
    field: &str,
    minimum: f64,
    maximum: f64,
) -> CoreUtilsResult<f64> {
    let Some(Value::Number(n)) = value else {
        return Err(contract_error(format!("{field} must be a number")));
    };
    let Some(result) = n.as_f64() else {
        return Err(contract_error(format!("{field} must be a number")));
    };
    if !result.is_finite() || !(minimum..=maximum).contains(&result) {
        let min_s = format_python_float(minimum)?;
        let max_s = format_python_float(maximum)?;
        return Err(contract_error(format!(
            "{field} must be between {min_s} and {max_s}"
        )));
    }
    Ok(result)
}

fn reject_unknown(raw: &Map<String, Value>, allowed: &[&str], field: &str) -> CoreUtilsResult<()> {
    let mut unknown: Vec<&str> = raw
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(contract_error(format!(
            "{field} contains unsupported fields: {}",
            unknown.join(", ")
        )));
    }
    Ok(())
}

fn require_exact_fields(
    raw: &Map<String, Value>,
    required: &[&str],
    field: &str,
) -> CoreUtilsResult<()> {
    reject_unknown(raw, required, field)?;
    let mut missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| !raw.contains_key(*k))
        .collect();
    if !missing.is_empty() {
        missing.sort_unstable();
        return Err(contract_error(format!(
            "{field} is missing required fields: {}",
            missing.join(", ")
        )));
    }
    Ok(())
}

fn f64_value(v: f64) -> CoreUtilsResult<Value> {
    Number::from_f64(v)
        .map(Value::Number)
        .ok_or_else(|| contract_error("experiment values must be finite JSON"))
}

fn parse_analysis_plan(raw: Option<&Value>) -> CoreUtilsResult<Map<String, Value>> {
    let Some(Value::Object(map)) = raw else {
        return Err(contract_error("analysis must be an object"));
    };
    reject_unknown(map, ANALYSIS_FIELDS, "analysis")?;

    let minimum_sample_size = match map.get("minimumSampleSizePerArm") {
        Some(v) => validate_integer(Some(v), "analysis.minimumSampleSizePerArm", 2, 100_000)?,
        None => 20,
    };
    let maximum_assignment_units = match map.get("maximumAssignmentUnits") {
        Some(v) => validate_integer(Some(v), "analysis.maximumAssignmentUnits", 4, 10_000_000)?,
        None => validate_integer(
            Some(&json!(minimum_sample_size * 2)),
            "analysis.maximumAssignmentUnits",
            4,
            10_000_000,
        )?,
    };
    let minimum_pricing_coverage = match map.get("minimumPricingCoverage") {
        Some(v) => validate_finite_number(Some(v), "analysis.minimumPricingCoverage", 0.5, 1.0)?,
        None => 1.0,
    };
    let confidence = match map.get("confidence") {
        Some(v) => validate_finite_number(Some(v), "analysis.confidence", 0.8, 0.999)?,
        None => 0.95,
    };
    let srm_alpha = match map.get("srmAlpha") {
        Some(v) => validate_finite_number(Some(v), "analysis.srmAlpha", 0.000_001, 0.1)?,
        None => 0.001,
    };
    let quality_margin = match map.get("qualityNoninferiorityMargin") {
        Some(v) => {
            validate_finite_number(Some(v), "analysis.qualityNoninferiorityMargin", 0.0, 0.5)?
        }
        None => 0.05,
    };
    let latency_ceiling = match map.get("maximumLatencyRegressionRatio") {
        Some(v) => {
            validate_finite_number(Some(v), "analysis.maximumLatencyRegressionRatio", 0.1, 10.0)?
        }
        None => 1.2,
    };
    let stopping_rule = py_str_or_default(map.get("stoppingRule"), "fixed_horizon");
    if stopping_rule != "fixed_horizon" {
        return Err(contract_error(
            "only fixed_horizon stopping is supported in v1",
        ));
    }

    let mut out = Map::with_capacity(8);
    out.insert(
        "minimumSampleSizePerArm".into(),
        Value::Number(minimum_sample_size.into()),
    );
    out.insert(
        "maximumAssignmentUnits".into(),
        Value::Number(maximum_assignment_units.into()),
    );
    out.insert(
        "minimumPricingCoverage".into(),
        f64_value(minimum_pricing_coverage)?,
    );
    out.insert("confidence".into(), f64_value(confidence)?);
    out.insert("srmAlpha".into(), f64_value(srm_alpha)?);
    out.insert(
        "qualityNoninferiorityMargin".into(),
        f64_value(quality_margin)?,
    );
    out.insert(
        "maximumLatencyRegressionRatio".into(),
        f64_value(latency_ceiling)?,
    );
    out.insert("stoppingRule".into(), Value::String(stopping_rule));
    Ok(out)
}

fn optional_plugin_version(
    map: &Map<String, Value>,
    field: &str,
) -> CoreUtilsResult<Option<String>> {
    match map.get("pluginVersion") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if is_valid_version(s) => Ok(Some(s.clone())),
        _ => Err(contract_error(format!("{field}.pluginVersion is invalid"))),
    }
}

fn parse_metric_reference(
    raw: Option<&Value>,
    field: &str,
    allow_version: bool,
) -> CoreUtilsResult<Map<String, Value>> {
    let Some(Value::Object(map)) = raw else {
        return Err(contract_error(format!("{field} must be an object")));
    };
    if allow_version {
        reject_unknown(map, &["pluginId", "metricId", "pluginVersion"], field)?;
    } else {
        reject_unknown(map, &["pluginId", "metricId"], field)?;
    }
    let plugin_id = validate_identifier(map.get("pluginId"), &format!("{field}.pluginId"))?;
    let metric_id = validate_identifier(map.get("metricId"), &format!("{field}.metricId"))?;
    let mut reference = Map::with_capacity(3);
    reference.insert("pluginId".into(), Value::String(plugin_id));
    reference.insert("metricId".into(), Value::String(metric_id));
    if allow_version {
        if let Some(version) = optional_plugin_version(map, field)? {
            reference.insert("pluginVersion".into(), Value::String(version));
        }
    }
    Ok(reference)
}

/// Stage 1 of `resolve_experiment_spec`: validate raw spec and extract provider lookup plan.
pub fn prepare_spec_resolution(raw: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = raw.as_object() else {
        return Err(contract_error("experiment specification must be an object"));
    };
    reject_unknown(map, RAW_SPEC_FIELDS, "experiment specification")?;
    match map.get("contractVersion") {
        None | Some(Value::Null) => {}
        Some(Value::String(v)) if v == CONTRACT_VERSION => {}
        _ => return Err(contract_error("unsupported experiment contractVersion")),
    }

    let experiment_id = validate_identifier(map.get("experimentId"), "experimentId")?;
    let assignment_unit = py_str_or_default(map.get("assignmentUnit"), "conversation");
    if !matches!(assignment_unit.as_str(), "conversation" | "task" | "user") {
        return Err(contract_error("assignmentUnit is unsupported"));
    }
    let enrollment_bps = match map.get("enrollmentBps") {
        Some(v) => validate_integer(Some(v), "enrollmentBps", 0, 10_000)?,
        None => 1_000,
    };

    let Some(Value::Array(raw_arms)) = map.get("arms") else {
        return Err(contract_error("arms must be an array"));
    };
    if !(2..=16).contains(&raw_arms.len()) {
        return Err(contract_error("arms must contain between 2 and 16 entries"));
    }

    let mut prepared_arms = Vec::with_capacity(raw_arms.len());
    let mut arm_ids: HashSet<String> = HashSet::with_capacity(raw_arms.len());
    let mut allocation_total: i64 = 0;
    let mut positive_arm_count: i64 = 0;

    for (index, raw_arm) in raw_arms.iter().enumerate() {
        let field = format!("arms[{index}]");
        let Some(arm_map) = raw_arm.as_object() else {
            return Err(contract_error(format!("{field} must be an object")));
        };
        reject_unknown(arm_map, &["id", "allocationBps", "strategy"], &field)?;
        let arm_id = validate_identifier(arm_map.get("id"), &format!("{field}.id"))?;
        if !arm_ids.insert(arm_id.clone()) {
            return Err(contract_error("arm identifiers must be unique"));
        }
        let allocation = validate_integer(
            arm_map.get("allocationBps"),
            &format!("{field}.allocationBps"),
            0,
            10_000,
        )?;
        allocation_total += allocation;
        if allocation > 0 {
            positive_arm_count += 1;
        }

        let Some(strategy_map) = arm_map.get("strategy").and_then(Value::as_object) else {
            return Err(contract_error(format!(
                "{field}.strategy must be an object"
            )));
        };
        let strategy_field = format!("{field}.strategy");
        reject_unknown(
            strategy_map,
            &["pluginId", "strategyId", "pluginVersion", "config"],
            &strategy_field,
        )?;
        let plugin_id = validate_identifier(
            strategy_map.get("pluginId"),
            &format!("{strategy_field}.pluginId"),
        )?;
        let strategy_id = validate_identifier(
            strategy_map.get("strategyId"),
            &format!("{strategy_field}.strategyId"),
        )?;
        let plugin_version = optional_plugin_version(strategy_map, &strategy_field)?;
        let raw_config = if py_truthy(strategy_map.get("config")) {
            strategy_map
                .get("config")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            Value::Object(Map::new())
        };

        prepared_arms.push(json!({
            "id": arm_id,
            "allocationBps": allocation,
            "pluginId": plugin_id,
            "strategyId": strategy_id,
            "pluginVersion": plugin_version,
            "config": raw_config,
        }));
    }
    if allocation_total != 10_000 {
        return Err(contract_error("arm allocationBps values must total 10000"));
    }

    let Some(Value::Array(metrics_raw)) = map.get("metrics") else {
        return Err(contract_error("metrics must be a non-empty array"));
    };
    if metrics_raw.is_empty() {
        return Err(contract_error("metrics must be a non-empty array"));
    }
    let mut prepared_metrics = Vec::with_capacity(metrics_raw.len());
    let mut metric_keys: HashSet<(String, String)> = HashSet::with_capacity(metrics_raw.len());
    for (index, item) in metrics_raw.iter().enumerate() {
        let reference = parse_metric_reference(Some(item), &format!("metrics[{index}]"), true)?;
        let pid = reference["pluginId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mid = reference["metricId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !metric_keys.insert((pid.clone(), mid.clone())) {
            return Err(contract_error("metric references must be unique"));
        }
        prepared_metrics.push(json!({
            "pluginId": pid,
            "metricId": mid,
            "pluginVersion": reference.get("pluginVersion").cloned().unwrap_or(Value::Null),
        }));
    }

    let primary_metric = parse_metric_reference(map.get("primaryMetric"), "primaryMetric", false)?;
    let primary_key = (
        primary_metric["pluginId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        primary_metric["metricId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    );
    if !metric_keys.contains(&primary_key) {
        return Err(contract_error("primaryMetric must appear in metrics"));
    }

    let Some(analyzer_map) = map.get("analyzer").and_then(Value::as_object) else {
        return Err(contract_error("analyzer must be an object"));
    };
    reject_unknown(
        analyzer_map,
        &["pluginId", "analyzerId", "pluginVersion"],
        "analyzer",
    )?;
    let analyzer_plugin_id =
        validate_identifier(analyzer_map.get("pluginId"), "analyzer.pluginId")?;
    let analyzer_id = validate_identifier(analyzer_map.get("analyzerId"), "analyzer.analyzerId")?;
    let analyzer_version = optional_plugin_version(analyzer_map, "analyzer")?;

    let analysis = parse_analysis_plan(map.get("analysis"))?;
    let min_per_arm = analysis["minimumSampleSizePerArm"].as_i64().unwrap_or(0);
    let max_units = analysis["maximumAssignmentUnits"].as_i64().unwrap_or(0);
    if max_units < min_per_arm * positive_arm_count {
        return Err(contract_error(
            "analysis.maximumAssignmentUnits cannot satisfy the per-arm minimum",
        ));
    }

    Ok(json!({
        "experimentId": experiment_id,
        "assignmentUnit": assignment_unit,
        "enrollmentBps": enrollment_bps,
        "arms": prepared_arms,
        "metrics": prepared_metrics,
        "primaryMetric": Value::Object(primary_metric),
        "analyzer": {
            "pluginId": analyzer_plugin_id,
            "analyzerId": analyzer_id,
            "pluginVersion": analyzer_version,
        },
        "analysis": Value::Object(analysis),
    }))
}

/// Stage 2 of `resolve_experiment_spec`: assemble immutable document & compute `specDigest`.
pub fn finalize_spec_resolution(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(obj) = payload.as_object() else {
        return Err(contract_error("finalize payload must be an object"));
    };
    let Some(prepared) = obj.get("prepared").and_then(Value::as_object) else {
        return Err(contract_error("prepared specification must be an object"));
    };
    let Some(resolved_arms_raw) = obj.get("resolvedArms").and_then(Value::as_array) else {
        return Err(contract_error("resolvedArms must be an array"));
    };
    let Some(resolved_metrics) = obj.get("resolvedMetrics").and_then(Value::as_array) else {
        return Err(contract_error("resolvedMetrics must be an array"));
    };
    let Some(resolved_analyzer) = obj.get("resolvedAnalyzer").and_then(Value::as_object) else {
        return Err(contract_error("resolvedAnalyzer must be an object"));
    };

    let mut arms = Vec::with_capacity(resolved_arms_raw.len());
    for arm in resolved_arms_raw {
        let Some(arm_map) = arm.as_object() else {
            return Err(contract_error("resolved arm must be an object"));
        };
        let mut arm_out = arm_map.clone();
        if let Some(Value::Object(strat)) = arm_out.get_mut("strategy") {
            if let Some(cfg) = strat.get("config") {
                let canon_cfg = canonical_clone(cfg)?;
                strat.insert("config".into(), canon_cfg);
            }
        }
        arms.push(Value::Object(arm_out));
    }

    let mut resolved = Map::with_capacity(11);
    resolved.insert(
        "contractVersion".into(),
        Value::String(CONTRACT_VERSION.to_owned()),
    );
    resolved.insert(
        "experimentId".into(),
        prepared.get("experimentId").cloned().unwrap_or(Value::Null),
    );
    resolved.insert(
        "assignmentUnit".into(),
        prepared
            .get("assignmentUnit")
            .cloned()
            .unwrap_or(Value::Null),
    );
    resolved.insert(
        "assignmentAlgorithm".into(),
        Value::String(ASSIGNMENT_ALGORITHM.to_owned()),
    );
    resolved.insert(
        "enrollmentBps".into(),
        prepared
            .get("enrollmentBps")
            .cloned()
            .unwrap_or(Value::Null),
    );
    resolved.insert("arms".into(), Value::Array(arms));
    resolved.insert("metrics".into(), Value::Array(resolved_metrics.clone()));
    resolved.insert(
        "primaryMetric".into(),
        prepared
            .get("primaryMetric")
            .cloned()
            .unwrap_or(Value::Null),
    );
    resolved.insert("analyzer".into(), Value::Object(resolved_analyzer.clone()));
    resolved.insert(
        "analysis".into(),
        prepared.get("analysis").cloned().unwrap_or(Value::Null),
    );

    let digest = document_digest(&Value::Object(resolved.clone()))?;
    resolved.insert("specDigest".into(), Value::String(digest));
    Ok(Value::Object(resolved))
}

fn validate_provider_identity(
    raw: Option<&Value>,
    field: &str,
    capability_field: &str,
    extra_fields: &[&str],
) -> CoreUtilsResult<()> {
    let Some(Value::Object(map)) = raw else {
        return Err(contract_error(format!("{field} must be an object")));
    };
    let mut required = Vec::with_capacity(4 + extra_fields.len());
    required.push("pluginId");
    required.push(capability_field);
    required.push("pluginVersion");
    required.push("implementationDigest");
    required.extend_from_slice(extra_fields);
    require_exact_fields(map, &required, field)?;
    validate_identifier(map.get("pluginId"), &format!("{field}.pluginId"))?;
    validate_identifier(
        map.get(capability_field),
        &format!("{field}.{capability_field}"),
    )?;
    match map.get("pluginVersion") {
        Some(Value::String(v)) if is_valid_version(v) => {}
        _ => return Err(contract_error(format!("{field}.pluginVersion is invalid"))),
    }
    match map.get("implementationDigest") {
        Some(Value::String(d)) if is_valid_digest(d) => {}
        _ => {
            return Err(contract_error(format!(
                "{field}.implementationDigest must be SHA-256"
            )));
        }
    }
    Ok(())
}

fn validate_resolved_document(document: &Map<String, Value>) -> CoreUtilsResult<()> {
    require_exact_fields(document, RESOLVED_ROOT_FIELDS, "resolved specification")?;
    if document.get("contractVersion").and_then(Value::as_str) != Some(CONTRACT_VERSION) {
        return Err(contract_error("unsupported experiment contractVersion"));
    }
    validate_identifier(document.get("experimentId"), "experimentId")?;
    match document.get("assignmentUnit").and_then(Value::as_str) {
        Some("conversation" | "task" | "user") => {}
        _ => return Err(contract_error("assignmentUnit is unsupported")),
    }
    if document.get("assignmentAlgorithm").and_then(Value::as_str) != Some(ASSIGNMENT_ALGORITHM) {
        return Err(contract_error("assignmentAlgorithm is unsupported"));
    }
    validate_integer(document.get("enrollmentBps"), "enrollmentBps", 0, 10_000)?;

    let Some(Value::Array(arms)) = document.get("arms") else {
        return Err(contract_error("arms must be an array"));
    };
    if !(2..=16).contains(&arms.len()) {
        return Err(contract_error("arms must contain between 2 and 16 entries"));
    }
    let mut arm_ids: HashSet<String> = HashSet::with_capacity(arms.len());
    let mut allocation_total: i64 = 0;
    let mut positive_arm_count: i64 = 0;

    for (index, arm) in arms.iter().enumerate() {
        let field = format!("arms[{index}]");
        let Some(arm_map) = arm.as_object() else {
            return Err(contract_error(format!("{field} must be an object")));
        };
        require_exact_fields(arm_map, &["id", "allocationBps", "strategy"], &field)?;
        let arm_id = validate_identifier(arm_map.get("id"), &format!("{field}.id"))?;
        if !arm_ids.insert(arm_id) {
            return Err(contract_error("arm identifiers must be unique"));
        }
        let allocation = validate_integer(
            arm_map.get("allocationBps"),
            &format!("{field}.allocationBps"),
            0,
            10_000,
        )?;
        allocation_total += allocation;
        if allocation > 0 {
            positive_arm_count += 1;
        }
        let strategy = arm_map.get("strategy");
        validate_provider_identity(
            strategy,
            &format!("{field}.strategy"),
            "strategyId",
            &["config"],
        )?;
        let Some(cfg) = strategy
            .and_then(Value::as_object)
            .and_then(|s| s.get("config"))
        else {
            return Err(contract_error(format!(
                "{field}.strategy.config must be an object"
            )));
        };
        if !cfg.is_object() {
            return Err(contract_error(format!(
                "{field}.strategy.config must be an object"
            )));
        }
        canonical_json(cfg)?;
    }
    if allocation_total != 10_000 {
        return Err(contract_error("arm allocationBps values must total 10000"));
    }

    let Some(Value::Array(metrics)) = document.get("metrics") else {
        return Err(contract_error("metrics must be a non-empty array"));
    };
    if metrics.is_empty() {
        return Err(contract_error("metrics must be a non-empty array"));
    }
    let mut metric_keys: HashSet<(String, String)> = HashSet::with_capacity(metrics.len());
    for (index, metric) in metrics.iter().enumerate() {
        let field = format!("metrics[{index}]");
        validate_provider_identity(Some(metric), &field, "metricId", &["unit", "direction"])?;
        let metric_map = metric
            .as_object()
            .ok_or_else(|| contract_error(format!("{field} must be an object")))?;
        let key = (
            metric_map["pluginId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            metric_map["metricId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        if !metric_keys.insert(key) {
            return Err(contract_error("metric references must be unique"));
        }
        match metric_map.get("unit") {
            Some(Value::String(u)) if !u.is_empty() => {}
            _ => return Err(contract_error(format!("{field}.unit is required"))),
        }
        match metric_map.get("direction").and_then(Value::as_str) {
            Some("increase" | "decrease" | "guardrail") => {}
            _ => return Err(contract_error(format!("{field}.direction is unsupported"))),
        }
    }

    let primary = parse_metric_reference(document.get("primaryMetric"), "primaryMetric", false)?;
    let primary_key = (
        primary["pluginId"].as_str().unwrap_or_default().to_owned(),
        primary["metricId"].as_str().unwrap_or_default().to_owned(),
    );
    if !metric_keys.contains(&primary_key) {
        return Err(contract_error("primaryMetric must appear in metrics"));
    }

    validate_provider_identity(document.get("analyzer"), "analyzer", "analyzerId", &[])?;

    let Some(Value::Object(analysis_map)) = document.get("analysis") else {
        return Err(contract_error("analysis must be an object"));
    };
    require_exact_fields(analysis_map, ANALYSIS_FIELDS, "analysis")?;
    let normalized_analysis = parse_analysis_plan(document.get("analysis"))?;
    let min_per_arm = normalized_analysis["minimumSampleSizePerArm"]
        .as_i64()
        .unwrap_or(0);
    let max_units = normalized_analysis["maximumAssignmentUnits"]
        .as_i64()
        .unwrap_or(0);
    if max_units < min_per_arm * positive_arm_count {
        return Err(contract_error(
            "analysis.maximumAssignmentUnits cannot satisfy the per-arm minimum",
        ));
    }

    Ok(())
}

/// Verify a resolved specification without consulting installed plugins.
pub fn validate_resolved_spec(
    raw: &Value,
    expected_digest: Option<&Value>,
) -> CoreUtilsResult<Value> {
    let Some(raw_map) = raw.as_object() else {
        return Err(contract_error("resolved specification must be an object"));
    };
    let mut document = raw_map.clone();
    let supplied_digest = match document.remove("specDigest") {
        Some(Value::String(s)) => s,
        _ => String::new(),
    };
    if !is_valid_digest(&supplied_digest) {
        return Err(contract_error("specDigest must be a SHA-256 digest"));
    }
    validate_resolved_document(&document)?;
    let doc_value = Value::Object(document);
    let computed = document_digest(&doc_value)?;
    if computed != supplied_digest {
        return Err(contract_error("resolved experiment specDigest mismatch"));
    }
    match expected_digest {
        None | Some(Value::Null) => {}
        Some(Value::String(expected)) if supplied_digest == *expected => {}
        _ => {
            return Err(contract_error(
                "experiment specification changed under one ID",
            ));
        }
    }
    let Value::Object(mut out) = canonical_clone(&doc_value)? else {
        return Err(contract_error("resolved specification must be an object"));
    };
    out.insert("specDigest".into(), Value::String(supplied_digest));
    Ok(Value::Object(out))
}
