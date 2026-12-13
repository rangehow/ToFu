//! Pure-Rust JSON, hashing, constant-time comparison, string, and redaction helpers.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Number, Value};

/// Compute lowercase hex SHA-256 of arbitrary bytes (shared implementation).
pub use tofu_bytes_util::sha256_hex;

/// Constant-time byte-slice comparison (timing-safe for CSRF state & digests).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Python-like `str.isprintable()` check matching Python behavior across ASCII & Unicode.
pub fn py_is_printable(s: &str) -> bool {
    for c in s.chars() {
        let cp = c as u32;
        if cp < 0x20 || cp == 0x7f || (0x80..=0x9f).contains(&cp) {
            return false;
        }
        if matches!(cp, 0x00a0 | 0x2028 | 0x2029 | 0xfeff) {
            return false;
        }
    }
    true
}

/// Exact integer extraction (rejecting bools and floats).
pub fn as_exact_i64(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    if n.is_f64() && !n.is_i64() && !n.is_u64() {
        return None;
    }
    n.as_i64()
}

/// Finite `f64` extraction from a JSON number (rejecting bools and non-finite).
pub fn as_finite_f64(v: &Value) -> Option<f64> {
    let n = v.as_number()?;
    let f = n.as_f64()?;
    f.is_finite().then_some(f)
}

/// Parse a bounded integer (`low..=high`), rejecting booleans and floats.
pub fn bounded_int(v: Option<&Value>, low: i64, high: Option<i64>) -> Option<i64> {
    let val = v.and_then(as_exact_i64)?;
    if val < low {
        return None;
    }
    if let Some(h) = high {
        if val > h {
            return None;
        }
    }
    Some(val)
}

/// Trim a string value and truncate to at most `limit` Unicode scalar values.
pub fn bounded_text(v: Option<&Value>, limit: usize) -> String {
    let Some(s) = v.and_then(Value::as_str) else {
        return String::new();
    };
    let trimmed = s.trim();
    trimmed.chars().take(limit).collect()
}

/// Python-style `str(value or "")` for scalar JSON values.
pub fn py_str_or_empty(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    match v {
        Value::Null => String::new(),
        Value::Bool(false) => String::new(),
        Value::Bool(true) => "True".to_owned(),
        Value::Number(n) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(a) if a.is_empty() => String::new(),
        Value::Object(m) if m.is_empty() => String::new(),
        other => other.to_string(),
    }
}

/// Python-style `float(value or 0.0)` with safe fallback to `0.0` for malformed/non-finite inputs.
pub fn safe_expiry_f64(v: Option<&Value>) -> f64 {
    let Some(val) = v else {
        return 0.0;
    };
    let parsed = match val {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(0.0)
            }
        }
        _ => 0.0,
    };
    if parsed.is_finite() {
        parsed
    } else {
        0.0
    }
}

/// Round a floating-point number to `dp` decimal places using IEEE-754 tie-to-even-compatible rounding.
pub fn round_dp(val: f64, dp: i32) -> f64 {
    let factor = 10_f64.powi(dp);
    (val * factor).round() / factor
}

/// Build a JSON number from a finite `f64`.
pub fn json_f64(v: f64) -> Value {
    Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// Truncate a string to at most `max_chars` characters.
pub use tofu_bytes_util::truncate_chars;

/// Redact bearer tokens, Anthropic/OpenAI API keys, JWTs, and OAuth code/refresh values from text.
pub fn redact_oauth_secrets(input: &str) -> String {
    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    static JWT_RE: OnceLock<Regex> = OnceLock::new();
    static FIELD_RE: OnceLock<Regex> = OnceLock::new();

    let bearer_re =
        BEARER_RE.get_or_init(|| Regex::new(r"(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}").unwrap());
    let key_re = KEY_RE.get_or_init(|| {
        Regex::new(r"\b(sk-ant-[A-Za-z0-9_-]{8,}|sk-[A-Za-z0-9_-]{16,}|oauth_[0-9a-f]{32})\b")
            .unwrap()
    });
    let jwt_re = JWT_RE.get_or_init(|| {
        Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}\b").unwrap()
    });
    let field_re = FIELD_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(["']?(?:access_token|refresh_token|id_token|code_verifier|api_key)["']?\s*[:=]\s*["']?)[^"',\s&}]+(["']?)"#,
        )
        .unwrap()
    });

    let step1 = bearer_re.replace_all(input, "${1}[REDACTED]");
    let step2 = key_re.replace_all(&step1, "[REDACTED]");
    let step3 = jwt_re.replace_all(&step2, "[REDACTED_JWT]");
    field_re
        .replace_all(&step3, "${1}[REDACTED]${2}")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn constant_time_eq_distinguishes_equal_length_mismatch_and_single_bit_diff() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"csrf-token-123", b"csrf-token-123"));
        assert!(!constant_time_eq(b"csrf-token-123", b"csrf-token-12"));
        assert!(!constant_time_eq(b"csrf-token-123", b"csrf-token-1234"));
        // Single-bit flip in first, middle, and final byte must fail.
        let base = [0x55u8; 32];
        for idx in [0usize, 15, 31] {
            let mut mutated = base;
            mutated[idx] ^= 0x01;
            assert!(
                !constant_time_eq(&base, &mutated),
                "single-bit flip at index {idx} must be detected"
            );
        }
    }

    #[test]
    fn strict_numeric_helpers_reject_bools_floats_and_non_finite_values() {
        // as_exact_i64 accepts exact ints, rejects bools, strings, and floats.
        assert_eq!(as_exact_i64(&json!(42)), Some(42));
        assert_eq!(as_exact_i64(&json!(-7)), Some(-7));
        assert_eq!(as_exact_i64(&json!(42.0)), None);
        assert_eq!(as_exact_i64(&json!(42.5)), None);
        assert_eq!(as_exact_i64(&json!(true)), None);
        assert_eq!(as_exact_i64(&json!("42")), None);

        // as_finite_f64 accepts finite numbers, rejects bools and strings; json_f64 turns NaN/Inf into Null.
        assert_eq!(as_finite_f64(&json!(3.25)), Some(3.25));
        assert_eq!(as_finite_f64(&json!(10)), Some(10.0));
        assert_eq!(as_finite_f64(&json!(true)), None);
        assert_eq!(as_finite_f64(&json!("3.25")), None);
        assert_eq!(json_f64(f64::NAN), Value::Null);
        assert_eq!(json_f64(f64::INFINITY), Value::Null);
        assert_eq!(json_f64(f64::NEG_INFINITY), Value::Null);
        assert_eq!(json_f64(1.5), json!(1.5));

        // bounded_int enforces low/high bounds and exact integer type.
        assert_eq!(bounded_int(Some(&json!(5)), 1, Some(10)), Some(5));
        assert_eq!(bounded_int(Some(&json!(1)), 1, Some(10)), Some(1));
        assert_eq!(bounded_int(Some(&json!(10)), 1, Some(10)), Some(10));
        assert_eq!(bounded_int(Some(&json!(0)), 1, Some(10)), None);
        assert_eq!(bounded_int(Some(&json!(11)), 1, Some(10)), None);
        assert_eq!(bounded_int(Some(&json!(5.0)), 1, Some(10)), None);
        assert_eq!(bounded_int(Some(&json!(true)), 0, Some(10)), None);
    }

    #[test]
    fn safe_expiry_f64_handles_valid_numeric_strings_and_clamps_malformed_or_non_finite() {
        assert_eq!(safe_expiry_f64(None), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!(null))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!(false))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!(true))), 1.0);
        assert_eq!(
            safe_expiry_f64(Some(&json!(1_700_000_000.5))),
            1_700_000_000.5
        );
        assert_eq!(
            safe_expiry_f64(Some(&json!(" 1700000000.25 "))),
            1_700_000_000.25
        );
        assert_eq!(safe_expiry_f64(Some(&json!("   "))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!("NaN"))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!("inf"))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!("-Infinity"))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!("garbage"))), 0.0);
        assert_eq!(safe_expiry_f64(Some(&json!([123]))), 0.0);
    }

    #[test]
    fn printable_text_str_coercion_and_secret_redaction_protect_credentials() {
        assert!(py_is_printable("Work Account 中文 123"));
        for bad in [
            "a\nb",
            "a\tb",
            "a\x7fb",
            "a\u{00a0}b",
            "a\u{2028}b",
            "\u{feff}x",
        ] {
            assert!(!py_is_printable(bad), "expected non-printable for {bad:?}");
        }

        assert_eq!(bounded_text(Some(&json!("  记记记记  ")), 2), "记记");
        assert_eq!(bounded_text(Some(&json!(123)), 10), "");
        assert_eq!(py_str_or_empty(Some(&json!(0))), "");
        assert_eq!(py_str_or_empty(Some(&json!(false))), "");
        assert_eq!(py_str_or_empty(Some(&json!(true))), "True");
        assert_eq!(py_str_or_empty(Some(&json!([]))), "");

        let raw = "Authorization: Bearer secret_token_value_12345; \
                   key=sk-ant-secretkey123456; \
                   jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.sig12345; \
                   {\"refresh_token\": \"rt_sensitive_999\"}";
        let redacted = redact_oauth_secrets(raw);
        assert!(!redacted.contains("secret_token_value_12345"));
        assert!(!redacted.contains("sk-ant-secretkey123456"));
        assert!(!redacted.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!redacted.contains("rt_sensitive_999"));
        assert!(redacted.contains("Bearer [REDACTED]"));
        assert!(redacted.contains("[REDACTED_JWT]"));
    }
}
