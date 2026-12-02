#![forbid(unsafe_code)]
//! Adaptive duplicate-log coalescing state machine, settings resolution,
//! quiet-tail drain planner, and next-deadline math (`lib/logging_pkg/log_rate_limit.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::bounded_int_str;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
struct WindowState {
    started_at: f64,
    last_seen_at: f64,
    last_emitted_at: f64,
    seen: i64,
    emitted_seen: i64,
}

#[derive(Debug, Default)]
pub struct CoalesceStateMap {
    tables: HashMap<u64, HashMap<String, WindowState>>,
}

fn parse_env_float(raw: Option<&str>, default: f64, minimum: f64, maximum: f64) -> f64 {
    let val = match raw {
        Some(text) if !text.is_empty() => text.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    };
    let clean = if val.is_nan() { default } else { val };
    clean.clamp(minimum, maximum)
}

fn coalesce_note(delta: i64, window_count: i64) -> String {
    if delta > 1 {
        format!("[coalesced {delta} identical occurrences; window_total={window_count}] ")
    } else {
        String::new()
    }
}

fn resolve_settings(payload: &Value) -> Value {
    let burst = match payload.get("burst").and_then(Value::as_i64) {
        Some(v) => v.max(1),
        None => {
            bounded_int_str(payload.get("env_burst").and_then(Value::as_str), 5, 1, 1000) as i64
        }
    };
    let window = match payload.get("window_seconds").and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v.max(1.0),
        _ => parse_env_float(
            payload.get("env_window").and_then(Value::as_str),
            300.0,
            10.0,
            86_400.0,
        ),
    };
    let heartbeat = match payload.get("heartbeat_seconds").and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v.max(0.1),
        _ => parse_env_float(
            payload.get("env_heartbeat").and_then(Value::as_str),
            60.0,
            1.0,
            3600.0,
        ),
    };
    json!({ "burst": burst, "window": window, "heartbeat": heartbeat })
}

fn observe(state_map: &mut CoalesceStateMap, payload: &Value) -> RpcResult<Value> {
    let filter_id = payload
        .get("filter_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error("missing filter_id"))?;
    let state_cap = payload
        .get("state_cap")
        .and_then(Value::as_u64)
        .unwrap_or(20_000)
        .clamp(128, 100_000) as usize;
    let fingerprint = payload
        .get("fingerprint")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing fingerprint"))?;
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let burst = payload
        .get("burst")
        .and_then(Value::as_i64)
        .unwrap_or(5)
        .max(1);
    let window_seconds = payload
        .get("window_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(300.0)
        .max(1.0);
    let heartbeat_seconds = payload
        .get("heartbeat_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(60.0)
        .max(0.1);

    let table = state_map.tables.entry(filter_id).or_default();
    let mut evicted = Vec::new();
    let mut carry: i64 = 0;

    if !table.contains_key(fingerprint) {
        if table.len() >= state_cap {
            let mut victims: Vec<(f64, String)> = table
                .iter()
                .filter(|(_, st)| st.seen == st.emitted_seen)
                .map(|(fp, st)| (st.last_seen_at, fp.clone()))
                .collect();
            victims.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let drop_count = (state_cap / 4).max(1);
            for (_, victim) in victims.into_iter().take(drop_count) {
                table.remove(&victim);
                evicted.push(victim);
            }
            if table.len() >= state_cap {
                return Ok(json!({
                    "admit": true,
                    "delta": 1,
                    "window_count": 1,
                    "note": "",
                    "clear_snapshot": false,
                    "evicted": evicted,
                }));
            }
        }
        table.insert(
            fingerprint.to_string(),
            WindowState {
                started_at: now,
                last_seen_at: now,
                last_emitted_at: now,
                seen: 0,
                emitted_seen: 0,
            },
        );
    } else if let Some(existing) = table.get(fingerprint) {
        if now - existing.started_at >= window_seconds {
            carry = (existing.seen - existing.emitted_seen).max(0);
            table.insert(
                fingerprint.to_string(),
                WindowState {
                    started_at: now,
                    last_seen_at: now,
                    last_emitted_at: now,
                    seen: 0,
                    emitted_seen: 0,
                },
            );
        }
    }

    let state = table.get_mut(fingerprint).expect("inserted window");
    state.seen += 1;
    state.last_seen_at = now;
    let is_pow2 = state.seen > 0 && (state.seen & (state.seen - 1)) == 0;
    let checkpoint =
        state.seen <= burst || is_pow2 || (now - state.last_emitted_at >= heartbeat_seconds);

    if checkpoint {
        let delta = (carry + state.seen - state.emitted_seen).max(1);
        state.emitted_seen = state.seen;
        state.last_emitted_at = now;
        let window_count = state.seen.max(delta);
        Ok(json!({
            "admit": true,
            "delta": delta,
            "window_count": window_count,
            "note": coalesce_note(delta, window_count),
            "clear_snapshot": true,
            "evicted": evicted,
        }))
    } else {
        Ok(json!({
            "admit": false,
            "delta": 0,
            "window_count": state.seen,
            "note": "",
            "clear_snapshot": false,
            "evicted": evicted,
        }))
    }
}

fn fail_open(state_map: &mut CoalesceStateMap, payload: &Value) -> RpcResult<Value> {
    let filter_id = payload
        .get("filter_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error("missing filter_id"))?;
    let fingerprint = payload
        .get("fingerprint")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing fingerprint"))?;
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);

    let Some(table) = state_map.tables.get_mut(&filter_id) else {
        return Ok(json!({
            "emit": true,
            "delta": 1,
            "window_count": 1,
            "note": "",
        }));
    };
    let Some(state) = table.get_mut(fingerprint) else {
        return Ok(json!({
            "emit": true,
            "delta": 1,
            "window_count": 1,
            "note": "",
        }));
    };
    let delta = (state.seen - state.emitted_seen).max(0);
    if delta == 0 {
        return Ok(json!({ "emit": false }));
    }
    state.emitted_seen = state.seen;
    state.last_emitted_at = now;
    let window_count = state.seen.max(delta);
    Ok(json!({
        "emit": true,
        "delta": delta,
        "window_count": window_count,
        "note": coalesce_note(delta, window_count),
    }))
}

fn parse_fp_set(payload: &Value, key: &str) -> HashSet<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn drain(state_map: &mut CoalesceStateMap, payload: &Value) -> RpcResult<Value> {
    let filter_id = payload
        .get("filter_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error("missing filter_id"))?;
    let force = payload
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let current = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let window_seconds = payload
        .get("window_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(300.0)
        .max(1.0);
    let heartbeat_seconds = payload
        .get("heartbeat_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(60.0)
        .max(0.1);
    let snapshot_fps = parse_fp_set(payload, "snapshot_fps");

    let Some(table) = state_map.tables.get_mut(&filter_id) else {
        return Ok(json!({ "due": [], "expired": [] }));
    };

    let mut due = Vec::new();
    let mut expired = Vec::new();
    for (fp, state) in table.iter_mut() {
        let delta = state.seen - state.emitted_seen;
        let is_due = force || (current - state.last_emitted_at >= heartbeat_seconds);
        if delta > 0 && is_due && snapshot_fps.contains(fp) {
            state.emitted_seen = state.seen;
            state.last_emitted_at = current;
            let window_count = state.seen.max(delta);
            due.push(json!({
                "fingerprint": fp,
                "delta": delta,
                "window_count": window_count,
                "note": coalesce_note(delta, window_count),
            }));
        }
        if state.seen == state.emitted_seen && current - state.last_seen_at >= window_seconds {
            expired.push(fp.clone());
        }
    }
    for fp in &expired {
        table.remove(fp);
    }
    if table.is_empty() {
        state_map.tables.remove(&filter_id);
    }
    Ok(json!({ "due": due, "expired": expired }))
}

fn next_delay(state_map: &CoalesceStateMap, payload: &Value) -> RpcResult<Value> {
    let filter_id = payload
        .get("filter_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error("missing filter_id"))?;
    let current = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let heartbeat = payload
        .get("heartbeat_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(60.0)
        .max(0.1);
    let snapshot_fps = parse_fp_set(payload, "snapshot_fps");

    let Some(table) = state_map.tables.get(&filter_id) else {
        return Ok(json!({ "delay": Value::Null, "has_pending": false }));
    };

    let mut min_delay: Option<f64> = None;
    let mut has_pending = false;
    for (fp, state) in table {
        if state.seen > state.emitted_seen {
            has_pending = true;
            if snapshot_fps.contains(fp) {
                let d = (heartbeat - (current - state.last_emitted_at)).max(0.0);
                min_delay = Some(match min_delay {
                    Some(prev) => prev.min(d),
                    None => d,
                });
            }
        }
    }
    Ok(json!({ "delay": min_delay, "has_pending": has_pending }))
}

pub fn dispatch(state_map: &mut CoalesceStateMap, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.rate_limit_settings" => Ok(resolve_settings(payload)),
        "logging_pkg.rate_limit_observe" => observe(state_map, payload),
        "logging_pkg.rate_limit_fail_open" => fail_open(state_map, payload),
        "logging_pkg.rate_limit_drain" => drain(state_map, payload),
        "logging_pkg.rate_limit_next_delay" => next_delay(state_map, payload),
        _ => Err(RpcError::value_error(format!(
            "unknown rate_limit op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_checkpoints_and_carries_expired_tail() {
        let mut sm = CoalesceStateMap::default();
        let mut admitted = Vec::new();
        for _ in 0..6 {
            let res = observe(
                &mut sm,
                &json!({
                    "filter_id": 1, "state_cap": 200, "fingerprint": "fp1",
                    "now": 0.0, "burst": 2, "window_seconds": 300.0, "heartbeat_seconds": 60.0,
                }),
            )
            .unwrap();
            if res["admit"].as_bool().unwrap() {
                admitted.push((
                    res["window_count"].as_i64().unwrap(),
                    res["delta"].as_i64().unwrap(),
                ));
            }
        }
        assert_eq!(admitted, vec![(1, 1), (2, 1), (4, 2)]);

        let res = observe(
            &mut sm,
            &json!({
                "filter_id": 1, "state_cap": 200, "fingerprint": "fp1",
                "now": 61.0, "burst": 2, "window_seconds": 300.0, "heartbeat_seconds": 60.0,
            }),
        )
        .unwrap();
        assert!(res["admit"].as_bool().unwrap());
        assert_eq!(res["window_count"], 7);
        assert_eq!(res["delta"], 3);
    }
}
