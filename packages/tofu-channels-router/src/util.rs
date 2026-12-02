//! Shared pure-Rust helpers (hashing, HTML escaping, canonical JSON, time formatting).

use chrono::{DateTime, FixedOffset, Local, TimeZone, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Compute lowercase hex SHA-256 of UTF-8 text.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Compute lowercase hex SHA-256 of raw bytes.
pub fn sha256_bytes_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    hex::encode(hasher.finalize())
}

/// Python `html.escape(s, quote=True)` equivalent.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Recursively sort JSON object keys to match Python `json.dumps(..., sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
pub fn canonical_json_sorted(val: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(val, &mut out, true);
    out
}

/// Serialize JSON compactly preserving insertion order (`separators=(',', ':'), ensure_ascii=False`).
pub fn compact_json(val: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(val, &mut out, false);
    out
}

fn write_canonical_json(val: &Value, out: &mut String, sort_keys: bool) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e16 && f.is_finite() {
                    // Match Python float formatting (e.g. `0.0` stays `0.0`, not `0`).
                    let s = serde_json::to_string(n).unwrap_or_else(|_| f.to_string());
                    out.push_str(&s);
                } else {
                    let s = serde_json::to_string(n).unwrap_or_else(|_| f.to_string());
                    out.push_str(&s);
                }
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out, sort_keys);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                    out.push(':');
                    write_canonical_json(&map[k], out, true);
                }
            } else {
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                    out.push(':');
                    write_canonical_json(v, out, false);
                }
            }
            out.push('}');
        }
    }
}

/// Format epoch milliseconds as local ISO 8601 with seconds precision (`datetime.fromtimestamp(ms/1000).astimezone().isoformat(timespec='seconds')`).
pub fn local_iso_seconds(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) as u32) * 1_000_000;
    match Utc.timestamp_opt(secs, nanos).single() {
        Some(dt_utc) => {
            let dt_local: DateTime<Local> = dt_utc.with_timezone(&Local);
            dt_local.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
        }
        None => String::new(),
    }
}

/// Format epoch milliseconds as local `%m-%d %H:%M` (matching Python `datetime.fromtimestamp(ms/1000).strftime('%m-%d %H:%M')`).
pub fn local_mmdd_hhmm(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) as u32) * 1_000_000;
    match Utc.timestamp_opt(secs, nanos).single() {
        Some(dt_utc) => {
            let dt_local: DateTime<Local> = dt_utc.with_timezone(&Local);
            dt_local.format("%m-%d %H:%M").to_string()
        }
        None => "\u{2014}".to_string(),
    }
}

/// Format epoch milliseconds as UTC `%Y-%m-%d %H:%M:%S UTC`.
pub fn utc_ymdhms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) as u32) * 1_000_000;
    match Utc.timestamp_opt(secs, nanos).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        None => String::new(),
    }
}

/// Format epoch seconds (float) as UTC `%Y-%m-%d %H:%M:%S UTC`.
pub fn utc_seconds_ymdhms(seconds: f64) -> String {
    let whole = seconds.floor() as i64;
    let nanos = ((seconds - seconds.floor()) * 1e9) as u32;
    match Utc.timestamp_opt(whole, nanos.min(999_999_999)).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        None => String::new(),
    }
}

/// Format epoch milliseconds as China Standard Time (UTC+8) `%Y-%m-%d %H:%M CST`.
pub fn cst_ymdhm(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) as u32) * 1_000_000;
    let cst = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
    match Utc.timestamp_opt(secs, nanos).single() {
        Some(dt) => dt
            .with_timezone(&cst)
            .format("%Y-%m-%d %H:%M CST")
            .to_string(),
        None => String::new(),
    }
}

/// Format Python-like `:g` general float format (up to 6 significant digits, trimming trailing zeros).
pub fn fmt_py_g(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    let abs = v.abs();
    let exp = abs.log10().floor() as i32;
    if (-4..6).contains(&exp) {
        let prec = (6 - 1 - exp).max(0) as usize;
        let s = format!("{v:.prec$}");
        trim_decimal_zeros(s)
    } else {
        let s = format!("{v:.5e}");
        let (mantissa, exponent) = s.split_once('e').unwrap_or((&s, "0"));
        let mantissa = trim_decimal_zeros(mantissa.to_string());
        let exp_num: i32 = exponent.parse().unwrap_or(0);
        if exp_num < 0 {
            format!("{mantissa}e-{:02}", -exp_num)
        } else {
            format!("{mantissa}e+{exp_num:02}")
        }
    }
}

/// Format Python-like `:.3g` general float format (up to 3 significant digits).
pub fn fmt_py_3g(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    let abs = v.abs();
    let exp = abs.log10().floor() as i32;
    if (-4..3).contains(&exp) {
        let prec = (3 - 1 - exp).max(0) as usize;
        let s = format!("{v:.prec$}");
        trim_decimal_zeros(s)
    } else {
        let s = format!("{v:.2e}");
        let (mantissa, exponent) = s.split_once('e').unwrap_or((&s, "0"));
        let mantissa = trim_decimal_zeros(mantissa.to_string());
        let exp_num: i32 = exponent.parse().unwrap_or(0);
        if exp_num < 0 {
            format!("{mantissa}e-{:02}", -exp_num)
        } else {
            format!("{mantissa}e+{exp_num:02}")
        }
    }
}

fn trim_decimal_zeros(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

/// Format integer with thousands separator (`12,345`).
pub fn fmt_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Python-like `str(val or '')` coercion for JSON values.
pub fn py_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(v) => v.to_string(),
    }
}

/// Exact Python `str(val)` for JSON scalar values (0 -> "0", False -> "False", None -> "None").
pub fn py_str(val: &Value) -> String {
    match val {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Extract optional integer (rejecting booleans when `strict_bool` is true).
pub fn as_i64_strict(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

/// Extract integer coercing numeric strings / floats like Python `int(val or 0)`.
pub fn py_int_or_zero(val: Option<&Value>) -> i64 {
    match val {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Helper to read a string field from a JSON object.
pub fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Truncate a string by Unicode scalar count (matching Python `s[:max_chars]`).
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Parse an ISO-8601 datetime string (aware or naive local) into epoch milliseconds,
/// matching Python `int(datetime.fromisoformat(s.replace('Z', '+00:00')).timestamp() * 1000)`.
pub fn parse_iso_to_ms(raw: &str) -> Option<i64> {
    let normalized = raw.trim().replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%:z")
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z"))
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M%:z"))
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M%:z"))
    {
        return Some(dt.timestamp_millis());
    }
    let naive = chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M"))
        .or_else(|_| {
            chrono::NaiveDate::parse_from_str(&normalized, "%Y-%m-%d")
                .map(|d| d.and_hms_opt(0, 0, 0).expect("valid midnight"))
        })
        .ok()?;
    let local_dt = Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive).latest())?;
    Some(local_dt.timestamp_millis())
}

/// Format an ISO string as `%Y-%m-%d %H:%M` preserving its own wall-clock date/time
/// (matching Python `datetime.fromisoformat(str(value)).strftime('%Y-%m-%d %H:%M')`).
pub fn format_iso_ymd_hm(raw: &str) -> String {
    let trimmed = raw.trim();
    let normalized = trimmed.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return dt.format("%Y-%m-%d %H:%M").to_string();
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%:z")
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z"))
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M%:z"))
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M%:z"))
    {
        return dt.format("%Y-%m-%d %H:%M").to_string();
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M"))
    {
        return naive.format("%Y-%m-%d %H:%M").to_string();
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(&normalized, "%Y-%m-%d") {
        return format!("{} 00:00", d.format("%Y-%m-%d"));
    }
    raw.to_string()
}

/// Single-pass `{key}` template formatter matching Python `str.format(**kwargs)` for named placeholders.
/// Substituted values are never re-scanned, so user text containing `{other}` is preserved verbatim.
pub fn format_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(rel_end) = template[i + 1..].find('}') {
                let key = &template[i + 1..i + 1 + rel_end];
                if let Some((_, val)) = vars.iter().find(|(k, _)| *k == key) {
                    out.push_str(val);
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        let ch = template[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
