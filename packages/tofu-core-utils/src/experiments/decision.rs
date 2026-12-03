//! Deterministic cluster-level inference, CPython-compatible MT19937 bootstrap, and SRM diagnostics.

use std::collections::HashSet;
use std::f64::consts::PI;

use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::py_truthy;

const MT_N: usize = 624;
const MT_M: usize = 397;
const MATRIX_A: u32 = 0x9908_b0df;
const UPPER_MASK: u32 = 0x8000_0000;
const LOWER_MASK: u32 = 0x7fff_ffff;

/// CPython-compatible Mersenne Twister (`random.Random` seeded with a 64-bit integer).
pub(crate) struct PyMt19937 {
    mt: [u32; MT_N],
    index: usize,
}

impl PyMt19937 {
    pub(crate) fn from_u64_seed(seed: u64) -> Self {
        let mut key = Vec::with_capacity(2);
        if seed == 0 {
            key.push(0);
        } else {
            let mut s = seed;
            while s != 0 {
                key.push((s & 0xffff_ffff) as u32);
                s >>= 32;
            }
        }
        Self::from_key(&key)
    }

    fn init_genrand(s: u32) -> [u32; MT_N] {
        let mut mt = [0u32; MT_N];
        mt[0] = s;
        for i in 1..MT_N {
            mt[i] = 1_812_433_253u32
                .wrapping_mul(mt[i - 1] ^ (mt[i - 1] >> 30))
                .wrapping_add(i as u32);
        }
        mt
    }

    fn from_key(init_key: &[u32]) -> Self {
        let mut mt = Self::init_genrand(19_650_218);
        let mut i: usize = 1;
        let mut j: usize = 0;
        let key_len = init_key.len();
        let mut k = MT_N.max(key_len);
        while k > 0 {
            mt[i] = (mt[i] ^ ((mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_mul(1_664_525)))
                .wrapping_add(init_key[j])
                .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= MT_N {
                mt[0] = mt[MT_N - 1];
                i = 1;
            }
            if j >= key_len {
                j = 0;
            }
            k -= 1;
        }
        for _ in 0..(MT_N - 1) {
            mt[i] = (mt[i] ^ ((mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_mul(1_566_083_941)))
                .wrapping_sub(i as u32);
            i += 1;
            if i >= MT_N {
                mt[0] = mt[MT_N - 1];
                i = 1;
            }
        }
        mt[0] = UPPER_MASK;
        Self { mt, index: MT_N }
    }

    fn twist(&mut self) {
        for kk in 0..(MT_N - MT_M) {
            let y = (self.mt[kk] & UPPER_MASK) | (self.mt[kk + 1] & LOWER_MASK);
            self.mt[kk] = self.mt[kk + MT_M] ^ (y >> 1) ^ if (y & 1) != 0 { MATRIX_A } else { 0 };
        }
        for kk in (MT_N - MT_M)..(MT_N - 1) {
            let y = (self.mt[kk] & UPPER_MASK) | (self.mt[kk + 1] & LOWER_MASK);
            self.mt[kk] =
                self.mt[kk + MT_M - MT_N] ^ (y >> 1) ^ if (y & 1) != 0 { MATRIX_A } else { 0 };
        }
        let y = (self.mt[MT_N - 1] & UPPER_MASK) | (self.mt[0] & LOWER_MASK);
        self.mt[MT_N - 1] = self.mt[MT_M - 1] ^ (y >> 1) ^ if (y & 1) != 0 { MATRIX_A } else { 0 };
        self.index = 0;
    }

    pub(crate) fn genrand_u32(&mut self) -> u32 {
        if self.index >= MT_N {
            self.twist();
        }
        let mut y = self.mt[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    fn getrandbits(&mut self, k: u32) -> usize {
        if k == 0 {
            return 0;
        }
        if k <= 32 {
            return (self.genrand_u32() >> (32 - k)) as usize;
        }
        let mut result: usize = 0;
        let mut shift: u32 = 0;
        let mut remaining = k;
        while remaining > 0 {
            let chunk = remaining.min(32);
            let bits = (self.genrand_u32() >> (32 - chunk)) as usize;
            result |= bits << shift;
            shift += chunk;
            remaining -= chunk;
        }
        result
    }

    pub(crate) fn randbelow(&mut self, n: usize) -> usize {
        let k = (usize::BITS - n.leading_zeros()).max(1);
        loop {
            let r = self.getrandbits(k);
            if r < n {
                return r;
            }
        }
    }
}

/// High-precision complementary error function `erfc(x)` accurate to ~2e-15 across `[0, ∞)`.
pub(crate) fn erfc_f64(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x < 0.0 {
        return 2.0 - erfc_f64(-x);
    }
    if x == 0.0 {
        return 1.0;
    }
    if x > 28.0 {
        return 0.0;
    }
    let inv_sqrt_pi = 1.0 / PI.sqrt();
    if x <= 1.5 {
        let x2 = x * x;
        let mut term = x;
        let mut total = x;
        for n in 1..100u32 {
            term *= (2.0 * x2) / f64::from(2 * n + 1);
            total += term;
            if term <= total * 1e-17 {
                break;
            }
        }
        let erf_val = (2.0 * inv_sqrt_pi) * (-x2).exp() * total;
        return (1.0 - erf_val).max(0.0);
    }
    // Laplace continued fraction for erfc(x) evaluated with Modified Lentz.
    let tiny = 1e-300_f64;
    let mut f = x;
    let mut c = f;
    let mut d = 0.0_f64;
    for k in 1..200u32 {
        let a = 0.5 * f64::from(k);
        d = x + a * d;
        if d.abs() < tiny {
            d = tiny;
        }
        c = x + a / c;
        if c.abs() < tiny {
            c = tiny;
        }
        d = 1.0 / d;
        let delta = c * d;
        f *= delta;
        if (delta - 1.0).abs() < 1e-16 {
            break;
        }
    }
    inv_sqrt_pi * (-(x * x)).exp() / f
}

fn py_round(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    let rounded = (value * factor).round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn f64_num(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

fn compensated_mean(values: &[f64]) -> f64 {
    let mut sum = 0.0_f64;
    let mut comp = 0.0_f64;
    for &x in values {
        let t = sum + x;
        if sum.abs() >= x.abs() {
            comp += (sum - t) + x;
        } else {
            comp += (x - t) + sum;
        }
        sum = t;
    }
    (sum + comp) / (values.len() as f64)
}

fn finite_values(values: Option<&Value>) -> Vec<f64> {
    let Some(Value::Array(items)) = values else {
        return Vec::new();
    };
    let mut result = Vec::with_capacity(items.len());
    for value in items {
        match value {
            Value::Bool(b) => result.push(if *b { 1.0 } else { 0.0 }),
            Value::Number(n) => {
                if let Some(f) = n.as_f64() {
                    if f.is_finite() {
                        result.push(f);
                    }
                }
            }
            Value::String(s) => {
                if let Ok(f) = s.trim().parse::<f64>() {
                    if f.is_finite() {
                        result.push(f);
                    }
                }
            }
            _ => {}
        }
    }
    result
}

fn percentile(sorted_values: &[f64], probability: f64) -> CoreUtilsResult<f64> {
    if sorted_values.is_empty() {
        return Err(CoreUtilsError::value_error(
            "percentile requires observations",
        ));
    }
    let position = probability.clamp(0.0, 1.0) * ((sorted_values.len() - 1) as f64);
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    if lower == upper {
        return Ok(sorted_values[lower]);
    }
    let fraction = position - (lower as f64);
    Ok(sorted_values[lower] * (1.0 - fraction) + sorted_values[upper] * fraction)
}

fn p90(values: Option<&Value>) -> Option<f64> {
    let mut rows = finite_values(values);
    if rows.is_empty() {
        return None;
    }
    rows.sort_by(f64::total_cmp);
    let idx = ((0.9 * (rows.len() as f64)).ceil() as isize - 1).max(0) as usize;
    Some(rows[idx.min(rows.len() - 1)])
}

fn val_to_i64(value: Option<&Value>) -> CoreUtilsResult<i64> {
    match value {
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| CoreUtilsError::value_error("integer overflow"))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Ok(f.trunc() as i64)
                } else {
                    Err(CoreUtilsError::value_error(
                        "cannot convert non-finite float to int",
                    ))
                }
            } else {
                Err(CoreUtilsError::value_error("invalid integer value"))
            }
        }
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| CoreUtilsError::value_error(format!("invalid literal for int(): {s:?}"))),
        _ => Err(CoreUtilsError::type_error(
            "int() argument must be a string or a real number",
        )),
    }
}

fn val_to_i64_or_zero(value: Option<&Value>) -> CoreUtilsResult<i64> {
    if !py_truthy(value) {
        return Ok(0);
    }
    val_to_i64(value)
}

fn val_to_f64(value: Option<&Value>) -> CoreUtilsResult<f64> {
    match value {
        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n
            .as_f64()
            .ok_or_else(|| CoreUtilsError::value_error("invalid float value")),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| {
            CoreUtilsError::value_error(format!("could not convert string to float: {s:?}"))
        }),
        _ => Err(CoreUtilsError::type_error(
            "float() argument must be a string or a real number",
        )),
    }
}

fn val_to_f64_or_zero(value: Option<&Value>) -> CoreUtilsResult<f64> {
    if !py_truthy(value) {
        return Ok(0.0);
    }
    val_to_f64(value)
}

struct BootstrapStats {
    estimate: f64,
    lower: f64,
    upper: f64,
    confidence: f64,
    control_units: usize,
    candidate_units: usize,
    iterations: usize,
}

impl BootstrapStats {
    fn to_value(&self) -> Value {
        json!({
            "estimate": self.estimate,
            "lower": self.lower,
            "upper": self.upper,
            "confidence": self.confidence,
            "method": "assignment_unit_percentile_bootstrap",
            "controlUnits": self.control_units,
            "candidateUnits": self.candidate_units,
            "iterations": self.iterations,
        })
    }
}

fn compute_bootstrap(
    left: &[f64],
    right: &[f64],
    confidence: f64,
    seed: &str,
    iterations: i64,
) -> CoreUtilsResult<Option<BootstrapStats>> {
    if left.is_empty() || right.is_empty() {
        return Ok(None);
    }
    let estimate = compensated_mean(right) - compensated_mean(left);
    let digest = Sha256::digest(seed.as_bytes());
    let random_seed = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    let mut generator = PyMt19937::from_u64_seed(random_seed);
    let n_iter = iterations.clamp(200, 10_000) as usize;
    let left_len = left.len();
    let right_len = right.len();
    let mut samples = Vec::with_capacity(n_iter);
    for _ in 0..n_iter {
        let mut control_sum = 0.0_f64;
        for _ in 0..left_len {
            control_sum += left[generator.randbelow(left_len)];
        }
        let mut candidate_sum = 0.0_f64;
        for _ in 0..right_len {
            candidate_sum += right[generator.randbelow(right_len)];
        }
        samples.push((candidate_sum / (right_len as f64)) - (control_sum / (left_len as f64)));
    }
    samples.sort_by(f64::total_cmp);
    let alpha = 1.0 - confidence;
    let lower = py_round(percentile(&samples, alpha / 2.0)?, 9);
    let upper = py_round(percentile(&samples, 1.0 - alpha / 2.0)?, 9);
    Ok(Some(BootstrapStats {
        estimate: py_round(estimate, 9),
        lower,
        upper,
        confidence,
        control_units: left_len,
        candidate_units: right_len,
        iterations: samples.len(),
    }))
}

/// Deterministic assignment-unit percentile bootstrap for `candidate - control`.
pub fn bootstrap_mean_difference(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "bootstrap payload must be an object",
        ));
    };
    let left = finite_values(map.get("control"));
    let right = finite_values(map.get("candidate"));
    let confidence = val_to_f64(map.get("confidence"))?;
    let seed = map
        .get("seed")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("seed must be a string"))?;
    let iterations = match map.get("iterations") {
        Some(v) if !v.is_null() => val_to_i64(Some(v))?,
        _ => 2_000,
    };
    match compute_bootstrap(&left, &right, confidence, seed, iterations)? {
        Some(stats) => Ok(stats.to_value()),
        None => Ok(Value::Null),
    }
}

struct SrmResult {
    tested: bool,
    mismatch: bool,
    value: Value,
}

fn compute_srm(
    observed: &Map<String, Value>,
    expected_bps: &[(String, i64)],
    alpha: f64,
) -> CoreUtilsResult<SrmResult> {
    let names: Vec<(&str, i64)> = expected_bps
        .iter()
        .filter(|(_, bps)| *bps > 0)
        .map(|(name, bps)| (name.as_str(), *bps))
        .collect();

    let mut obs_counts: Vec<(&str, i64)> = Vec::with_capacity(names.len());
    let mut total: i64 = 0;
    for &(name, _) in &names {
        let count = match observed.get(name) {
            Some(v) => val_to_i64(Some(v))?,
            None => 0,
        };
        obs_counts.push((name, count));
        total += count.max(0);
    }

    let mut obs_map = Map::with_capacity(obs_counts.len());
    for &(name, count) in &obs_counts {
        obs_map.insert(name.to_owned(), Value::Number(count.into()));
    }

    if total <= 0 || names.len() < 2 {
        return Ok(SrmResult {
            tested: false,
            mismatch: false,
            value: json!({
                "tested": false,
                "mismatch": false,
                "pValue": Value::Null,
                "alpha": alpha,
                "observed": Value::Object(obs_map),
            }),
        });
    }

    let denominator: i64 = names.iter().map(|(_, bps)| *bps).sum();
    let mut chi_square = 0.0_f64;
    let mut expected_counts: Vec<(&str, f64)> = Vec::with_capacity(names.len());
    for (&(name, bps), &(_, count)) in names.iter().zip(obs_counts.iter()) {
        let expected = (total as f64) * (bps as f64) / (denominator as f64);
        expected_counts.push((name, expected));
        if expected > 0.0 {
            let diff = (count as f64) - expected;
            chi_square += (diff * diff) / expected;
        }
    }

    let p_value = erfc_f64((chi_square.max(0.0) / 2.0).sqrt());
    let tested = names.len() == 2 && expected_counts.iter().all(|(_, v)| *v >= 5.0);
    let mismatch = tested && p_value < alpha;

    let mut exp_map = Map::with_capacity(expected_counts.len());
    for &(name, val) in &expected_counts {
        exp_map.insert(name.to_owned(), f64_num(py_round(val, 3)));
    }

    Ok(SrmResult {
        tested,
        mismatch,
        value: json!({
            "tested": tested,
            "mismatch": mismatch,
            "pValue": f64_num(py_round(p_value, 9)),
            "alpha": alpha,
            "chiSquare": f64_num(py_round(chi_square, 6)),
            "observed": Value::Object(obs_map),
            "expected": Value::Object(exp_map),
        }),
    })
}

/// Chi-square sample ratio mismatch diagnostic for one multinomial allocation.
pub fn sample_ratio_mismatch(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error("srm payload must be an object"));
    };
    let observed = map
        .get("observed")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("observed must be an object"))?;
    let expected_raw = map
        .get("expected_bps")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("expected_bps must be an object"))?;
    let alpha = val_to_f64(map.get("alpha"))?;

    let mut expected_bps = Vec::with_capacity(expected_raw.len());
    for (name, val) in expected_raw {
        expected_bps.push((name.clone(), val_to_i64(Some(val))?));
    }
    Ok(compute_srm(observed, &expected_bps, alpha)?.value)
}

/// Analyze the two-arm context-cost experiment without silent fallbacks.
pub fn analyze_context_cost(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(root) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "context-cost analyzer requires spec and arm observations",
        ));
    };
    let (Some(spec), Some(arms)) = (
        root.get("spec").and_then(Value::as_object),
        root.get("arms").and_then(Value::as_object),
    ) else {
        return Err(CoreUtilsError::value_error(
            "context-cost analyzer requires spec and arm observations",
        ));
    };
    let Some(analysis) = spec.get("analysis").and_then(Value::as_object) else {
        return Err(CoreUtilsError::value_error(
            "context-cost spec has no analysis plan",
        ));
    };
    let (Some(control), Some(candidate)) = (
        arms.get("control").and_then(Value::as_object),
        arms.get("optimized").and_then(Value::as_object),
    ) else {
        return Err(CoreUtilsError::value_error(
            "context-cost analyzer requires control and optimized arms",
        ));
    };

    let minimum = val_to_i64(analysis.get("minimumSampleSizePerArm"))?;
    let confidence = val_to_f64(analysis.get("confidence"))?;
    let coverage_floor = val_to_f64(analysis.get("minimumPricingCoverage"))?;
    let margin = val_to_f64(analysis.get("qualityNoninferiorityMargin"))?;
    let latency_ceiling = val_to_f64(analysis.get("maximumLatencyRegressionRatio"))?;
    let fixed_horizon = val_to_i64(analysis.get("maximumAssignmentUnits"))?;
    let srm_alpha = val_to_f64(analysis.get("srmAlpha"))?;
    let digest = match spec.get("specDigest") {
        Some(Value::String(s)) => s.clone(),
        Some(v) if py_truthy(Some(v)) => v.to_string(),
        _ => String::new(),
    };

    let assigned_control = val_to_i64_or_zero(control.get("assignedUnits"))?.max(0);
    let assigned_optimized = val_to_i64_or_zero(candidate.get("assignedUnits"))?.max(0);
    let mut assigned_map = Map::with_capacity(2);
    assigned_map.insert("control".into(), Value::Number(assigned_control.into()));
    assigned_map.insert("optimized".into(), Value::Number(assigned_optimized.into()));

    let mut allocations: Vec<(String, i64)> = Vec::new();
    if let Some(Value::Array(spec_arms)) = spec.get("arms") {
        for item in spec_arms {
            if let Some(arm_obj) = item.as_object() {
                let arm_id = match arm_obj.get("id") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => "None".to_owned(),
                    Some(other) => other.to_string(),
                };
                let bps = val_to_i64_or_zero(arm_obj.get("allocationBps"))?;
                if let Some(existing) = allocations.iter_mut().find(|(k, _)| k == &arm_id) {
                    existing.1 = bps;
                } else {
                    allocations.push((arm_id, bps));
                }
            }
        }
    }

    let srm = compute_srm(&assigned_map, &allocations, srm_alpha)?;

    let control_costs = finite_values(control.get("fullyPricedCosts"));
    let candidate_costs = finite_values(candidate.get("fullyPricedCosts"));
    let control_quality = finite_values(control.get("qualityByUnit"));
    let candidate_quality = finite_values(candidate.get("qualityByUnit"));

    let cost_interval = compute_bootstrap(
        &control_costs,
        &candidate_costs,
        confidence,
        &format!("{digest}:cost"),
        2_000,
    )?;
    let quality_interval = compute_bootstrap(
        &control_quality,
        &candidate_quality,
        confidence,
        &format!("{digest}:quality"),
        2_000,
    )?;

    let control_p90 = p90(control.get("latencyByUnit"));
    let candidate_p90 = p90(candidate.get("latencyByUnit"));
    let latency_ratio = match (candidate_p90, control_p90) {
        (Some(cand), Some(ctrl)) if ctrl != 0.0 => Some(cand / ctrl),
        _ => None,
    };

    let mut invalid_reasons: Vec<&'static str> = Vec::new();
    let analysis_start_verified = py_truthy(root.get("analysisStartVerified"));
    if !analysis_start_verified {
        invalid_reasons.push("analysis_start_unknown");
    }
    let analysis_closed = py_truthy(root.get("analysisClosed"));
    let analysis_seal_verified = py_truthy(root.get("analysisSealVerified"));
    if analysis_closed && !analysis_seal_verified {
        invalid_reasons.push("analysis_seal_unknown");
    }
    if py_truthy(root.get("truncated")) {
        invalid_reasons.push("truncated_source");
    }
    if val_to_i64_or_zero(root.get("invalidRows"))? > 0 {
        invalid_reasons.push("invalid_outcomes");
    }
    let mut observed_digests: HashSet<String> = HashSet::new();
    if let Some(Value::Array(raw_digests)) = root.get("observedSpecDigests") {
        for value in raw_digests {
            if py_truthy(Some(value)) {
                let s = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                observed_digests.insert(s);
            }
        }
    }
    if val_to_i64_or_zero(root.get("unversionedOutcomes"))? > 0 {
        invalid_reasons.push("unversioned_outcomes");
    }
    if !observed_digests.is_empty()
        && !(observed_digests.len() == 1 && observed_digests.contains(&digest))
    {
        invalid_reasons.push("mixed_spec_digests");
    }
    if val_to_i64_or_zero(root.get("unverifiedExposures"))? > 0 {
        invalid_reasons.push("unverified_exposures");
    }
    if val_to_i64_or_zero(root.get("pendingExposures"))? > 0 {
        invalid_reasons.push("pending_exposures");
    }
    if val_to_i64_or_zero(root.get("crossArmUnits"))? > 0 {
        invalid_reasons.push("cross_arm_assignment");
    }
    if val_to_i64_or_zero(root.get("metricExtractionErrors"))? > 0 {
        invalid_reasons.push("metric_extraction_failed");
    }
    if srm.mismatch {
        invalid_reasons.push("sample_ratio_mismatch");
    }

    let sample_ready = assigned_control >= minimum && assigned_optimized >= minimum;
    let pricing_control = val_to_f64_or_zero(control.get("pricingCoverage"))?;
    let pricing_optimized = val_to_f64_or_zero(candidate.get("pricingCoverage"))?;
    let pricing_ready = pricing_control >= coverage_floor && pricing_optimized >= coverage_floor;
    let quality_ready =
        (control_quality.len() as i64) >= minimum && (candidate_quality.len() as i64) >= minimum;
    let latency_ready = control_p90.is_some() && candidate_p90.is_some();
    let srm_ready = srm.tested;
    let fixed_horizon_reached = py_truthy(root.get("fixedHorizonReached"));

    let quality_noninferior = quality_interval
        .as_ref()
        .is_some_and(|interval| interval.lower >= -margin);
    let cost_reduction_established = cost_interval
        .as_ref()
        .is_some_and(|interval| interval.upper < 0.0);
    let latency_guardrail_passed = latency_ratio.is_some_and(|ratio| ratio <= latency_ceiling);

    let mut blockers: Vec<&'static str> = invalid_reasons.clone();
    if !analysis_closed {
        blockers.push("experiment_still_enrolling");
    }
    if !fixed_horizon_reached {
        blockers.push("fixed_horizon_not_reached");
    }
    if !sample_ready {
        blockers.push("insufficient_assigned_units");
    }
    if !pricing_ready {
        blockers.push("incomplete_pricing");
    }
    if !quality_ready {
        blockers.push("quality_not_measured");
    }
    if !latency_ready {
        blockers.push("latency_not_measured");
    }
    if sample_ready && !srm_ready {
        blockers.push("sample_ratio_diagnostic_not_ready");
    }
    if quality_ready && !quality_noninferior {
        blockers.push("quality_noninferiority_not_established");
    }
    if sample_ready && pricing_ready && !cost_reduction_established {
        blockers.push("cost_reduction_not_established");
    }
    if latency_ready && !latency_guardrail_passed {
        blockers.push("latency_guardrail_failed");
    }

    let data_valid = invalid_reasons.is_empty();
    let decision_eligible = data_valid
        && analysis_closed
        && fixed_horizon_reached
        && sample_ready
        && pricing_ready
        && quality_ready
        && latency_ready
        && srm_ready;
    let promotion_eligible = decision_eligible
        && quality_noninferior
        && cost_reduction_established
        && latency_guardrail_passed;

    let status = if !invalid_reasons.is_empty() {
        "invalid_data"
    } else if !analysis_closed || !fixed_horizon_reached || !sample_ready || !srm_ready {
        "collecting"
    } else if !(pricing_ready && quality_ready && latency_ready) {
        "missing_required_metrics"
    } else if promotion_eligible {
        "promote"
    } else {
        "do_not_promote"
    };

    Ok(json!({
        "contractVersion": "tofu.experiment-decision/v1",
        "status": status,
        "dataValid": data_valid,
        "sampleReady": sample_ready,
        "pricingReady": pricing_ready,
        "qualityReady": quality_ready,
        "latencyReady": latency_ready,
        "srmReady": srm_ready,
        "analysisClosed": analysis_closed,
        "analysisStartVerified": analysis_start_verified,
        "analysisSealVerified": analysis_seal_verified,
        "fixedHorizonReached": fixed_horizon_reached,
        "maximumAssignmentUnits": fixed_horizon,
        "decisionEligible": decision_eligible,
        "promotionEligible": promotion_eligible,
        "blockers": blockers,
        "srm": srm.value,
        "pricingCoverage": {
            "control": pricing_control,
            "optimized": pricing_optimized,
        },
        "costDifferenceUsd": cost_interval.map_or(Value::Null, |c| c.to_value()),
        "qualityDifference": quality_interval.map_or(Value::Null, |q| q.to_value()),
        "qualityNoninferiorityMargin": margin,
        "qualityNoninferior": quality_noninferior,
        "costReductionEstablished": cost_reduction_established,
        "latencyP90": {
            "controlMs": control_p90.map_or(Value::Null, f64_num),
            "optimizedMs": candidate_p90.map_or(Value::Null, f64_num),
            "ratio": latency_ratio.map_or(Value::Null, |r| f64_num(py_round(r, 6))),
            "maximumRegressionRatio": latency_ceiling,
            "guardrailPassed": latency_guardrail_passed,
        },
    }))
}
