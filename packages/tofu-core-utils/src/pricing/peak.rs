//! Peak/off-peak price schedule evaluation.
//!
//! Evaluates a pricing row's optional `peak` schedule against a UTC unix
//! timestamp. Malformed blocks degrade to `1.0` with a structured warning
//! message (never panicking or raising on the request hot path).

use std::collections::HashSet;

use chrono::{DateTime, Datelike};
use serde_json::{json, Map, Value};

use super::{py_float, py_int, py_truthy};

#[derive(Debug, Clone, PartialEq)]
pub struct PeakOutcome {
    pub multiplier: f64,
    pub warning: Option<String>,
}

impl PeakOutcome {
    pub fn inert() -> Self {
        Self {
            multiplier: 1.0,
            warning: None,
        }
    }

    fn applied(multiplier: f64) -> Self {
        Self {
            multiplier,
            warning: None,
        }
    }

    fn warned(msg: impl Into<String>) -> Self {
        Self {
            multiplier: 1.0,
            warning: Some(msg.into()),
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "multiplier": self.multiplier,
            "warning": self.warning,
        })
    }
}

fn finite_float(val: &Value, label: &str) -> Result<f64, String> {
    let f = py_float(val)?;
    if !f.is_finite() {
        return Err(format!("{label} is not finite"));
    }
    Ok(f)
}

fn eval_peak_object(peak: &Map<String, Value>, at: f64) -> PeakOutcome {
    if !at.is_finite() {
        return PeakOutcome::warned("timestamp is not finite");
    }
    let Some(effective_raw) = peak.get("effective_from") else {
        return PeakOutcome::inert();
    };
    if !py_truthy(effective_raw) {
        return PeakOutcome::inert();
    }
    let effective_from = match finite_float(effective_raw, "effective_from") {
        Ok(v) => v,
        Err(e) => return PeakOutcome::warned(e),
    };
    if at < effective_from {
        return PeakOutcome::inert();
    }

    let tz_offset = match peak.get("tz_offset") {
        Some(v) if py_truthy(v) => match finite_float(v, "tz_offset") {
            Ok(f) => f,
            Err(e) => return PeakOutcome::warned(e),
        },
        _ => 0.0,
    };

    let local = at + tz_offset * 3600.0;
    if !local.is_finite() {
        return PeakOutcome::warned("local timestamp is not finite");
    }

    if let Some(weekdays_val) = peak.get("weekdays").filter(|v| !v.is_null()) {
        let allowed = parse_allowed_weekdays(weekdays_val);
        let Some(weekday) = utc_weekday(local) else {
            return PeakOutcome::warned("timestamp out of range");
        };
        if !allowed.contains(&weekday) {
            return PeakOutcome::inert();
        }
    }

    let local_hour = local.rem_euclid(86_400.0) / 3600.0;
    let windows = match peak.get("windows") {
        None | Some(Value::Null) => return PeakOutcome::inert(),
        Some(v) if !py_truthy(v) => return PeakOutcome::inert(),
        Some(Value::Array(arr)) => arr,
        Some(_) => return PeakOutcome::warned("windows must be an array"),
    };

    for entry in windows {
        let Some(pair) = entry.as_array() else {
            return PeakOutcome::warned("peak window must be a 2-element sequence");
        };
        if pair.len() != 2 {
            return PeakOutcome::warned("peak window must have exactly 2 elements");
        }
        let start = match finite_float(&pair[0], "window start") {
            Ok(v) => v,
            Err(e) => return PeakOutcome::warned(e),
        };
        let end = match finite_float(&pair[1], "window end") {
            Ok(v) => v,
            Err(e) => return PeakOutcome::warned(e),
        };
        if (start..end).contains(&local_hour) {
            let mul = match peak.get("mul") {
                Some(v) if py_truthy(v) => match finite_float(v, "mul") {
                    Ok(f) => f,
                    Err(e) => return PeakOutcome::warned(e),
                },
                _ => 1.0,
            };
            return PeakOutcome::applied(mul);
        }
    }

    PeakOutcome::inert()
}

fn parse_allowed_weekdays(val: &Value) -> HashSet<i64> {
    let Some(arr) = val.as_array() else {
        return HashSet::new();
    };
    let mut allowed = HashSet::with_capacity(arr.len());
    for item in arr {
        match py_int(item) {
            Ok(day) => {
                allowed.insert(day);
            }
            Err(_) => return HashSet::new(),
        }
    }
    allowed
}

fn utc_weekday(ts: f64) -> Option<i64> {
    if !ts.is_finite() {
        return None;
    }
    let micros = (ts * 1_000_000.0).round();
    if !micros.is_finite()
        || micros < (i64::MIN as f64) * 1_000_000.0
        || micros > (i64::MAX as f64) * 1_000_000.0
    {
        return None;
    }
    let micros_i = micros as i128;
    let secs = i64::try_from(micros_i.div_euclid(1_000_000)).ok()?;
    let nanos = (micros_i.rem_euclid(1_000_000) * 1_000) as u32;
    let dt = DateTime::from_timestamp(secs, nanos)?;
    Some(i64::from(dt.weekday().num_days_from_monday()))
}

fn resolve_at(at: Option<&Value>) -> Result<f64, String> {
    match at {
        None | Some(Value::Null) => Ok(chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| "timestamp is not finite".to_owned()),
        Some(_) => Err("'<': unsupported operand type for timestamp".to_owned()),
    }
}

/// Evaluate peak multiplier from a pricing row object and optional UTC timestamp value.
pub fn evaluate_peak_from_row(row: &Map<String, Value>, at: Option<&Value>) -> PeakOutcome {
    let Some(peak) = row.get("peak").and_then(Value::as_object) else {
        return PeakOutcome::inert();
    };
    evaluate_peak_block(peak, at)
}

/// Evaluate peak multiplier directly from a `peak` object and optional UTC timestamp value.
pub fn evaluate_peak_block(peak: &Map<String, Value>, at: Option<&Value>) -> PeakOutcome {
    let Some(effective_raw) = peak.get("effective_from") else {
        return PeakOutcome::inert();
    };
    if !py_truthy(effective_raw) {
        return PeakOutcome::inert();
    }
    let now = match resolve_at(at) {
        Ok(ts) => ts,
        Err(e) => return PeakOutcome::warned(e),
    };
    eval_peak_object(peak, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn cst_ts(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> Value {
        let utc = chrono::Utc
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid datetime")
            .timestamp() as f64;
        json!(utc - 8.0 * 3600.0)
    }

    fn utc_ts(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> Value {
        json!(chrono::Utc
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid datetime")
            .timestamp() as f64)
    }

    #[test]
    fn peak_window_boundaries_and_weekdays() {
        let block = json!({
            "mul": 2.0,
            "windows": [[9, 12], [14, 18]],
            "tz_offset": 8,
            "effective_from": cst_ts(2026, 7, 1, 0, 0),
        });
        let peak = block.as_object().expect("obj");
        assert_eq!(
            evaluate_peak_block(peak, Some(&cst_ts(2026, 8, 3, 8, 59))).multiplier,
            1.0
        );
        assert_eq!(
            evaluate_peak_block(peak, Some(&cst_ts(2026, 8, 3, 9, 0))).multiplier,
            2.0
        );
        assert_eq!(
            evaluate_peak_block(peak, Some(&cst_ts(2026, 8, 3, 11, 59))).multiplier,
            2.0
        );
        assert_eq!(
            evaluate_peak_block(peak, Some(&cst_ts(2026, 8, 3, 12, 0))).multiplier,
            1.0
        );
        assert_eq!(
            evaluate_peak_block(peak, Some(&cst_ts(2026, 8, 3, 14, 0))).multiplier,
            2.0
        );
        assert_eq!(
            evaluate_peak_block(peak, Some(&cst_ts(2026, 8, 3, 18, 0))).multiplier,
            1.0
        );

        let v41 = json!({
            "mul": 2.0,
            "windows": [[1, 4], [6, 10]],
            "tz_offset": 0,
            "weekdays": [0, 1, 2, 3, 4],
            "effective_from": utc_ts(2026, 9, 10, 4, 0),
        });
        let v41_obj = v41.as_object().expect("obj");
        // 2026-09-11 Fri -> 2.0; 2026-09-12 Sat -> 1.0; 2026-09-14 Mon -> 2.0
        assert_eq!(
            evaluate_peak_block(v41_obj, Some(&utc_ts(2026, 9, 11, 7, 0))).multiplier,
            2.0
        );
        assert_eq!(
            evaluate_peak_block(v41_obj, Some(&utc_ts(2026, 9, 12, 7, 0))).multiplier,
            1.0
        );
        assert_eq!(
            evaluate_peak_block(v41_obj, Some(&utc_ts(2026, 9, 14, 7, 0))).multiplier,
            2.0
        );
    }

    #[test]
    fn malformed_peak_block_degrades_gracefully_with_warning() {
        let bad = json!({
            "mul": 2.0,
            "windows": [["a", "b"]],
            "tz_offset": 8,
            "effective_from": 1,
        });
        let res = evaluate_peak_block(bad.as_object().expect("obj"), Some(&json!(100.0)));
        assert_eq!(res.multiplier, 1.0);
        assert!(res.warning.is_some());
    }
}
