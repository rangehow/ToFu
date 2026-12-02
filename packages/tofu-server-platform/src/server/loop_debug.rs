#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_loop_debug.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_f64, opt_i64, opt_str_or, parse_py_float};
use serde_json::{json, Value};

pub fn parse_config(guard_raw: &str, threshold_raw: &str) -> Value {
    let enabled_flag = matches!(
        guard_raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    );
    let (threshold, debug_log) = if threshold_raw.is_empty() {
        (1.0, None)
    } else {
        match parse_py_float(threshold_raw) {
            Ok(v) if v.is_finite() => (v, None),
            Ok(v) => (v, None),
            Err(err) => (
                1.0,
                Some(format!(
                    "[Server] bad TOFU_LOOP_SLOW_CALLBACK_SECS, using 1.0: {err}"
                )),
            ),
        }
    };
    let active = enabled_flag && threshold > 0.0;
    let info_log = if active {
        format!(
            "[Server] Loop blocking-guard armed (slow_callback_duration={threshold:.1}s, rate-limited) \u{2014} a single on-loop step over this logs \"Executing \u{2026} took N seconds\". DIAGNOSTIC MODE (debug loop)."
        )
    } else {
        "[Server] Loop blocking-guard OFF (default) \u{2014} cheap LoopWatch 5s net remains active. Set TOFU_LOOP_DEBUG_GUARD=1 to enable sub-stall detection."
            .to_string()
    };
    json!({
        "enabled": active,
        "threshold": threshold,
        "debug_log": debug_log,
        "info_log": info_log,
    })
}

pub fn rate_limit_step(
    now: f64,
    mut window_started: f64,
    mut count: i64,
    mut suppressed: i64,
    burst: i64,
    window: f64,
) -> Value {
    let mut suppressed_suffix: Option<String> = None;
    if now - window_started >= window {
        if suppressed > 0 {
            suppressed_suffix = Some(format!(
                " [+{suppressed} more slow-callback warnings suppressed in the last {window:.0}s]"
            ));
        }
        window_started = now;
        count = 0;
        suppressed = 0;
    }
    let allow = if count < burst {
        count += 1;
        true
    } else {
        suppressed += 1;
        false
    };
    json!({
        "allow": allow,
        "window_started": window_started,
        "count": count,
        "suppressed": suppressed,
        "suppressed_suffix": suppressed_suffix,
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.loop_debug.parse_config" => Ok(parse_config(
            opt_str_or(payload, "guard_raw", ""),
            opt_str_or(payload, "threshold_raw", ""),
        )),
        "server.loop_debug.rate_limit_step" => Ok(rate_limit_step(
            opt_f64(payload, "now").unwrap_or(0.0),
            opt_f64(payload, "window_started").unwrap_or(0.0),
            opt_i64(payload, "count").unwrap_or(0),
            opt_i64(payload, "suppressed").unwrap_or(0),
            opt_i64(payload, "burst").unwrap_or(20).max(1),
            opt_f64(payload, "window").unwrap_or(10.0).max(0.1),
        )),
        _ => Err(RpcError::value_error(format!(
            "unknown loop_debug op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_suppresses_and_summarizes() {
        let s1 = rate_limit_step(1.0, 0.0, 0, 0, 2, 10.0);
        assert_eq!(s1["allow"], true);
        let s2 = rate_limit_step(2.0, s1["window_started"].as_f64().unwrap(), 1, 0, 2, 10.0);
        assert_eq!(s2["allow"], true);
        let s3 = rate_limit_step(3.0, s2["window_started"].as_f64().unwrap(), 2, 0, 2, 10.0);
        assert_eq!(s3["allow"], false);
        assert_eq!(s3["suppressed"], 1);
        let s4 = rate_limit_step(12.0, s3["window_started"].as_f64().unwrap(), 2, 1, 2, 10.0);
        assert_eq!(s4["allow"], true);
        assert_eq!(
            s4["suppressed_suffix"],
            " [+1 more slow-callback warnings suppressed in the last 10s]"
        );
    }
}
