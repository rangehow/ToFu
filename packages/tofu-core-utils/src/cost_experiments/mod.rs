//! Pure-Rust `cost_experiments` domain module.
//!
//! Owns all pure business logic for `lib/cost_experiments/`:
//! - Config parsing, validation, digest-drift detection, and lifecycle sealing
//! - Immutable experiment transition checks
//! - Assignment eligibility and exposure envelopes
//! - Outcome construction, precise component cost sums, and telemetry rollups
//! - Task-result row projection and bounded pagination/sorting
//! - Row scanning, precommitted fixed-horizon cohort slicing, arm aggregation,
//!   comparison deltas, and report finalization

mod aggregate;
mod config;
mod outcome;
mod report;
mod repository;

pub use config::{normalize_config, update_config};
pub use report::CostExperimentReport;

use serde_json::{Map, Value};

use crate::error::CoreUtilsError;

pub(crate) fn bad_request(message: impl Into<String>, field: &str) -> CoreUtilsError {
    let mut err = CoreUtilsError::new("CostExperimentBadRequest", message);
    if !field.is_empty() {
        err = err.with_extra("field", Value::String(field.to_owned()));
    }
    err
}

pub(crate) fn transition_error(message: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("CostExperimentTransitionError", message)
}

pub(crate) fn storage_protocol_error(message: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("CostExperimentStorageProtocolError", message)
}

pub(crate) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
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
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub(crate) fn py_str_from_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(val) => py_str_from_value(val),
        _ => String::new(),
    }
}

pub(crate) enum ParsedInt {
    Value(i64),
    OutOfRange,
    Invalid,
}

pub(crate) fn parse_bounded_int(val: &Value) -> ParsedInt {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                ParsedInt::Value(i)
            } else if n.as_u64().is_some() {
                ParsedInt::OutOfRange
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f.fract() != 0.0 {
                    ParsedInt::Invalid
                } else if f < i64::MIN as f64 || f >= i64::MAX as f64 {
                    ParsedInt::OutOfRange
                } else {
                    ParsedInt::Value(f as i64)
                }
            } else {
                ParsedInt::Invalid
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            let digits = trimmed
                .strip_prefix('+')
                .or_else(|| trimmed.strip_prefix('-'))
                .unwrap_or(trimmed);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return ParsedInt::Invalid;
            }
            match trimmed.parse::<i64>() {
                Ok(v) => ParsedInt::Value(v),
                Err(_) => ParsedInt::OutOfRange,
            }
        }
        _ => ParsedInt::Invalid,
    }
}

pub(crate) fn py_int_trunc(val: &Value) -> Result<i64, ()> {
    match val {
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| ())
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f < i64::MIN as f64 || f >= i64::MAX as f64 {
                    Err(())
                } else {
                    Ok(f.trunc() as i64)
                }
            } else {
                Err(())
            }
        }
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| ()),
        _ => Err(()),
    }
}

pub(crate) fn py_int_or_zero_trunc(val: Option<&Value>) -> Result<i64, ()> {
    match val {
        Some(v) if py_truthy(v) => py_int_trunc(v),
        _ => Ok(0),
    }
}

pub(crate) fn safe_int(value: Option<&Value>) -> i64 {
    let Some(val) = value else {
        return 0;
    };
    match val {
        Value::Null | Value::Bool(_) => 0,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f <= 0.0 {
                    0
                } else if f >= i64::MAX as f64 {
                    i64::MAX
                } else {
                    f.trunc() as i64
                }
            } else {
                0
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                return 0;
            }
            s.trim().parse::<i64>().map(|i| i.max(0)).unwrap_or(0)
        }
        _ => 0,
    }
}

pub(crate) fn safe_number(value: Option<&Value>) -> Option<f64> {
    let val = value?;
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

pub(crate) fn optional_number(map: &Map<String, Value>, key: &str) -> Option<f64> {
    safe_number(map.get(key))
}

pub(crate) fn py_round(val: f64, places: i32) -> f64 {
    if !val.is_finite() {
        return val;
    }
    if places == 0 {
        let r = val.round_ties_even();
        return if r == 0.0 { 0.0 } else { r };
    }
    let factor = 10_f64.powi(places);
    let r = (val * factor).round_ties_even() / factor;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub(crate) fn rounded_ratio(numerator: f64, denominator: f64, places: i32) -> Option<f64> {
    if denominator <= 0.0 {
        return None;
    }
    Some(py_round(numerator / denominator, places))
}

pub(crate) fn f64_to_json(v: f64) -> Value {
    let normalized = if v == 0.0 { 0.0 } else { v };
    serde_json::Number::from_f64(normalized)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

pub(crate) fn f64_opt_to_json(v: Option<f64>) -> Value {
    v.map(f64_to_json).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests;
