//! Key enablement, billing-stop precedence, and last-resort guard logic.

use std::cmp::Ordering;

use serde_json::{Map, Value};

use super::model::{
    as_i64_or_zero, is_truthy, managed_billing_stop, MIN_ATTEMPTS, MIN_SUCCESS_RATE,
};

pub fn credential_auto_disabled(entry: Option<&Map<String, Value>>) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    let successes = as_i64_or_zero(entry.get("success"));
    let failures = as_i64_or_zero(entry.get("credential_failures"));
    let total = successes + failures;
    total >= MIN_ATTEMPTS && (successes as f64 / total as f64) < MIN_SUCCESS_RATE
}

pub fn has_explicit_false_override(pk: &str, overrides: &Map<String, Value>) -> bool {
    overrides.get(pk) == Some(&Value::Bool(false))
}

pub fn billing_stop_recorded(entry: Option<&Map<String, Value>>, model: &str) -> bool {
    if model.is_empty() {
        return false;
    }
    entry
        .and_then(|e| e.get("exhausted_models"))
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(model))
}

pub fn raw_enabled(pk: &str, stats: &Map<String, Value>, overrides: &Map<String, Value>) -> bool {
    let entry = stats.get(pk).and_then(Value::as_object);
    if is_truthy(entry.and_then(|e| e.get("exhausted"))) {
        return false;
    }
    if let Some(ov) = overrides.get(pk) {
        return is_truthy(Some(ov));
    }
    !credential_auto_disabled(entry)
}

#[derive(Debug, Clone, Copy)]
pub struct LastResortRank {
    pub not_exhausted: bool,
    pub success_rate: f64,
    pub success: i64,
    pub neg_consecutive_429: i64,
    pub neg_failure: i64,
}

pub fn rank_for_last_resort(entry: Option<&Map<String, Value>>) -> LastResortRank {
    let s = as_i64_or_zero(entry.and_then(|e| e.get("success")));
    let f = as_i64_or_zero(entry.and_then(|e| e.get("failure")));
    let cons429 = as_i64_or_zero(entry.and_then(|e| e.get("consecutive_429")));
    let exhausted = is_truthy(entry.and_then(|e| e.get("exhausted")));
    let total = s + f;
    let sr = if total != 0 {
        s as f64 / total as f64
    } else {
        0.0
    };
    LastResortRank {
        not_exhausted: !exhausted,
        success_rate: sr,
        success: s,
        neg_consecutive_429: -cons429,
        neg_failure: -f,
    }
}

fn cmp_rank_with_idx(a: (LastResortRank, usize), b: (LastResortRank, usize)) -> Ordering {
    let (ra, ia) = a;
    let (rb, ib) = b;
    ra.not_exhausted
        .cmp(&rb.not_exhausted)
        .then_with(|| ra.success_rate.total_cmp(&rb.success_rate))
        .then_with(|| ra.success.cmp(&rb.success))
        .then_with(|| ra.neg_consecutive_429.cmp(&rb.neg_consecutive_429))
        .then_with(|| ra.neg_failure.cmp(&rb.neg_failure))
        .then_with(|| ia.cmp(&ib))
}

pub fn pick_last_resort(
    siblings: &[String],
    model: &str,
    stats: &Map<String, Value>,
    overrides: &Map<String, Value>,
) -> Option<String> {
    let mut best: Option<(LastResortRank, usize, &str)> = None;
    for (idx, sib) in siblings.iter().enumerate() {
        if raw_enabled(sib, stats, overrides) {
            return None;
        }
        if has_explicit_false_override(sib, overrides) {
            continue;
        }
        let entry = stats.get(sib).and_then(Value::as_object);
        if billing_stop_recorded(entry, model) {
            continue;
        }
        let rank = rank_for_last_resort(entry);
        let replace = match best {
            None => true,
            Some((best_rank, best_idx, _)) => {
                cmp_rank_with_idx((rank, idx), (best_rank, best_idx)) == Ordering::Greater
            }
        };
        if replace {
            best = Some((rank, idx, sib.as_str()));
        }
    }
    best.map(|(_, _, pk)| pk.to_string())
}

pub fn is_last_resort(
    pk: &str,
    siblings: &[String],
    model: &str,
    stats: &Map<String, Value>,
    overrides: &Map<String, Value>,
) -> bool {
    if raw_enabled(pk, stats, overrides) {
        return false;
    }
    if has_explicit_false_override(pk, overrides) {
        return false;
    }
    if !siblings.iter().any(|s| s == pk) {
        return false;
    }
    let entry = stats.get(pk).and_then(Value::as_object);
    if billing_stop_recorded(entry, model) {
        return false;
    }
    pick_last_resort(siblings, model, stats, overrides).as_deref() == Some(pk)
}

/// Evaluate `is_key_enabled`. Returns `(enabled, promoted_last_resort)`.
pub fn eval_is_key_enabled(
    pk: &str,
    model: &str,
    strict: bool,
    siblings: &[String],
    stats: &Map<String, Value>,
    overrides: &Map<String, Value>,
) -> (bool, bool) {
    let entry = stats.get(pk).and_then(Value::as_object);
    if strict && billing_stop_recorded(entry, model) {
        return (false, false);
    }
    if is_truthy(entry.and_then(|e| e.get("exhausted"))) {
        return (false, false);
    }
    if !model.is_empty() && managed_billing_stop(entry, model) {
        return (false, false);
    }
    if !model.is_empty() && !overrides.contains_key(pk) && billing_stop_recorded(entry, model) {
        return (false, false);
    }
    if raw_enabled(pk, stats, overrides) {
        return (true, false);
    }
    if has_explicit_false_override(pk, overrides) {
        return (false, false);
    }
    if is_last_resort(pk, siblings, model, stats, overrides) {
        return (true, true);
    }
    (false, false)
}

pub fn eval_is_key_refused(
    entry: Option<&Map<String, Value>>,
    override_val: Option<&Value>,
    model: &str,
    honor_override: bool,
) -> bool {
    if override_val == Some(&Value::Bool(false)) {
        return true;
    }
    if is_truthy(entry.and_then(|e| e.get("exhausted"))) {
        return true;
    }
    if honor_override
        && override_val == Some(&Value::Bool(true))
        && !managed_billing_stop(entry, model)
    {
        return false;
    }
    billing_stop_recorded(entry, model)
}

pub fn eval_probe_due(entry: Option<&Map<String, Value>>, override_val: Option<&Value>) -> bool {
    if override_val == Some(&Value::Bool(false)) {
        return false;
    }
    is_truthy(entry.and_then(|e| e.get("exhausted")))
        && is_truthy(entry.and_then(|e| e.get("probe_due")))
        && !managed_billing_stop(entry, "")
}
