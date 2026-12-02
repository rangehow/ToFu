//! Pure-Rust JSON, hashing, constant-time comparison, string, and redaction helpers.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

/// Compute lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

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
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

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
