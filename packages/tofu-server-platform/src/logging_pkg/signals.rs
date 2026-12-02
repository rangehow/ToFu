#![forbid(unsafe_code)]
//! Differential log digest classification and baseline refresh planner
//! (`lib/logging_pkg/log_signals.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::{
    bounded_int_val, format_python_utc_iso_ms, truncate_chars, value_or_empty_str,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const MIN_SPAN_HOURS: f64 = 1.0 / 60.0;

fn rid_patterns() -> &'static [Regex; 3] {
    static PATS: OnceLock<[Regex; 3]> = OnceLock::new();
    PATS.get_or_init(|| {
        [
            Regex::new(r"\[rid:([0-9A-Za-z._-]{1,64})\]").expect("rid pattern 1"),
            Regex::new(
                r"\[Task ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{6,12})\]",
            )
            .expect("rid pattern 2"),
            Regex::new(
                r"\[([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{8}(?:-\d+)?)\]",
            )
            .expect("rid pattern 3"),
        ]
    })
}

fn sample_rid(sample: &str) -> String {
    for pat in rid_patterns() {
        if let Some(cap) = pat.captures(sample) {
            if let Some(m) = cap.get(1) {
                return m.as_str().to_string();
            }
        }
    }
    String::new()
}

fn grep_hint(template: &str) -> String {
    let prefix = template.split('<').next().unwrap_or("").trim();
    if prefix.chars().count() >= 8 {
        truncate_chars(prefix, 60)
    } else {
        truncate_chars(template, 60)
    }
}

fn round2_ties_even(value: f64) -> f64 {
    (value * 100.0).round_ties_even() / 100.0
}

fn build_digest(payload: &Value) -> RpcResult<Value> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let now_ms = payload
        .get("now_ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing now_ms"))?;
    let window_hours = payload
        .get("window_hours")
        .and_then(Value::as_f64)
        .unwrap_or(24.0);
    let max_items = payload
        .get("max_items")
        .and_then(Value::as_i64)
        .unwrap_or(20)
        .max(0) as usize;
    let escalate_factor = payload
        .get("escalate_factor")
        .and_then(Value::as_f64)
        .unwrap_or(3.0);
    let escalate_floor_per_hour = payload
        .get("escalate_floor_per_hour")
        .and_then(Value::as_f64)
        .unwrap_or(6.0);
    let resolve_hours = payload
        .get("resolve_hours")
        .and_then(Value::as_f64)
        .unwrap_or(24.0);
    let empty_map = Map::new();
    let baseline = payload
        .get("baseline")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let baseline_ts_ms = bounded_int_val(
        payload.get("baseline_ts_ms"),
        0,
        i64::MIN as i128,
        i64::MAX as i128,
    ) as i64;
    let sample_excerpt = payload
        .get("sample_excerpt")
        .and_then(Value::as_u64)
        .unwrap_or(240) as usize;

    let window_ms = window_hours * 3_600_000.0;
    let resolve_ms = resolve_hours * 3_600_000.0;

    let mut sec_new: Vec<Value> = Vec::new();
    let mut sec_escalating: Vec<Value> = Vec::new();
    let mut sec_recurring: Vec<Value> = Vec::new();
    let mut sec_resolved: Vec<Value> = Vec::new();
    let mut total_events: i64 = 0;

    for row in items {
        let fp = value_or_empty_str(row.get("fingerprint"));
        let count = bounded_int_val(row.get("count"), 0, 0, i64::MAX as i128) as i64;
        total_events += count;
        let first_seen =
            bounded_int_val(row.get("first_seen"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
        let last_seen =
            bounded_int_val(row.get("last_seen"), 0, i64::MIN as i128, i64::MAX as i128) as i64;

        let age_hours = if first_seen != 0 {
            ((now_ms - first_seen) as f64 / 3_600_000.0).max(MIN_SPAN_HOURS)
        } else {
            MIN_SPAN_HOURS
        };
        let lifetime_rate = (count as f64) / age_hours;

        let mut recent_rate: Option<f64> = None;
        let mut count_delta: Option<i64> = None;
        if let Some(prev) = baseline.get(&fp).and_then(Value::as_object) {
            if baseline_ts_ms != 0 && now_ms > baseline_ts_ms {
                let prev_count =
                    bounded_int_val(prev.get("count"), 0, i64::MIN as i128, i64::MAX as i128)
                        as i64;
                let delta = count - prev_count;
                let hours = (now_ms - baseline_ts_ms) as f64 / 3_600_000.0;
                if delta > 0 && hours > 0.0 {
                    count_delta = Some(delta);
                    recent_rate = Some((delta as f64) / hours);
                }
            }
        }

        let sample = value_or_empty_str(row.get("sample"));
        let template = value_or_empty_str(row.get("template"));
        let entry = json!({
            "fingerprint": fp,
            "level": value_or_empty_str(row.get("level")),
            "logger": value_or_empty_str(row.get("logger")),
            "template": template,
            "count": count,
            "count_since_baseline": count_delta,
            "lifetime_rate_per_hour": round2_ties_even(lifetime_rate),
            "recent_rate_per_hour": recent_rate.map(round2_ties_even),
            "first_seen": format_python_utc_iso_ms(first_seen),
            "last_seen": format_python_utc_iso_ms(last_seen),
            "rid": sample_rid(&sample),
            "grep_hint": grep_hint(&template),
            "excerpt": truncate_chars(&sample, sample_excerpt),
        });

        if last_seen != 0 && (last_seen as f64) < (now_ms as f64) - resolve_ms {
            sec_resolved.push(entry);
        } else if first_seen != 0 && (first_seen as f64) >= (now_ms as f64) - window_ms {
            sec_new.push(entry);
        } else if recent_rate
            .is_some_and(|r| r >= escalate_floor_per_hour && r > escalate_factor * lifetime_rate)
        {
            sec_escalating.push(entry);
        } else {
            sec_recurring.push(entry);
        }
    }

    sec_new.sort_by(|a, b| {
        let ca = a.get("count").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("count").and_then(Value::as_i64).unwrap_or(0);
        cb.cmp(&ca)
    });
    sec_escalating.sort_by(|a, b| {
        let ra = a
            .get("recent_rate_per_hour")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let rb = b
            .get("recent_rate_per_hour")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        rb.total_cmp(&ra)
    });
    sec_recurring.sort_by(|a, b| {
        let ca = a.get("count").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("count").and_then(Value::as_i64).unwrap_or(0);
        cb.cmp(&ca)
    });
    sec_resolved.sort_by(|a, b| {
        let la = a.get("last_seen").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("last_seen").and_then(Value::as_str).unwrap_or("");
        lb.cmp(la)
    });

    let summary = json!({
        "new": sec_new.len(),
        "escalating": sec_escalating.len(),
        "recurring": sec_recurring.len(),
        "resolved": sec_resolved.len(),
        "unique_fingerprints": items.len(),
        "total_events": total_events,
    });
    let baseline_age_s = if baseline_ts_ms != 0 {
        Some((((now_ms - baseline_ts_ms) as f64) / 1000.0).round_ties_even() as i64)
    } else {
        None
    };

    sec_new.truncate(max_items);
    sec_escalating.truncate(max_items);
    sec_recurring.truncate(max_items);
    sec_resolved.truncate(max_items);

    Ok(json!({
        "generated_at": format_python_utc_iso_ms(now_ms),
        "window_hours": window_hours,
        "summary": summary,
        "baseline_age_s": baseline_age_s,
        "new": sec_new,
        "escalating": sec_escalating,
        "recurring_top": sec_recurring,
        "resolved": sec_resolved,
    }))
}

fn plan_baseline_refresh(payload: &Value) -> RpcResult<Value> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let now_ms = payload
        .get("now_ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing now_ms"))?;
    let interval_s = payload
        .get("interval_s")
        .and_then(Value::as_f64)
        .unwrap_or(3600.0);
    let cap = payload.get("cap").and_then(Value::as_u64).unwrap_or(5000) as usize;
    let last_ts = payload
        .get("doc")
        .and_then(Value::as_object)
        .and_then(|d| d.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("ts"))
        .map(|v| bounded_int_val(Some(v), 0, i64::MIN as i128, i64::MAX as i128) as i64)
        .unwrap_or(0);

    if last_ts != 0 && ((now_ms - last_ts) as f64) < interval_s * 1000.0 {
        return Ok(json!({ "refresh": false }));
    }

    let mut indexed: Vec<(i64, usize, &Value)> = items
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let cnt =
                bounded_int_val(row.get("count"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
            (cnt, idx, row)
        })
        .collect();
    indexed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut new_doc = Map::new();
    new_doc.insert("_meta".to_string(), json!({ "ts": now_ms }));
    for (cnt, _, row) in indexed.into_iter().take(cap) {
        let fp = value_or_empty_str(row.get("fingerprint"));
        if fp.is_empty() {
            continue;
        }
        new_doc.insert(
            fp,
            json!({
                "count": cnt.max(0),
                "ts": now_ms,
            }),
        );
    }
    let count = new_doc.len().saturating_sub(1);
    Ok(json!({
        "refresh": true,
        "doc": Value::Object(new_doc),
        "count": count,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.signals_build_digest" => build_digest(payload),
        "logging_pkg.signals_plan_baseline_refresh" => plan_baseline_refresh(payload),
        _ => Err(RpcError::value_error(format!("unknown signals op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_escalating_and_extracts_rid() {
        let now_ms: i64 = 1_800_000_000_000;
        let payload = json!({
            "now_ms": now_ms,
            "items": [{
                "fingerprint": "fp1",
                "level": "ERROR",
                "logger": "lib.x",
                "template": "[SyncDrift] STALLED conv=<hex> kind=rev",
                "sample": "[rid:abc123def] boom",
                "count": 240,
                "first_seen": now_ms - 240 * 3_600_000,
                "last_seen": now_ms,
            }],
            "baseline": {"fp1": {"count": 60, "ts": now_ms - 7_200_000}},
            "baseline_ts_ms": now_ms - 7_200_000,
        });
        let digest = build_digest(&payload).unwrap();
        assert_eq!(digest["summary"]["escalating"], 1);
        assert_eq!(digest["escalating"][0]["recent_rate_per_hour"], 90.0);
        assert_eq!(digest["escalating"][0]["rid"], "abc123def");
        assert_eq!(
            digest["escalating"][0]["grep_hint"],
            "[SyncDrift] STALLED conv="
        );
    }
}
