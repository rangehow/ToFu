#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_mlock.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_bool, opt_str, opt_str_or, parse_py_float, req_str};
use serde_json::{json, Value};

const GIB: f64 = (1u64 << 30) as f64;
const UNLIMITED_SENTINEL: u64 = 1u64 << 62;

pub fn path_is_fuse(path: &str, mountinfo: &str) -> bool {
    let mut best_mp = "";
    let mut best_fstype = "";
    for line in mountinfo.lines() {
        let mut halves = line.split(" - ");
        let Some(left_str) = halves.next() else {
            continue;
        };
        let Some(right_str) = halves.next() else {
            continue;
        };
        if halves.next().is_some() {
            continue;
        }
        let left: Vec<&str> = left_str.split_whitespace().collect();
        let right: Vec<&str> = right_str.split_whitespace().collect();
        if left.len() < 5 || right.is_empty() {
            continue;
        }
        let mp = left[4];
        let fstype = right[0];
        let prefix = format!("{}/", mp.trim_end_matches('/'));
        if (path == mp || path.starts_with(&prefix)) && mp.len() >= best_mp.len() {
            best_mp = mp;
            best_fstype = fstype;
        }
    }
    best_fstype.starts_with("fuse")
}

pub fn parse_cgroup_limit(contents: &[Option<&str>]) -> Option<u64> {
    for item in contents {
        let Some(raw) = item else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed == "max" {
            return None;
        }
        let Ok(val) = trimmed.parse::<i128>() else {
            continue;
        };
        if val <= 0 || val >= UNLIMITED_SENTINEL as i128 {
            return None;
        }
        return Some(val as u64);
    }
    None
}

pub fn parse_cgroup_usage(contents: &[Option<&str>]) -> Option<u64> {
    for item in contents {
        let Some(raw) = item else {
            continue;
        };
        let trimmed = raw.trim();
        let Ok(val) = trimmed.parse::<i128>() else {
            continue;
        };
        if val < 0 {
            return None;
        }
        return Some(val as u64);
    }
    None
}

pub fn decide_mode(raw_mode: &str) -> Value {
    let mode = raw_mode.trim().to_ascii_lowercase();
    if matches!(mode.as_str(), "0" | "off" | "false" | "no") {
        return json!({
            "decided": true,
            "do_it": false,
            "reason": format!("disabled via TOFU_MLOCK={mode}"),
        });
    }
    if matches!(mode.as_str(), "1" | "on" | "true" | "yes" | "force") {
        return json!({
            "decided": true,
            "do_it": true,
            "reason": format!("forced via TOFU_MLOCK={mode}"),
        });
    }
    json!({"decided": false, "do_it": false, "reason": ""})
}

pub fn evaluate_limit(on_fuse: bool, limit_bytes: Option<u64>, min_limit_gb_raw: &str) -> Value {
    if !on_fuse {
        return json!({
            "need_usage": false,
            "do_it": false,
            "reason": "not on FUSE (no SIGBUS risk to mitigate)",
        });
    }
    let Some(limit) = limit_bytes else {
        return json!({
            "need_usage": false,
            "do_it": true,
            "reason": "on FUSE, cgroup memory unlimited",
        });
    };
    let min_gb = parse_py_float(min_limit_gb_raw).unwrap_or(8.0);
    let limit_f = limit as f64;
    if limit_f < min_gb * GIB {
        return json!({
            "need_usage": false,
            "do_it": false,
            "reason": format!(
                "on FUSE but cgroup limit {:.1}GiB < {:.1}GiB \u{2014} skipping to avoid OOM (set TOFU_MLOCK=1 to force)",
                limit_f / GIB, min_gb
            ),
        });
    }
    json!({"need_usage": true, "do_it": false, "reason": ""})
}

pub fn evaluate_usage(
    limit_bytes: u64,
    usage_bytes: Option<u64>,
    min_limit_gb_raw: &str,
    max_usage_pct_raw: &str,
) -> Value {
    let min_gb = parse_py_float(min_limit_gb_raw).unwrap_or(8.0);
    let limit_f = limit_bytes as f64;
    if let Some(usage) = usage_bytes.filter(|&u| u > 0) {
        let max_pct = parse_py_float(max_usage_pct_raw).unwrap_or(85.0);
        let usage_f = usage as f64;
        let used_pct = 100.0 * usage_f / limit_f;
        if used_pct >= max_pct {
            return json!({
                "do_it": false,
                "reason": format!(
                    "on FUSE but cgroup {:.1}% full ({:.1}/{:.1}GiB) >= {:.0}% \u{2014} skipping to avoid OOM on a contended shared cgroup (set TOFU_MLOCK=1 to force)",
                    used_pct, usage_f / GIB, limit_f / GIB, max_pct
                ),
            });
        }
        return json!({
            "do_it": true,
            "reason": format!(
                "on FUSE, cgroup limit {:.1}GiB >= {:.1}GiB and {:.1}% used < {:.0}%",
                limit_f / GIB, min_gb, used_pct, max_pct
            ),
        });
    }
    json!({
        "do_it": true,
        "reason": format!(
            "on FUSE, cgroup limit {:.1}GiB >= {:.1}GiB (usage unknown)",
            limit_f / GIB, min_gb
        ),
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.mlock.path_is_fuse" => {
            let path = req_str(payload, "path")?;
            let mountinfo = opt_str_or(payload, "mountinfo", "");
            Ok(Value::Bool(path_is_fuse(path, mountinfo)))
        }
        "server.mlock.parse_cgroup_limit" => {
            let contents: Vec<Option<&str>> = payload
                .get("contents")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(Value::as_str).collect())
                .unwrap_or_default();
            Ok(json!(parse_cgroup_limit(&contents)))
        }
        "server.mlock.parse_cgroup_usage" => {
            let contents: Vec<Option<&str>> = payload
                .get("contents")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(Value::as_str).collect())
                .unwrap_or_default();
            Ok(json!(parse_cgroup_usage(&contents)))
        }
        "server.mlock.decide_mode" => {
            let raw_mode = opt_str(payload, "raw_mode").unwrap_or("off");
            Ok(decide_mode(raw_mode))
        }
        "server.mlock.evaluate_limit" => {
            let on_fuse = opt_bool(payload, "on_fuse", false);
            let limit_bytes = payload.get("limit_bytes").and_then(Value::as_u64);
            let min_gb = opt_str(payload, "min_limit_gb_raw").unwrap_or("8");
            Ok(evaluate_limit(on_fuse, limit_bytes, min_gb))
        }
        "server.mlock.evaluate_usage" => {
            let limit_bytes = payload
                .get("limit_bytes")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'limit_bytes'"))?;
            let usage_bytes = payload.get("usage_bytes").and_then(Value::as_u64);
            let min_gb = opt_str(payload, "min_limit_gb_raw").unwrap_or("8");
            let max_pct = opt_str(payload, "max_usage_pct_raw").unwrap_or("85");
            Ok(evaluate_usage(limit_bytes, usage_bytes, min_gb, max_pct))
        }
        _ => Err(RpcError::value_error(format!("unknown mlock op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_longest_prefix_wins() {
        let info =
            "1 2 0:1 / / rw - ext4 /dev/sda1 rw\n2 1 0:2 / /mnt/data rw - fuse.beegfs src rw\n";
        assert!(!path_is_fuse("/etc/hosts", info));
        assert!(path_is_fuse("/mnt/data/app.py", info));
    }

    #[test]
    fn cgroup_headroom_gate_blocks_contended() {
        let gib = 1u64 << 30;
        let out = evaluate_usage(200 * gib, Some(199 * gib), "8", "85");
        assert_eq!(out["do_it"], false);
        assert!(out["reason"].as_str().unwrap().contains("full"));
        let ok = evaluate_usage(200 * gib, Some(20 * gib), "8", "85");
        assert_eq!(ok["do_it"], true);
    }
}
