//! Deterministic consistency checks over reported scientific observations
//! (ports `packages/tofu-research/src/research` and `packages/tofu-research/src/research`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    as_exact_i64, canonical_digest, decode_strict_json, is_finite_number, is_hex64,
    StrictJsonOptions,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub const AUDIT_VERSION: i64 = 7;
pub const FORMAT: &str = "tofu.scientific-observations/v1";
pub const IDENTIFIED_FORMAT: &str = "tofu.scientific-observations/v2";
pub const CHECKS: [&str; 4] = [
    "baseline_fairness",
    "uncertainty",
    "seeds",
    "validation_split",
];
pub const SEED_MIN_ITEMS: usize = 2;
pub const SEED_MAX_ITEMS: usize = 32;

pub fn normalize_observation_format(value: &Value) -> ResearchResult<String> {
    if value.as_str() != Some(IDENTIFIED_FORMAT) {
        return Err(ResearchError::value_error(
            "required observation format must be identified paired v2",
        ));
    }
    Ok(IDENTIFIED_FORMAT.to_string())
}

fn value_as_finite_f64(v: &Value) -> Option<f64> {
    if !is_finite_number(v) {
        return None;
    }
    let f = v.as_f64()?;
    if f.is_finite() {
        Some(f)
    } else {
        None
    }
}

pub fn normalize_decision_rule(rule: &Value) -> ResearchResult<Value> {
    let Some(obj) = rule.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid scientific decision rule",
        ));
    };
    if obj.len() != 3
        || !obj.contains_key("direction")
        || !obj.contains_key("minimum_effect")
        || !obj.contains_key("uncertainty_multiplier")
    {
        return Err(ResearchError::value_error(
            "Invalid scientific decision rule",
        ));
    }
    let dir = obj.get("direction").and_then(Value::as_str).unwrap_or("");
    if dir != "higher" && dir != "lower" {
        return Err(ResearchError::value_error(
            "Invalid scientific decision rule",
        ));
    }
    let min_eff = obj
        .get("minimum_effect")
        .and_then(value_as_finite_f64)
        .ok_or_else(|| ResearchError::value_error("Invalid scientific decision rule"))?;
    let mult = obj
        .get("uncertainty_multiplier")
        .and_then(value_as_finite_f64)
        .ok_or_else(|| ResearchError::value_error("Invalid scientific decision rule"))?;
    if mult <= 0.0 {
        return Err(ResearchError::value_error(
            "Invalid scientific decision rule",
        ));
    }
    let norm_min_eff = if min_eff == 0.0 { 0.0 } else { min_eff };
    Ok(json!({
        "direction": dir,
        "minimum_effect": norm_min_eff,
        "uncertainty_multiplier": mult,
    }))
}

pub fn normalize_measurement_scope(scope: &Value) -> ResearchResult<Value> {
    let Some(obj) = scope.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid frozen scientific measurement scope",
        ));
    };
    let keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    let base: HashSet<&str> = ["dataset_digest", "split_digest", "budget_unit", "budget"]
        .into_iter()
        .collect();
    let with_gen: HashSet<&str> = [
        "dataset_digest",
        "split_digest",
        "budget_unit",
        "budget",
        "candidate_digest",
        "baseline_digest",
    ]
    .into_iter()
    .collect();
    if keys != base && keys != with_gen {
        return Err(ResearchError::value_error(
            "Invalid frozen scientific measurement scope",
        ));
    }
    for k in [
        "dataset_digest",
        "split_digest",
        "candidate_digest",
        "baseline_digest",
    ] {
        if let Some(v) = obj.get(k) {
            match v.as_str() {
                Some(s) if is_hex64(s) => {}
                _ => {
                    return Err(ResearchError::value_error(
                        "Invalid frozen scientific measurement scope",
                    ))
                }
            }
        }
    }
    let unit = obj
        .get("budget_unit")
        .and_then(Value::as_str)
        .ok_or_else(|| ResearchError::value_error("Invalid frozen scientific measurement scope"))?;
    if unit.trim().is_empty() || unit.chars().count() > 2000 {
        return Err(ResearchError::value_error(
            "Invalid frozen scientific measurement scope",
        ));
    }
    let budget = obj
        .get("budget")
        .and_then(value_as_finite_f64)
        .ok_or_else(|| ResearchError::value_error("Invalid frozen scientific measurement scope"))?;
    if budget <= 0.0 {
        return Err(ResearchError::value_error(
            "Invalid frozen scientific measurement scope",
        ));
    }
    Ok(Value::Object(obj.clone()))
}

pub fn measured_outcome(mean: f64, standard_error: f64, rule: &Value) -> &'static str {
    let Ok(norm_rule) = normalize_decision_rule(rule) else {
        return "inconclusive";
    };
    if !mean.is_finite() || !standard_error.is_finite() || standard_error < 0.0 {
        return "inconclusive";
    }
    let dir = norm_rule["direction"].as_str().unwrap_or("");
    let min_eff = norm_rule["minimum_effect"].as_f64().unwrap_or(0.0);
    let mult = norm_rule["uncertainty_multiplier"].as_f64().unwrap_or(0.0);
    let effect = if dir == "higher" { mean } else { -mean };
    let margin = mult * standard_error;
    let lower = effect - margin;
    let upper = effect + margin;
    if !margin.is_finite() || !lower.is_finite() || !upper.is_finite() {
        return "inconclusive";
    }
    if lower > min_eff {
        return "supported";
    }
    if upper < min_eff {
        return "refuted";
    }
    "inconclusive"
}

pub fn partition_digest(partitions: &Value) -> String {
    canonical_digest(partitions)
}

pub fn partition_valid(partitions: &Value) -> bool {
    let Some(obj) = partitions.as_object() else {
        return false;
    };
    let Some(size) = obj.get("dataset_size").and_then(as_exact_i64) else {
        return false;
    };
    if size < 3 {
        return false;
    }
    let mut intervals: Vec<(i64, i64)> = Vec::new();
    for name in ["train", "validation", "test"] {
        let Some(ranges) = obj.get(name).and_then(Value::as_array) else {
            return false;
        };
        if ranges.is_empty() {
            return false;
        }
        for pair in ranges {
            let Some(arr) = pair.as_array() else {
                return false;
            };
            if arr.len() != 2 {
                return false;
            }
            let (Some(a), Some(b)) = (as_exact_i64(&arr[0]), as_exact_i64(&arr[1])) else {
                return false;
            };
            if !(0 <= a && a < b && b <= size) {
                return false;
            }
            intervals.push((a, b));
        }
    }
    intervals.sort_unstable();
    let mut cursor = 0i64;
    for (start, end) in intervals {
        if start != cursor {
            return false;
        }
        cursor = end;
    }
    cursor == size
}

/// High-precision compensated summation (Shewchuk-like / Neumaier sum) matching
/// Python `math.fsum` behavior closely for floating point lists, with overflow fallback.
pub fn fsum(values: &[f64]) -> Option<f64> {
    // Shewchuk's exact adaptive floating-point summation algorithm (same algorithm as CPython math.fsum!).
    let mut partials: Vec<f64> = Vec::with_capacity(values.len().min(32));
    for &x_in in values {
        if !x_in.is_finite() {
            return None;
        }
        let mut x = x_in;
        let mut i = 0usize;
        for j in 0..partials.len() {
            let mut y = partials[j];
            if x.abs() < y.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            if !hi.is_finite() {
                return None;
            }
            let lo = y - (hi - x);
            if lo != 0.0 {
                partials[i] = lo;
                i += 1;
            }
            x = hi;
        }
        partials.truncate(i);
        partials.push(x);
    }
    let mut n = partials.len();
    let mut hi = 0.0f64;
    if n > 0 {
        n -= 1;
        hi = partials[n];
        while n > 0 {
            let x = hi;
            n -= 1;
            let y = partials[n];
            hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                if n > 0 {
                    let prev = partials[n - 1];
                    if (lo < 0.0 && prev < 0.0) || (lo > 0.0 && prev > 0.0) {
                        let y2 = lo * 2.0;
                        let x2 = hi + y2;
                        if y2 == x2 - hi {
                            hi = x2;
                        }
                    }
                }
                break;
            }
        }
    }
    if hi.is_finite() {
        Some(hi)
    } else {
        None
    }
}

/// Overflow-safe Euclidean norm of a slice of finite f64 values (matches Python `math.hypot(*xs)`).
pub fn hypot_slice(xs: &[f64]) -> Option<f64> {
    let mut max_abs = 0.0f64;
    for &x in xs {
        if !x.is_finite() {
            return None;
        }
        let a = x.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    if max_abs == 0.0 {
        return Some(0.0);
    }
    let scaled_sq: Vec<f64> = xs
        .iter()
        .map(|&x| {
            let r = x / max_abs;
            r * r
        })
        .collect();
    let sum = fsum(&scaled_sq)?;
    let result = max_abs * sum.sqrt();
    if result.is_finite() {
        Some(result)
    } else {
        None
    }
}

pub fn paired_statistics(
    method_values: &[Value],
    baseline_values: &[Value],
) -> ResearchResult<(f64, f64)> {
    let n = method_values.len();
    if n != baseline_values.len() || !(SEED_MIN_ITEMS..=SEED_MAX_ITEMS).contains(&n) {
        return Err(ResearchError::value_error(
            "paired statistics require equally sized finite sample lists",
        ));
    }
    let mut m_floats = Vec::with_capacity(n);
    let mut b_floats = Vec::with_capacity(n);
    for (m, b) in method_values.iter().zip(baseline_values.iter()) {
        let Some(mf) = value_as_finite_f64(m) else {
            return Err(ResearchError::value_error(
                "paired statistics require equally sized finite sample lists",
            ));
        };
        let Some(bf) = value_as_finite_f64(b) else {
            return Err(ResearchError::value_error(
                "paired statistics require equally sized finite sample lists",
            ));
        };
        m_floats.push(mf);
        b_floats.push(bf);
    }
    let mut diffs = Vec::with_capacity(n);
    for (&m, &b) in m_floats.iter().zip(b_floats.iter()) {
        let d = m - b;
        if !d.is_finite() {
            return Err(ResearchError::value_error(
                "paired differences must be finite",
            ));
        }
        diffs.push(d);
    }
    let nf = n as f64;
    let mean = match fsum(&diffs) {
        Some(s) if (s / nf).is_finite() => s / nf,
        _ => {
            let scaled: Vec<f64> = diffs.iter().map(|&d| d / nf).collect();
            fsum(&scaled)
                .ok_or_else(|| ResearchError::value_error("paired statistics are not finite"))?
        }
    };
    let scale = (nf * (nf - 1.0)).sqrt();
    let terms: Vec<f64> = diffs
        .iter()
        .map(|&v| {
            let delta = v - mean;
            if delta.is_finite() {
                delta / scale
            } else {
                v / scale - mean / scale
            }
        })
        .collect();
    let standard_error = hypot_slice(&terms)
        .ok_or_else(|| ResearchError::value_error("paired statistics are not finite"))?;
    if !mean.is_finite() || !standard_error.is_finite() {
        return Err(ResearchError::value_error(
            "paired statistics are not finite",
        ));
    }
    Ok((mean, standard_error))
}

fn isclose(a: f64, b: f64, rel_tol: f64, abs_tol: f64) -> bool {
    if a == b {
        return true;
    }
    if !a.is_finite() || !b.is_finite() {
        return false;
    }
    (a - b).abs() <= (rel_tol * a.abs().max(b.abs())).max(abs_tol)
}

thread_local! {
    static VERIFY_CALL_LOG: std::cell::RefCell<Option<Vec<(Value, Value)>>> =
        const { std::cell::RefCell::new(None) };
}

pub fn with_verify_call_trace<T, F: FnOnce() -> T>(f: F) -> (T, Vec<(Value, Value)>) {
    VERIFY_CALL_LOG.with(|cell| {
        *cell.borrow_mut() = Some(Vec::new());
    });
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            VERIFY_CALL_LOG.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    let _reset = Reset;
    let out = f();
    let calls = VERIFY_CALL_LOG.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    (out, calls)
}

pub fn verify_observations(payload: &Value, protocol: &Value) -> Map<String, Value> {
    VERIFY_CALL_LOG.with(|cell| {
        if let Some(log) = cell.borrow_mut().as_mut() {
            log.push((payload.clone(), protocol.clone()));
        }
    });
    let mut checks = Map::new();
    for k in CHECKS {
        checks.insert(k.to_string(), Value::Bool(false));
    }
    let (Some(payload_obj), Some(protocol_obj)) = (payload.as_object(), protocol.as_object())
    else {
        return checks;
    };
    let Some(evidence) = payload_obj
        .get("scientific_observations")
        .and_then(Value::as_object)
    else {
        return checks;
    };
    let fmt = evidence.get("format").and_then(Value::as_str).unwrap_or("");
    if fmt != FORMAT && fmt != IDENTIFIED_FORMAT {
        return checks;
    }
    if let Some(req_fmt) = protocol_obj.get("observation_format") {
        if !req_fmt.is_null() && req_fmt.as_str() != Some(fmt) {
            return checks;
        }
    }
    let partitions = evidence.get("partitions").unwrap_or(&Value::Null);
    let p_valid = partition_valid(partitions);
    let comparison = evidence.get("comparison").and_then(Value::as_object);
    let method = comparison
        .and_then(|c| c.get("method"))
        .and_then(Value::as_object);
    let baseline = comparison
        .and_then(|c| c.get("baseline"))
        .and_then(Value::as_object);

    let mut context_valid = method.is_some() && baseline.is_some();
    let proto_dataset = protocol_obj
        .get("dataset")
        .and_then(Value::as_str)
        .unwrap_or("");
    let proto_metric = protocol_obj
        .get("primary_metric")
        .and_then(Value::as_str)
        .unwrap_or("");
    let proto_baseline = protocol_obj
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("");

    if context_valid {
        let m = method.unwrap();
        let b = baseline.unwrap();
        let check_ctx = |ctx: &Map<String, Value>| -> bool {
            ctx.get("dataset").and_then(Value::as_str) == Some(proto_dataset)
                && ctx.get("metric").and_then(Value::as_str) == Some(proto_metric)
                && ctx
                    .get("dataset_digest")
                    .and_then(Value::as_str)
                    .map(is_hex64)
                    .unwrap_or(false)
                && ctx.get("evaluation_partition").and_then(Value::as_str) == Some("test")
        };
        context_valid = !proto_dataset.is_empty()
            && !proto_metric.is_empty()
            && !proto_baseline.is_empty()
            && check_ctx(m)
            && check_ctx(b);
    }
    if context_valid {
        let m = method.unwrap();
        let b = baseline.unwrap();
        let check_sys_digest = |ctx: &Map<String, Value>| -> bool {
            match ctx.get("system_digest") {
                None => true,
                Some(v) => v.as_str().map(is_hex64).unwrap_or(false),
            }
        };
        context_valid = check_sys_digest(m) && check_sys_digest(b);
    }
    if context_valid {
        let m = method.unwrap();
        let b = baseline.unwrap();
        let non_empty_sys = |ctx: &Map<String, Value>| -> bool {
            ctx.get("system")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        };
        context_valid = b.get("system").and_then(Value::as_str) == Some(proto_baseline)
            && non_empty_sys(m)
            && non_empty_sys(b);
    }

    let mut validation_split = false;
    let mut baseline_fairness = false;
    if context_valid {
        let m = method.unwrap();
        let b = baseline.unwrap();
        let p_dig = partition_digest(partitions);
        validation_split = p_valid
            && m.get("split_digest").and_then(Value::as_str) == Some(p_dig.as_str())
            && b.get("split_digest").and_then(Value::as_str) == Some(p_dig.as_str());
        let unit = m.get("budget_unit").and_then(Value::as_str);
        let m_budget = m.get("budget").and_then(value_as_finite_f64);
        let b_budget = b.get("budget").and_then(value_as_finite_f64);
        baseline_fairness = unit.map(|u| !u.trim().is_empty()).unwrap_or(false)
            && m.get("dataset_digest") == b.get("dataset_digest")
            && m.get("split_digest") == b.get("split_digest")
            && validation_split
            && b.get("budget_unit").and_then(Value::as_str) == unit
            && m_budget.map(|v| v > 0.0).unwrap_or(false)
            && b_budget.map(|v| v > 0.0).unwrap_or(false)
            && m_budget == b_budget;
    }
    if let Some(raw_scope) = protocol_obj.get("measurement_scope") {
        match normalize_measurement_scope(raw_scope) {
            Ok(scope) => {
                if context_valid {
                    let m = method.unwrap();
                    let b = baseline.unwrap();
                    let s_ds = scope.get("dataset_digest");
                    let s_sp = scope.get("split_digest");
                    validation_split &= m.get("dataset_digest") == s_ds
                        && b.get("dataset_digest") == s_ds
                        && m.get("split_digest") == s_sp
                        && b.get("split_digest") == s_sp;
                    let s_unit = scope.get("budget_unit");
                    let s_budget = scope.get("budget").and_then(value_as_finite_f64);
                    baseline_fairness &= validation_split
                        && m.get("budget_unit") == s_unit
                        && b.get("budget_unit") == s_unit
                        && m.get("budget").and_then(value_as_finite_f64) == s_budget
                        && b.get("budget").and_then(value_as_finite_f64) == s_budget;
                    if scope.get("candidate_digest").is_some() {
                        baseline_fairness &= m.get("system_digest")
                            == scope.get("candidate_digest")
                            && b.get("system_digest") == scope.get("baseline_digest");
                    }
                } else {
                    validation_split = false;
                    baseline_fairness = false;
                }
            }
            Err(_) => {
                validation_split = false;
                baseline_fairness = false;
            }
        }
    }
    checks.insert("validation_split".into(), Value::Bool(validation_split));
    checks.insert("baseline_fairness".into(), Value::Bool(baseline_fairness));

    let Some(samples) = evidence.get("samples").and_then(Value::as_object) else {
        return checks;
    };
    let (Some(seeds_arr), Some(planned_arr)) = (
        samples.get("seeds").and_then(Value::as_array),
        protocol_obj.get("random_seeds").and_then(Value::as_array),
    ) else {
        return checks;
    };
    if !(SEED_MIN_ITEMS..=SEED_MAX_ITEMS).contains(&seeds_arr.len())
        || !(SEED_MIN_ITEMS..=SEED_MAX_ITEMS).contains(&planned_arr.len())
    {
        return checks;
    }
    let mut seeds = Vec::with_capacity(seeds_arr.len());
    for v in seeds_arr {
        let Some(i) = as_exact_i64(v) else {
            return checks;
        };
        seeds.push(i);
    }
    let mut planned = Vec::with_capacity(planned_arr.len());
    for v in planned_arr {
        let Some(i) = as_exact_i64(v) else {
            return checks;
        };
        planned.push(i);
    }
    let seed_set: HashSet<i64> = seeds.iter().copied().collect();
    let planned_set: HashSet<i64> = planned.iter().copied().collect();
    let seeds_ok = seed_set.len() == seeds.len()
        && planned_set.len() == planned.len()
        && seed_set == planned_set;
    checks.insert("seeds".into(), Value::Bool(seeds_ok));

    let (Some(m_vals), Some(b_vals)) = (
        samples.get("method_values").and_then(Value::as_array),
        samples.get("baseline_values").and_then(Value::as_array),
    ) else {
        return checks;
    };
    if m_vals.len() != seeds.len()
        || b_vals.len() != seeds.len()
        || !m_vals.iter().all(is_finite_number)
        || !b_vals.iter().all(is_finite_number)
    {
        return checks;
    }

    let (aligned_m, aligned_b): (Vec<Value>, Vec<Value>) = if fmt == IDENTIFIED_FORMAT {
        let mut aligned = Vec::with_capacity(2);
        for (field, vals) in [("method_seeds", m_vals), ("baseline_seeds", b_vals)] {
            let Some(id_arr) = samples.get(field).and_then(Value::as_array) else {
                checks.insert("seeds".into(), Value::Bool(false));
                return checks;
            };
            if id_arr.len() != vals.len() {
                checks.insert("seeds".into(), Value::Bool(false));
                return checks;
            }
            let mut by_seed: HashMap<i64, Value> = HashMap::with_capacity(vals.len());
            for (id_val, val) in id_arr.iter().zip(vals.iter()) {
                let Some(s) = as_exact_i64(id_val) else {
                    checks.insert("seeds".into(), Value::Bool(false));
                    return checks;
                };
                if by_seed.insert(s, val.clone()).is_some() {
                    checks.insert("seeds".into(), Value::Bool(false));
                    return checks;
                }
            }
            if by_seed.len() != seed_set.len() || !seed_set.iter().all(|s| by_seed.contains_key(s))
            {
                checks.insert("seeds".into(), Value::Bool(false));
                return checks;
            }
            aligned.push(seeds.iter().map(|s| by_seed[s].clone()).collect());
        }
        let mut it = aligned.into_iter();
        (it.next().unwrap(), it.next().unwrap())
    } else if samples.contains_key("method_seeds") || samples.contains_key("baseline_seeds") {
        checks.insert("seeds".into(), Value::Bool(false));
        return checks;
    } else {
        (m_vals.clone(), b_vals.clone())
    };

    let Ok((mean, se)) = paired_statistics(&aligned_m, &aligned_b) else {
        return checks;
    };
    let rep_mean = samples.get("mean_difference").and_then(value_as_finite_f64);
    let rep_se = samples.get("standard_error").and_then(value_as_finite_f64);
    let mut uncertainty = seeds_ok
        && rep_mean
            .map(|r| isclose(r, mean, 1e-6, 0.0))
            .unwrap_or(false)
        && rep_se.map(|r| isclose(r, se, 1e-6, 0.0)).unwrap_or(false);

    if let Some(raw_rule) = protocol_obj.get("decision_rule") {
        match normalize_decision_rule(raw_rule) {
            Ok(rule) => {
                let expected_outcome = measured_outcome(mean, se, &rule);
                let reported_outcome = payload_obj
                    .get("scientific_outcome")
                    .and_then(Value::as_str);
                uncertainty &= reported_outcome == Some(expected_outcome);
            }
            Err(_) => {
                uncertainty = false;
            }
        }
    }
    checks.insert("uncertainty".into(), Value::Bool(uncertainty));
    checks
}

pub fn decode_observation_json(text: &str) -> ResearchResult<Value> {
    decode_strict_json(text, StrictJsonOptions::default())
}

/// Apply protocol-derived constraints onto the base `scientificObservations` schema copy.
pub fn observation_contract(
    base_schema: &Value,
    protocol: Option<&Value>,
) -> ResearchResult<Value> {
    let mut contract = base_schema.clone();
    let Some(proto) = protocol.and_then(Value::as_object) else {
        return Ok(contract);
    };
    if let Some(obs_fmt) = proto.get("observation_format") {
        let norm = normalize_observation_format(obs_fmt)?;
        if let Some(props) = contract
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            props.insert("format".into(), json!({"const": norm}));
        }
    }
    if let Some(scope) = proto.get("measurement_scope").and_then(Value::as_object) {
        for (system, generation) in [
            ("method", "candidate_digest"),
            ("baseline", "baseline_digest"),
        ] {
            if let Some(ctx) = contract
                .pointer_mut(&format!("/properties/comparison/properties/{system}"))
                .and_then(Value::as_object_mut)
            {
                if let Some(cprops) = ctx.get_mut("properties").and_then(Value::as_object_mut) {
                    for field in ["dataset_digest", "split_digest", "budget_unit", "budget"] {
                        if let Some(val) = scope.get(field) {
                            if let Some(fobj) = cprops.get_mut(field).and_then(Value::as_object_mut)
                            {
                                fobj.insert("const".into(), val.clone());
                            }
                        }
                    }
                    if scope.contains_key("candidate_digest")
                        && scope.contains_key("baseline_digest")
                    {
                        if let Some(val) = scope.get(generation) {
                            if let Some(fobj) = cprops
                                .get_mut("system_digest")
                                .and_then(Value::as_object_mut)
                            {
                                fobj.insert("const".into(), val.clone());
                            }
                        }
                    }
                }
                if scope.contains_key("candidate_digest") && scope.contains_key("baseline_digest") {
                    if let Some(req) = ctx.get_mut("required").and_then(Value::as_array_mut) {
                        req.push(Value::String("system_digest".into()));
                    }
                }
            }
        }
    }
    if let Some(planned) = proto.get("random_seeds").and_then(Value::as_array) {
        let min_items = contract
            .pointer("/properties/samples/properties/seeds/minItems")
            .and_then(Value::as_u64)
            .unwrap_or(SEED_MIN_ITEMS as u64) as usize;
        let max_items = contract
            .pointer("/properties/samples/properties/seeds/maxItems")
            .and_then(Value::as_u64)
            .unwrap_or(SEED_MAX_ITEMS as u64) as usize;
        let mut exact_ints = Vec::with_capacity(planned.len());
        let mut all_int = true;
        for v in planned {
            if let Some(i) = as_exact_i64(v) {
                exact_ints.push(i);
            } else {
                all_int = false;
                break;
            }
        }
        let uniq: HashSet<i64> = exact_ints.iter().copied().collect();
        if !(min_items..=max_items).contains(&planned.len())
            || !all_int
            || uniq.len() != planned.len()
        {
            if proto.contains_key("decision_rule") {
                return Err(ResearchError::value_error(
                    "frozen seeds must satisfy the canonical population contract",
                ));
            }
            return Ok(contract);
        }
        if let Some(samples) = contract
            .pointer_mut("/properties/samples/properties")
            .and_then(Value::as_object_mut)
        {
            let count = planned.len() as u64;
            for field in ["seeds", "method_seeds", "baseline_seeds"] {
                if let Some(fobj) = samples.get_mut(field).and_then(Value::as_object_mut) {
                    fobj.insert("minItems".into(), json!(count));
                    fobj.insert("maxItems".into(), json!(count));
                    fobj.insert("uniqueItems".into(), json!(true));
                    if let Some(items) = fobj.get_mut("items").and_then(Value::as_object_mut) {
                        items.insert("enum".into(), Value::Array(planned.clone()));
                    }
                }
            }
            for field in ["method_values", "baseline_values"] {
                if let Some(fobj) = samples.get_mut(field).and_then(Value::as_object_mut) {
                    fobj.insert("minItems".into(), json!(count));
                    fobj.insert("maxItems".into(), json!(count));
                }
            }
        }
    }
    Ok(contract)
}

/// Pure-Rust schema validation for `scientificObservations` matching `contracts/research_program_v1.schema.json`.
fn validate_observation_schema(obs: &Value, protocol: &Value) -> bool {
    let Some(obj) = obs.as_object() else {
        return false;
    };
    let keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    let expected: HashSet<&str> = ["format", "comparison", "partitions", "samples"]
        .into_iter()
        .collect();
    if keys != expected {
        return false;
    }
    let fmt = obj.get("format").and_then(Value::as_str).unwrap_or("");
    if fmt != FORMAT && fmt != IDENTIFIED_FORMAT {
        return false;
    }
    if let Some(req_fmt) = protocol.get("observation_format").and_then(Value::as_str) {
        if fmt != req_fmt {
            return false;
        }
    }
    let Some(comp) = obj.get("comparison").and_then(Value::as_object) else {
        return false;
    };
    if comp.len() != 2 || !comp.contains_key("method") || !comp.contains_key("baseline") {
        return false;
    }
    let scope = protocol.get("measurement_scope").and_then(Value::as_object);
    let require_sys_digest = scope
        .map(|s| s.contains_key("candidate_digest") && s.contains_key("baseline_digest"))
        .unwrap_or(false);
    let allowed_ctx: HashSet<&str> = [
        "dataset",
        "dataset_digest",
        "split_digest",
        "metric",
        "evaluation_partition",
        "budget_unit",
        "budget",
        "system",
        "system_digest",
    ]
    .into_iter()
    .collect();
    for (sys, gen_key) in [
        ("method", "candidate_digest"),
        ("baseline", "baseline_digest"),
    ] {
        let Some(c) = comp.get(sys).and_then(Value::as_object) else {
            return false;
        };
        if !c.keys().all(|k| allowed_ctx.contains(k.as_str())) {
            return false;
        }
        for req in [
            "dataset",
            "dataset_digest",
            "split_digest",
            "metric",
            "evaluation_partition",
            "budget_unit",
            "budget",
            "system",
        ] {
            if !c.contains_key(req) {
                return false;
            }
        }
        if c["dataset"].as_str().map(|s| s.is_empty()).unwrap_or(true)
            || c["metric"].as_str().map(|s| s.is_empty()).unwrap_or(true)
            || c["evaluation_partition"].as_str() != Some("test")
            || !c["dataset_digest"].as_str().map(is_hex64).unwrap_or(false)
            || !c["split_digest"].as_str().map(is_hex64).unwrap_or(false)
            || c["budget_unit"]
                .as_str()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
            || c["system"]
                .as_str()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
            || !c["budget"]
                .as_f64()
                .map(|v| v.is_finite() && v > 0.0)
                .unwrap_or(false)
            || !is_finite_number(&c["budget"])
        {
            return false;
        }
        if let Some(sd) = c.get("system_digest") {
            if !sd.as_str().map(is_hex64).unwrap_or(false) {
                return false;
            }
        } else if require_sys_digest {
            return false;
        }
        if let Some(sc) = scope {
            for f in ["dataset_digest", "split_digest", "budget_unit"] {
                if let Some(sv) = sc.get(f) {
                    if c.get(f) != Some(sv) {
                        return false;
                    }
                }
            }
            if let Some(sb) = sc.get("budget").and_then(value_as_finite_f64) {
                if c.get("budget").and_then(value_as_finite_f64) != Some(sb) {
                    return false;
                }
            }
            if require_sys_digest && c.get("system_digest") != sc.get(gen_key) {
                return false;
            }
        }
    }
    let Some(parts) = obj.get("partitions").and_then(Value::as_object) else {
        return false;
    };
    let part_keys: HashSet<&str> = parts.keys().map(String::as_str).collect();
    let expected_parts: HashSet<&str> = ["dataset_size", "train", "validation", "test"]
        .into_iter()
        .collect();
    if part_keys != expected_parts || !partition_valid(&obj["partitions"]) {
        return false;
    }
    let Some(samples) = obj.get("samples").and_then(Value::as_object) else {
        return false;
    };
    let sample_keys: HashSet<&str> = samples.keys().map(String::as_str).collect();
    let expected_samples: HashSet<&str> = if fmt == IDENTIFIED_FORMAT {
        [
            "seeds",
            "method_values",
            "baseline_values",
            "mean_difference",
            "standard_error",
            "method_seeds",
            "baseline_seeds",
        ]
        .into_iter()
        .collect()
    } else {
        [
            "seeds",
            "method_values",
            "baseline_values",
            "mean_difference",
            "standard_error",
        ]
        .into_iter()
        .collect()
    };
    sample_keys == expected_samples
}

/// Ports `packages/tofu-research/src/research`.
pub fn build_paired_observation(
    protocol: &Value,
    comparison: &Value,
    partitions: &Value,
    method_samples: &Value,
    baseline_samples: &Value,
) -> ResearchResult<Value> {
    let Some(proto_obj) = protocol.as_object() else {
        return Err(ResearchError::value_error(
            "a frozen protocol object is required",
        ));
    };
    let Some(seeds_arr) = proto_obj.get("random_seeds").and_then(Value::as_array) else {
        return Err(ResearchError::value_error(
            "frozen seeds must be distinct integers",
        ));
    };
    let mut seeds = Vec::with_capacity(seeds_arr.len());
    let mut seed_set = HashSet::with_capacity(seeds_arr.len());
    for v in seeds_arr {
        let Some(s) = as_exact_i64(v) else {
            return Err(ResearchError::value_error(
                "frozen seeds must be distinct integers",
            ));
        };
        if !seed_set.insert(s) {
            return Err(ResearchError::value_error(
                "frozen seeds must be distinct integers",
            ));
        }
        seeds.push(s);
    }

    let mut aligned: Vec<Vec<Value>> = Vec::with_capacity(2);
    for records in [method_samples, baseline_samples] {
        let Some(arr) = records.as_array() else {
            return Err(ResearchError::value_error(
                "every frozen seed requires one measured sample",
            ));
        };
        if arr.len() != seeds.len() {
            return Err(ResearchError::value_error(
                "every frozen seed requires one measured sample",
            ));
        }
        let mut values: HashMap<i64, Value> = HashMap::with_capacity(seeds.len());
        for row in arr {
            let Some(robj) = row.as_object() else {
                return Err(ResearchError::value_error(
                    "sample identities must be unique integer seeds",
                ));
            };
            if robj.len() != 2 || !robj.contains_key("seed") || !robj.contains_key("value") {
                return Err(ResearchError::value_error(
                    "sample identities must be unique integer seeds",
                ));
            }
            let Some(s) = as_exact_i64(&robj["seed"]) else {
                return Err(ResearchError::value_error(
                    "sample identities must be unique integer seeds",
                ));
            };
            if values.insert(s, robj["value"].clone()).is_some() {
                return Err(ResearchError::value_error(
                    "sample identities must be unique integer seeds",
                ));
            }
        }
        if values.len() != seed_set.len() || !seed_set.iter().all(|s| values.contains_key(s)) {
            return Err(ResearchError::value_error(
                "sample identities must match the frozen seeds",
            ));
        }
        aligned.push(seeds.iter().map(|s| values[s].clone()).collect());
    }

    let (mean, error) = paired_statistics(&aligned[0], &aligned[1])?;
    let fmt = proto_obj
        .get("observation_format")
        .map(|v| v.as_str().unwrap_or(""))
        .unwrap_or(FORMAT);
    if fmt != FORMAT && fmt != IDENTIFIED_FORMAT {
        return Err(ResearchError::value_error("unsupported observation format"));
    }
    let seeds_json: Vec<Value> = seeds.iter().map(|&s| json!(s)).collect();
    let mut samples = Map::new();
    samples.insert("seeds".into(), Value::Array(seeds_json.clone()));
    samples.insert("method_values".into(), Value::Array(aligned[0].clone()));
    samples.insert("baseline_values".into(), Value::Array(aligned[1].clone()));
    samples.insert("mean_difference".into(), json!(mean));
    samples.insert("standard_error".into(), json!(error));
    if fmt == IDENTIFIED_FORMAT {
        samples.insert("method_seeds".into(), Value::Array(seeds_json.clone()));
        samples.insert("baseline_seeds".into(), Value::Array(seeds_json));
    }

    let obs = json!({
        "format": fmt,
        "comparison": comparison,
        "partitions": partitions,
        "samples": Value::Object(samples),
    });
    let mut payload = Map::new();
    payload.insert("scientific_observations".into(), obs.clone());
    if let Some(rule) = proto_obj.get("decision_rule") {
        // Validate decision_rule and observation_format constraints first
        let _ = normalize_decision_rule(rule)?;
        payload.insert(
            "scientific_outcome".into(),
            Value::String(measured_outcome(mean, error, rule).to_string()),
        );
    }
    if proto_obj.contains_key("observation_format") {
        normalize_observation_format(&proto_obj["observation_format"])?;
    }
    if !validate_observation_schema(&obs, protocol) {
        return Err(ResearchError::value_error(
            "measured observation violates its schema",
        ));
    }
    let payload_val = Value::Object(payload);
    let checks = verify_observations(&payload_val, protocol);
    if !checks.values().all(|v| v.as_bool() == Some(true)) {
        return Err(ResearchError::value_error(
            "measured observation does not match its frozen protocol",
        ));
    }
    Ok(payload_val)
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use super::*;

    pub(crate) fn sample_protocol_and_observation(
        method_vals: &[f64],
        baseline_vals: &[f64],
        evidence_ref: &str,
    ) -> (Value, Value, Value) {
        let partitions = json!({
            "dataset_size": 100,
            "train": [[0, 70]],
            "validation": [[70, 85]],
            "test": [[85, 100]],
        });
        let split_digest = partition_digest(&partitions);
        let ds_digest = "a".repeat(64);
        let seeds: Vec<i64> = (1..=(method_vals.len() as i64)).collect();
        let protocol = json!({
            "primary_metric": "accuracy",
            "baseline": "BaselineNet",
            "dataset": "heldout-bench-v1",
            "falsifier": "Accuracy gain below 0.05 at 2*SE",
            "random_seeds": seeds,
            "decision_rule": {
                "direction": "higher",
                "minimum_effect": 0.05,
                "uncertainty_multiplier": 2.0,
            },
            "measurement_scope": {
                "dataset_digest": ds_digest,
                "split_digest": split_digest,
                "budget": 10.0,
                "budget_unit": "gpu_hours",
            },
        });
        let comparison = json!({
            "method": {
                "system": "ProposedNet",
                "dataset": "heldout-bench-v1",
                "metric": "accuracy",
                "dataset_digest": ds_digest,
                "split_digest": split_digest,
                "evaluation_partition": "test",
                "budget": 10.0,
                "budget_unit": "gpu_hours",
            },
            "baseline": {
                "system": "BaselineNet",
                "dataset": "heldout-bench-v1",
                "metric": "accuracy",
                "dataset_digest": ds_digest,
                "split_digest": split_digest,
                "evaluation_partition": "test",
                "budget": 10.0,
                "budget_unit": "gpu_hours",
            },
        });
        let m_samples: Value = seeds
            .iter()
            .zip(method_vals.iter())
            .map(|(&s, &v)| json!({"seed": s, "value": v}))
            .collect();
        let b_samples: Value = seeds
            .iter()
            .zip(baseline_vals.iter())
            .map(|(&s, &v)| json!({"seed": s, "value": v}))
            .collect();
        let mut obs_payload =
            build_paired_observation(&protocol, &comparison, &partitions, &m_samples, &b_samples)
                .expect("build valid paired observation");
        let mut audit = Map::new();
        for key in CHECKS {
            audit.insert(key.to_string(), json!({"evidence_refs": [evidence_ref]}));
        }
        obs_payload
            .as_object_mut()
            .unwrap()
            .insert("scientific_audit".into(), Value::Object(audit));
        let receipt = json!({
            "tool": "run_command",
            "call_id": "call-1",
            "source_task_id": "exp-task-1",
            "status": "done",
            "result_digest": "b".repeat(64),
            "artifact_ref": evidence_ref,
            "result_excerpt": serde_json::to_string(&obs_payload).unwrap(),
        });
        (protocol, obs_payload, receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::sample_protocol_and_observation;
    use super::*;

    #[test]
    fn test_paired_statistics_and_outcome() {
        let m = vec![json!(0.90), json!(0.92), json!(0.91)];
        let b = vec![json!(0.80), json!(0.81), json!(0.82)];
        let (mean, se) = paired_statistics(&m, &b).unwrap();
        assert!((mean - 0.1).abs() < 1e-12);
        assert!((se - (0.01f64 / 3.0f64.sqrt())).abs() < 1e-12);
        let rule =
            json!({"direction": "higher", "minimum_effect": 0.05, "uncertainty_multiplier": 2.0});
        assert_eq!(measured_outcome(mean, se, &rule), "supported");

        // Lower-is-better direction: negative diff means improvement
        let lower_rule =
            json!({"direction": "lower", "minimum_effect": 0.05, "uncertainty_multiplier": 2.0});
        assert_eq!(measured_outcome(-0.10, 0.005, &lower_rule), "supported");
        assert_eq!(measured_outcome(0.02, 0.005, &lower_rule), "refuted");
        // Straddling threshold or exact boundary yields inconclusive
        assert_eq!(measured_outcome(0.06, 0.01, &rule), "inconclusive");
        assert_eq!(measured_outcome(0.05, 0.0, &rule), "inconclusive");
        assert_eq!(measured_outcome(f64::NAN, 0.01, &rule), "inconclusive");
        assert_eq!(measured_outcome(0.20, -0.01, &rule), "inconclusive");
        assert_eq!(measured_outcome(0.20, 0.01, &json!({})), "inconclusive");
    }

    #[test]
    fn test_paired_statistics_edge_cases_reject_empty_single_mismatch_nonfinite_and_oversized() {
        // Empty sample lists
        let empty = paired_statistics(&[], &[]).unwrap_err();
        assert_eq!(
            empty.message,
            "paired statistics require equally sized finite sample lists"
        );
        // Single sample (n=1 < SEED_MIN_ITEMS=2)
        let single = paired_statistics(&[json!(1.0)], &[json!(0.5)]).unwrap_err();
        assert_eq!(
            single.message,
            "paired statistics require equally sized finite sample lists"
        );
        // Mismatched lengths
        let mismatch = paired_statistics(&[json!(1.0), json!(2.0)], &[json!(1.0)]).unwrap_err();
        assert_eq!(
            mismatch.message,
            "paired statistics require equally sized finite sample lists"
        );
        // Exceeding SEED_MAX_ITEMS (32)
        let over: Vec<Value> = (0..33).map(|i| json!(i as f64)).collect();
        let over_err = paired_statistics(&over, &over).unwrap_err();
        assert_eq!(
            over_err.message,
            "paired statistics require equally sized finite sample lists"
        );
        // Non-numeric / bool / null elements
        let bool_err =
            paired_statistics(&[json!(true), json!(1.0)], &[json!(0.0), json!(0.0)]).unwrap_err();
        assert_eq!(
            bool_err.message,
            "paired statistics require equally sized finite sample lists"
        );
        let null_err =
            paired_statistics(&[json!(1.0), json!(null)], &[json!(0.0), json!(0.0)]).unwrap_err();
        assert_eq!(
            null_err.message,
            "paired statistics require equally sized finite sample lists"
        );
        // Non-finite difference (1e308 - (-1e308) = +inf)
        let inf_diff = paired_statistics(
            &[json!(1e308), json!(1e308)],
            &[json!(-1e308), json!(-1e308)],
        )
        .unwrap_err();
        assert_eq!(inf_diff.message, "paired differences must be finite");

        // fsum / hypot_slice reject NaN and Infinity directly
        assert_eq!(fsum(&[1.0, f64::NAN]), None);
        assert_eq!(fsum(&[1.0, f64::INFINITY]), None);
        assert_eq!(hypot_slice(&[3.0, 4.0]), Some(5.0));
        assert_eq!(hypot_slice(&[0.0, 0.0]), Some(0.0));
        assert_eq!(hypot_slice(&[f64::NAN]), None);
    }

    #[test]
    fn test_paired_statistics_overflow_resilient() {
        let big = 1e308;
        let m = vec![json!(big), json!(big)];
        let b = vec![json!(0.0), json!(0.0)];
        let (mean, se) = paired_statistics(&m, &b).unwrap();
        assert!(mean.is_finite());
        assert_eq!(se, 0.0);
    }

    #[test]
    fn test_partition_validation_and_observation_tamper_detection() {
        assert!(partition_valid(&json!({
            "dataset_size": 10,
            "train": [[0, 6]],
            "validation": [[6, 8]],
            "test": [[8, 10]]
        })));
        // Overlapping splits
        assert!(!partition_valid(&json!({
            "dataset_size": 10,
            "train": [[0, 7]],
            "validation": [[6, 8]],
            "test": [[8, 10]]
        })));
        // Gap between train and validation
        assert!(!partition_valid(&json!({
            "dataset_size": 10,
            "train": [[0, 5]],
            "validation": [[6, 8]],
            "test": [[8, 10]]
        })));
        // Dataset too small (< 3)
        assert!(!partition_valid(&json!({
            "dataset_size": 2,
            "train": [[0, 1]],
            "validation": [[1, 2]],
            "test": [[1, 2]]
        })));

        let (protocol, obs_payload, _) =
            sample_protocol_and_observation(&[0.90, 0.92, 0.91], &[0.80, 0.81, 0.82], "art-1");
        assert_eq!(obs_payload["scientific_outcome"], "supported");
        let checks = verify_observations(&obs_payload, &protocol);
        for key in CHECKS {
            assert_eq!(checks[key], json!(true), "check {key} failed");
        }

        // Tamper mean_difference -> uncertainty check fails
        let mut tampered_mean = obs_payload.clone();
        tampered_mean["scientific_observations"]["samples"]["mean_difference"] = json!(0.5);
        let c_mean = verify_observations(&tampered_mean, &protocol);
        assert_eq!(c_mean["uncertainty"], json!(false));

        // Tamper baseline budget -> baseline_fairness check fails
        let mut tampered_budget = obs_payload.clone();
        tampered_budget["scientific_observations"]["comparison"]["baseline"]["budget"] = json!(5.0);
        let c_budget = verify_observations(&tampered_budget, &protocol);
        assert_eq!(c_budget["baseline_fairness"], json!(false));

        // Tamper seeds -> seeds check fails
        let mut tampered_seeds = obs_payload.clone();
        tampered_seeds["scientific_observations"]["samples"]["seeds"] = json!([1, 2, 99]);
        let c_seeds = verify_observations(&tampered_seeds, &protocol);
        assert_eq!(c_seeds["seeds"], json!(false));
    }
}
