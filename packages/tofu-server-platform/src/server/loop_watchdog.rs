#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_loop_watchdog.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_f64, opt_i64, opt_str_or, parse_py_float};
use serde_json::{json, Value};

pub fn parse_float_setting(key: &str, raw: &str, default: f64) -> Value {
    if raw.is_empty() {
        return json!({"value": default, "debug_log": null});
    }
    match parse_py_float(raw) {
        Ok(v) if v.is_finite() => json!({"value": v, "debug_log": null}),
        Ok(v) => json!({"value": v, "debug_log": null}),
        Err(err) => json!({
            "value": default,
            "debug_log": format!("[Server] bad {key}, using {default:.1}: {err}"),
        }),
    }
}

pub fn plan_config(host: &str, stall_raw: &str, heartbeat_raw: &str) -> Value {
    let mut debug_logs: Vec<String> = Vec::new();
    let stall_res = parse_float_setting("TOFU_LOOP_STALL_SECS", stall_raw, 5.0);
    let threshold = stall_res["value"].as_f64().unwrap_or(5.0);
    if let Some(msg) = stall_res["debug_log"].as_str() {
        debug_logs.push(msg.to_string());
    }
    let hb_res = parse_float_setting("TOFU_LOOP_HEARTBEAT_SECS", heartbeat_raw, 1.0);
    let mut bump_interval = hb_res["value"].as_f64().unwrap_or(1.0);
    if let Some(msg) = hb_res["debug_log"].as_str() {
        debug_logs.push(msg.to_string());
    }
    if bump_interval <= 0.0 {
        bump_interval = 1.0;
    }
    let enabled = threshold > 0.0;
    let poll_interval = 0.5_f64.max(bump_interval.min(threshold / 2.0));
    let listen_probe_host = if matches!(host, "0.0.0.0" | "::" | "") {
        "127.0.0.1"
    } else {
        host
    };
    let status_log = if enabled {
        format!(
            "[Server] Loop-stall watchdog armed (threshold={threshold:.1}s, heartbeat={bump_interval:.1}s, retained Python frames; GIL-held native stalls require the external manager)"
        )
    } else {
        "[Server] Loop-stall watchdog disabled (TOFU_LOOP_STALL_SECS=0)".to_string()
    };
    json!({
        "threshold": threshold,
        "bump_interval": bump_interval,
        "enabled": enabled,
        "poll_interval": poll_interval,
        "listen_probe_host": listen_probe_host,
        "debug_logs": debug_logs,
        "status_log": status_log,
    })
}

pub fn format_stall_dump(pid: i64, age: f64, timestamp_str: &str, snapshot: &str) -> Value {
    let reset_header = format!("=== latest loop-stall dump pid={pid} ===\n");
    let effective_snapshot = if snapshot.is_empty() {
        "<unavailable>\n"
    } else {
        snapshot
    };
    let body = format!(
        "\n=== LOOP STALL pid={pid} age={age:.1}s at {timestamp_str} ===\n=== LOOP THREAD stack (bounded, survives dump budget) ===\n{effective_snapshot}"
    );
    json!({
        "reset_header": reset_header,
        "body": body,
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.loop_watchdog.parse_float_setting" => Ok(parse_float_setting(
            opt_str_or(payload, "key", ""),
            opt_str_or(payload, "raw", ""),
            opt_f64(payload, "default").unwrap_or(0.0),
        )),
        "server.loop_watchdog.plan_config" => Ok(plan_config(
            opt_str_or(payload, "host", ""),
            opt_str_or(payload, "stall_raw", ""),
            opt_str_or(payload, "heartbeat_raw", ""),
        )),
        "server.loop_watchdog.compute_loop_lag" => {
            let tick_now = opt_f64(payload, "tick_now").unwrap_or(0.0);
            let previous_tick = opt_f64(payload, "previous_tick").unwrap_or(0.0);
            let bump_interval = opt_f64(payload, "bump_interval").unwrap_or(1.0);
            Ok(json!((tick_now - previous_tick - bump_interval).max(0.0)))
        }
        "server.loop_watchdog.reconstruct_heartbeat_ts" => {
            let wall_now = opt_f64(payload, "wall_now").unwrap_or(0.0);
            let mono_now = opt_f64(payload, "mono_now").unwrap_or(0.0);
            let sample_mono = opt_f64(payload, "sample_mono").unwrap_or(0.0);
            Ok(json!(wall_now - (mono_now - sample_mono).max(0.0)))
        }
        "server.loop_watchdog.format_stall_dump" => Ok(format_stall_dump(
            opt_i64(payload, "pid").unwrap_or(0),
            opt_f64(payload, "age").unwrap_or(0.0),
            opt_str_or(payload, "timestamp_str", ""),
            opt_str_or(payload, "snapshot", ""),
        )),
        _ => Err(RpcError::value_error(format!(
            "unknown loop_watchdog op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_plans_disabled_and_probe_host() {
        let cfg = plan_config("0.0.0.0", "0", "");
        assert_eq!(cfg["enabled"], false);
        assert_eq!(cfg["listen_probe_host"], "127.0.0.1");
        let armed = plan_config("10.0.0.2", "6", "0.5");
        assert_eq!(armed["enabled"], true);
        assert_eq!(armed["poll_interval"], 0.5);
        assert_eq!(armed["listen_probe_host"], "10.0.0.2");
    }
}
