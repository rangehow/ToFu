#![forbid(unsafe_code)]
//! Shared formatting, bounding, integer-clamping, and Linux `/proc` liveness
//! helpers for `logging_pkg`.

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::Path;

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;
pub const LOG_FILE_MODE: u32 = 0o600;
pub const LOG_DIRECTORY_MODE: u32 = 0o700;
pub const MAX_SAFE_EPOCH: f64 = 253_402_300_799.0;

#[cfg(unix)]
/// Admit a regular file opened without following links to a private log sink.
pub fn secure_private_log_file(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(io::Error::other("Diagnostic target is not a regular file"));
    }
    if (info.permissions().mode() & 0o7777) != LOG_FILE_MODE {
        file.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE))?;
    }
    Ok(())
}

#[cfg(unix)]
pub const fn o_nofollow_flag() -> i32 {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o100_000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "aarch64", target_arch = "arm"))
    ))]
    {
        0o400_000
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        0x0100
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        0
    }
}

#[cfg(unix)]
pub const fn o_nonblock_flag() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0o4_000
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        0x0004
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        0
    }
}

#[cfg(unix)]
pub const fn o_directory_flag() -> i32 {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o40_000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "aarch64", target_arch = "arm"))
    ))]
    {
        0o200_000
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        0x10_0000
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        0
    }
}

/// Exact char-count port of `lib.logging_pkg.log_record_values.bound_text`.
pub fn bound_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(128);
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    if total <= limit {
        return text.to_string();
    }
    let marker_reserve = format!("\n\u{2026} <log policy omitted {total} chars> \u{2026}\n");
    let available = limit.saturating_sub(marker_reserve.chars().count()).max(32);
    let head = ((available as f64) * 0.62) as usize;
    let tail = available - head;
    let head_text: String = chars[..head].iter().collect();
    let tail_start = total.saturating_sub(tail);
    let tail_text: String = chars[tail_start..].iter().collect();
    let omitted = total.saturating_sub(head + (total - tail_start));
    format!("{head_text}\n\u{2026} <log policy omitted {omitted} chars> \u{2026}\n{tail_text}")
}

/// Truncate a string to at most `max_chars` Unicode scalar values.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

/// Exact port of `lib.logging_pkg.log_record_values.sanitize_value` over JSON values.
pub fn sanitize_json_value(
    value: &Value,
    depth: usize,
    max_depth: usize,
    max_items: usize,
    max_string_chars: usize,
) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                Value::Number(n.clone())
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Value::Number(n.clone())
                } else {
                    Value::String("<non-finite-number>".to_string())
                }
            } else {
                Value::String("<non-finite-number>".to_string())
            }
        }
        Value::String(s) => Value::String(bound_text(s, max_string_chars)),
        Value::Object(map) => {
            if depth >= max_depth {
                return Value::String("<max-depth>".to_string());
            }
            let item_limit = max_items.max(1);
            let value_length = map.len();
            let truncated = value_length > item_limit;
            let retained_limit = if truncated {
                item_limit - 1
            } else {
                item_limit
            };
            let mut out = Map::new();
            for (index, (k, v)) in map.iter().enumerate() {
                if index >= retained_limit {
                    break;
                }
                let safe_key = bound_text(k, 128);
                out.insert(
                    safe_key,
                    sanitize_json_value(v, depth + 1, max_depth, max_items, max_string_chars),
                );
            }
            if truncated {
                out.insert(
                    "<truncated>".to_string(),
                    Value::String(format!("{} more field(s)", value_length - retained_limit)),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            if depth >= max_depth {
                return Value::String("<max-depth>".to_string());
            }
            let item_limit = max_items.max(1);
            let value_length = arr.len();
            let truncated = value_length > item_limit;
            let retained_limit = if truncated {
                item_limit - 1
            } else {
                item_limit
            };
            let mut out = Vec::with_capacity(retained_limit + usize::from(truncated));
            for item in arr.iter().take(retained_limit) {
                out.push(sanitize_json_value(
                    item,
                    depth + 1,
                    max_depth,
                    max_items,
                    max_string_chars,
                ));
            }
            if truncated {
                out.push(Value::String(format!(
                    "<{} more item(s)>",
                    value_length - retained_limit
                )));
            }
            Value::Array(out)
        }
    }
}

/// Exact port of Python `datetime.fromtimestamp(epoch_secs, timezone.utc).isoformat()`.
pub fn format_python_utc_iso(epoch_secs: f64) -> String {
    if !epoch_secs.is_finite() || !(-62_135_596_800.0..=MAX_SAFE_EPOCH).contains(&epoch_secs) {
        return String::new();
    }
    let total_us = (epoch_secs * 1_000_000.0).round_ties_even() as i64;
    let secs = total_us.div_euclid(1_000_000);
    let micros = total_us.rem_euclid(1_000_000) as u32;
    format_utc_secs_micros(secs, micros)
}

/// Exact port of Python `datetime.fromtimestamp(ms / 1000, timezone.utc).isoformat()`.
pub fn format_python_utc_iso_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let rem_ms = ms.rem_euclid(1000) as u32;
    format_utc_secs_micros(secs, rem_ms * 1000)
}

fn format_utc_secs_micros(secs: i64, micros: u32) -> String {
    let Some(dt): Option<DateTime<Utc>> = Utc.timestamp_opt(secs, micros * 1000).single() else {
        return String::new();
    };
    if micros == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!("{}.{:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), micros)
    }
}

/// Exact port of `log_policy._bounded_int` for string inputs.
pub fn bounded_int_str(raw: Option<&str>, default: i128, minimum: i128, maximum: i128) -> i128 {
    let parsed = raw.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.parse::<i128>() {
            Ok(value) => Some(value),
            Err(_) => {
                let (negative, digits) = if let Some(rest) = trimmed.strip_prefix('-') {
                    (true, rest)
                } else if let Some(rest) = trimmed.strip_prefix('+') {
                    (false, rest)
                } else {
                    (false, trimmed)
                };
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    Some(if negative { i128::MIN } else { i128::MAX })
                } else {
                    None
                }
            }
        }
    });
    parsed.unwrap_or(default).clamp(minimum, maximum)
}

/// Exact port of Python `_bounded_int` for dynamic JSON values.
pub fn bounded_int_val(raw: Option<&Value>, default: i128, minimum: i128, maximum: i128) -> i128 {
    let parsed = raw.and_then(|v| match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i as i128)
            } else if let Some(u) = n.as_u64() {
                Some(u as i128)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Some(f.trunc() as i128)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            match trimmed.parse::<i128>() {
                Ok(v) => Some(v),
                Err(_) => {
                    let (neg, digits) = if let Some(rest) = trimmed.strip_prefix('-') {
                        (true, rest)
                    } else if let Some(rest) = trimmed.strip_prefix('+') {
                        (false, rest)
                    } else {
                        (false, trimmed)
                    };
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        Some(if neg { i128::MIN } else { i128::MAX })
                    } else {
                        None
                    }
                }
            }
        }
        _ => None,
    });
    parsed.unwrap_or(default).clamp(minimum, maximum)
}

/// Python-like `str(val or '')` over JSON values.
pub fn value_or_empty_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(o)) if o.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Python-like `bool(val)` over JSON values.
pub fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            !(n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0))
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Zombie-aware native Linux `/proc/<pid>/stat` liveness probe matching
/// `runtime_guards.pid_is_alive` without unsafe code.
pub fn pid_is_alive_native(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let stat_path = format!("/proc/{pid}/stat");
    match fs::read(&stat_path) {
        Ok(raw) => {
            if let Some(close_idx) = raw.iter().rposition(|&b| b == b')') {
                let tail_start = close_idx + 2;
                if tail_start <= raw.len() {
                    let tail = String::from_utf8_lossy(&raw[tail_start..]);
                    let fields: Vec<&str> = tail.split_ascii_whitespace().collect();
                    if matches!(fields.first().copied(), Some("Z") | Some("X")) {
                        let single_or_zero = fields
                            .get(17)
                            .and_then(|s| s.parse::<i64>().ok())
                            .is_some_and(|n| n <= 1);
                        return !single_or_zero;
                    }
                }
            }
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => true,
        Err(_) => Path::new(&format!("/proc/{pid}")).exists(),
    }
}

/// Map an `io::Error` kind onto a Python exception name matching `log_retention._record_error`.
pub fn io_error_class_name(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::AlreadyExists => "FileExistsError",
        io::ErrorKind::IsADirectory => "IsADirectoryError",
        io::ErrorKind::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_text_preserves_short_and_bounds_long_unicode() {
        assert_eq!(bound_text("short", 128), "short");
        let long = "界".repeat(500);
        let bounded = bound_text(&long, 200);
        assert!(bounded.chars().count() <= 200);
        assert!(bounded.contains("log policy omitted"));
    }

    #[test]
    fn format_python_utc_iso_matches_python_rules() {
        assert_eq!(
            format_python_utc_iso_ms(1_800_000_000_000),
            "2027-01-15T08:00:00+00:00"
        );
        assert_eq!(
            format_python_utc_iso_ms(1_800_000_000_123),
            "2027-01-15T08:00:00.123000+00:00"
        );
        assert_eq!(
            format_python_utc_iso(1_800_000_000.0),
            "2027-01-15T08:00:00+00:00"
        );
    }

    #[test]
    fn pid_is_alive_native_checks_self_and_bogus() {
        assert!(pid_is_alive_native(std::process::id() as i64));
        assert!(!pid_is_alive_native(0));
        assert!(!pid_is_alive_native(-1));
        assert!(!pid_is_alive_native(999_999_991));
    }
}
