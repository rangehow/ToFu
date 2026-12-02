#![forbid(unsafe_code)]
//! Pure-Rust loopback port-range, somaxconn, retry eligibility, and deadline budget helpers.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

const DEFAULT_EPHEMERAL_LOW: u16 = 32768;
const DEFAULT_EPHEMERAL_HIGH: u16 = 65535;
const RECOVERY_SAMPLE_BUDGET: usize = 128;
const SOMAXCONN_MAX: i64 = 2_147_483_647;

pub fn op_parse_ephemeral_port_range(payload: &Value) -> RpcResult<Value> {
    let parsed = payload
        .get("text")
        .and_then(Value::as_str)
        .and_then(|text| {
            let mut parts = text.split_whitespace();
            let low: u16 = parts.next()?.parse().ok()?;
            let high: u16 = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            if (1024..=high).contains(&low) {
                Some((low, high))
            } else {
                None
            }
        });
    let (low, high) = parsed.unwrap_or((DEFAULT_EPHEMERAL_LOW, DEFAULT_EPHEMERAL_HIGH));
    Ok(json!({
        "low": low,
        "high": high,
        "ranges": [[1024u32, u32::from(low)], [u32::from(high) + 1, 65536u32]],
        "sample_budget": RECOVERY_SAMPLE_BUDGET,
    }))
}

pub fn op_parse_somaxconn(payload: &Value) -> RpcResult<Value> {
    let fallback = payload
        .get("fallback")
        .and_then(Value::as_i64)
        .unwrap_or(128)
        .max(1);
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("");
    if platform != "linux" {
        return Ok(json!({ "capacity": fallback }));
    }
    let observed = payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&v| (1..=SOMAXCONN_MAX).contains(&v));
    Ok(json!({ "capacity": observed.unwrap_or(fallback) }))
}

pub fn op_loopback_retry_eligible(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing mode"))?;
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("");
    let err_no = payload.get("errno").and_then(Value::as_i64);
    let alloc_errnos: Vec<i64> = payload
        .get("alloc_errnos")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let is_alloc_err = err_no.is_some_and(|e| alloc_errnos.contains(&e));
    let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
    let scheme = payload.get("scheme").and_then(Value::as_str).unwrap_or("");
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let has_source = payload
        .get("has_source_address")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_creds = payload
        .get("has_credentials")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let eligible = match mode {
        "connect" => is_alloc_err && host == "127.0.0.1" && !has_source && platform == "linux",
        "urlopen_direct" => {
            method != "GET"
                && method != "HEAD"
                && host == "127.0.0.1"
                && (scheme == "http" || scheme == "https")
                && !has_creds
        }
        "urlopen_retry" => {
            is_alloc_err
                && host == "127.0.0.1"
                && (scheme == "http" || scheme == "https")
                && !has_creds
                && platform == "linux"
        }
        "local_connect" => is_alloc_err && platform == "linux",
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown loopback mode: {mode}"
            )))
        }
    };

    Ok(json!({
        "eligible": eligible,
        "recovery_source_host": "127.0.0.2",
    }))
}

pub fn op_loopback_remaining_timeout(payload: &Value) -> RpcResult<Value> {
    let Some(timeout_val) = payload.get("timeout") else {
        return Ok(json!({ "remaining": null }));
    };
    if timeout_val.is_null() {
        return Ok(json!({ "remaining": null }));
    }
    let timeout = timeout_val
        .as_f64()
        .ok_or_else(|| RpcError::value_error("timeout must be a number or null"))?;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value_error("elapsed must be a number"))?;
    let remaining = timeout - elapsed;
    if remaining <= 0.0 {
        return Err(RpcError::custom(
            "TimeoutError",
            "loopback connection deadline expired",
        ));
    }
    Ok(json!({ "remaining": remaining }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_port_range_parses_and_falls_back() {
        let valid = op_parse_ephemeral_port_range(&json!({ "text": "32768\t60999\n" })).unwrap();
        assert_eq!(valid["low"], 32768);
        assert_eq!(valid["high"], 60999);
        assert_eq!(valid["ranges"], json!([[1024, 32768], [61000, 65536]]));

        let fallback = op_parse_ephemeral_port_range(&json!({ "text": "100 200" })).unwrap();
        assert_eq!(fallback["low"], 32768);
        assert_eq!(fallback["high"], 65535);
    }

    #[test]
    fn somaxconn_validates_platform_and_bounds() {
        assert_eq!(
            op_parse_somaxconn(&json!({ "text": "4096\n", "fallback": 128, "platform": "linux" }))
                .unwrap()["capacity"],
            4096
        );
        assert_eq!(
            op_parse_somaxconn(&json!({ "text": "0", "fallback": 128, "platform": "linux" }))
                .unwrap()["capacity"],
            128
        );
        assert_eq!(
            op_parse_somaxconn(
                &json!({ "text": "99999999999999", "fallback": 128, "platform": "linux" })
            )
            .unwrap()["capacity"],
            128
        );
        assert_eq!(
            op_parse_somaxconn(&json!({ "text": "4096", "fallback": 128, "platform": "darwin" }))
                .unwrap()["capacity"],
            128
        );
    }

    #[test]
    fn retry_eligibility_and_timeout_budget() {
        let ok = op_loopback_retry_eligible(&json!({
            "mode": "connect",
            "platform": "linux",
            "errno": 99,
            "alloc_errnos": [98, 99],
            "host": "127.0.0.1",
            "has_source_address": false,
        }))
        .unwrap();
        assert_eq!(ok["eligible"], true);

        let denied = op_loopback_retry_eligible(&json!({
            "mode": "connect",
            "platform": "linux",
            "errno": 99,
            "alloc_errnos": [98, 99],
            "host": "example.com",
            "has_source_address": false,
        }))
        .unwrap();
        assert_eq!(denied["eligible"], false);

        let rem =
            op_loopback_remaining_timeout(&json!({ "timeout": 2.0, "elapsed": 0.25 })).unwrap();
        assert_eq!(rem["remaining"], 1.75);

        let expired =
            op_loopback_remaining_timeout(&json!({ "timeout": 1.0, "elapsed": 2.0 })).unwrap_err();
        assert_eq!(expired.error_type, "TimeoutError");
    }
}
