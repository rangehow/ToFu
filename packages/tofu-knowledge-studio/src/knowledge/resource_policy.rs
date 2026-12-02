//! Pure-Rust bounded environment parsing for `lib/knowledge/resource_policy.py`.

use crate::error::StudioResult;
use serde_json::{json, Value};

const MIB: i64 = 1024 * 1024;

/// Parse an environment integer like Python `int(raw)` (handling whitespace, signs,
/// underscores, and arbitrarily large ints clamped to `[minimum, maximum]`).
pub fn bounded_env_int(
    raw: Option<&Value>,
    default: i64,
    minimum: i64,
    maximum: i64,
) -> (i64, bool) {
    match raw {
        None | Some(Value::Null) => (default.clamp(minimum, maximum), false),
        Some(Value::Number(n)) => {
            if let Some(v) = n.as_i64() {
                (v.clamp(minimum, maximum), false)
            } else if let Some(u) = n.as_u64() {
                if u > i64::MAX as u64 {
                    (maximum, false)
                } else {
                    ((u as i64).clamp(minimum, maximum), false)
                }
            } else {
                (default, true)
            }
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return (default, true);
            }
            let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
                (true, r)
            } else if let Some(r) = trimmed.strip_prefix('+') {
                (false, r)
            } else {
                (false, trimmed)
            };
            // Validate Python-like integer literal (digits with single interior underscores).
            if rest.is_empty()
                || rest.starts_with('_')
                || rest.ends_with('_')
                || rest.contains("__")
                || !rest.bytes().all(|b| b.is_ascii_digit() || b == b'_')
            {
                return (default, true);
            }
            let digits: String = rest.chars().filter(|&c| c != '_').collect();
            let signed_str = if neg { format!("-{digits}") } else { digits };
            match signed_str.parse::<i128>() {
                Ok(v) => {
                    let clamped = v.clamp(i128::from(minimum), i128::from(maximum)) as i64;
                    (clamped, false)
                }
                Err(_) => {
                    // Valid decimal integer overflowing i128: clamp to boundary.
                    if neg {
                        (minimum, false)
                    } else {
                        (maximum, false)
                    }
                }
            }
        }
        _ => (default, true),
    }
}

/// RPC: `knowledge_bounded_env_int`
pub fn op_bounded_env_int(payload: &Value) -> StudioResult<Value> {
    let default = payload.get("default").and_then(Value::as_i64).unwrap_or(0);
    let minimum = payload.get("minimum").and_then(Value::as_i64).unwrap_or(0);
    let maximum = payload
        .get("maximum")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    let (value, invalid) = bounded_env_int(payload.get("raw"), default, minimum, maximum);
    Ok(json!({ "value": value, "invalid": invalid }))
}

/// RPC: `knowledge_resolve_visual_budget`
pub fn op_resolve_visual_budget(payload: &Value) -> StudioResult<Value> {
    let (max_asset_bytes, asset_invalid) = bounded_env_int(
        payload.get("max_asset_bytes_raw"),
        25 * MIB,
        64 * 1024,
        100 * MIB,
    );
    let (max_image_pixels, pixels_invalid) = bounded_env_int(
        payload.get("max_image_pixels_raw"),
        40_000_000,
        1_000_000,
        100_000_000,
    );
    Ok(json!({
        "max_asset_bytes": max_asset_bytes,
        "max_image_pixels": max_image_pixels,
        "asset_invalid": asset_invalid,
        "pixels_invalid": pixels_invalid,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_visual_budget_clamping() {
        let res = op_resolve_visual_budget(&json!({
            "max_asset_bytes_raw": "9999999999999",
            "max_image_pixels_raw": "999999999"
        }))
        .unwrap();
        assert_eq!(res["max_asset_bytes"], 100 * MIB);
        assert_eq!(res["max_image_pixels"], 100_000_000);
    }

    #[test]
    fn test_invalid_env_falls_back_to_default() {
        let (v, inv) = bounded_env_int(Some(&json!("not-an-int")), 42, 1, 100);
        assert_eq!(v, 42);
        assert!(inv);
    }
}
