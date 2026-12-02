//! Shared helpers for the pure-Rust optimizer domain:
//! Python-exact JSON serialization (with `", "` and `": "` separators),
//! ISO-8601 / app-log timestamp parsing & comparison, `splitlines()`,
//! and Python truthiness / string coercion helpers.

use crate::error::{StudioError, StudioResult};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use serde::Serialize;
use serde_json::{Serializer, Value};
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::io;

/// A timestamp that may be timezone-aware or naive, matching Python's `datetime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedDt {
    Aware(DateTime<FixedOffset>),
    Naive(NaiveDateTime),
}

impl ParsedDt {
    /// Compare two timestamps with Python semantics: aware vs aware compares UTC
    /// instants; naive vs naive compares wall-clock values; mixed returns TypeError.
    pub fn cmp_py(self, other: Self) -> StudioResult<Ordering> {
        match (self, other) {
            (Self::Aware(a), Self::Aware(b)) => {
                Ok(a.with_timezone(&Utc).cmp(&b.with_timezone(&Utc)))
            }
            (Self::Naive(a), Self::Naive(b)) => Ok(a.cmp(&b)),
            _ => Err(StudioError::type_error(
                "can't compare offset-naive and offset-aware datetimes",
            )),
        }
    }

    /// Format identically to Python `datetime.isoformat()`.
    pub fn to_iso_string(self) -> String {
        match self {
            Self::Naive(dt) => format_naive_iso(dt),
            Self::Aware(dt) => {
                let mut base = format_naive_iso(dt.naive_local());
                let off = dt.offset().local_minus_utc();
                let sign = if off >= 0 { '+' } else { '-' };
                let abs = off.unsigned_abs();
                let oh = abs / 3600;
                let om = (abs % 3600) / 60;
                let os = abs % 60;
                if os == 0 {
                    let _ = write!(base, "{sign}{oh:02}:{om:02}");
                } else {
                    let _ = write!(base, "{sign}{oh:02}:{om:02}:{os:02}");
                }
                base
            }
        }
    }

    /// Compute `(self - other).total_seconds()` matching Python `timedelta.total_seconds()`.
    pub fn seconds_since(self, other: Self) -> StudioResult<f64> {
        let delta = match (self, other) {
            (Self::Aware(a), Self::Aware(b)) => a
                .with_timezone(&Utc)
                .signed_duration_since(b.with_timezone(&Utc)),
            (Self::Naive(a), Self::Naive(b)) => a.signed_duration_since(b),
            _ => {
                return Err(StudioError::type_error(
                    "can't subtract offset-naive and offset-aware datetimes",
                ));
            }
        };
        Ok(match delta.num_microseconds() {
            Some(us) => (us as f64) / 1_000_000.0,
            None => delta.num_seconds() as f64,
        })
    }
}

pub fn format_naive_iso(dt: NaiveDateTime) -> String {
    let micros = dt.nanosecond() / 1_000;
    if micros == 0 {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            micros,
        )
    }
}

fn parse_u32_ascii(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()
}

/// Parse an `app.log` / `error.log` prefix timestamp:
/// `^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}:\d{2})`
pub fn parse_app_log_ts(line: &str) -> Option<NaiveDateTime> {
    let bytes = line.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b' ' && bytes[10] != b'T')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_u32_ascii(&bytes[0..4])? as i32;
    let month = parse_u32_ascii(&bytes[5..7])?;
    let day = parse_u32_ascii(&bytes[8..10])?;
    let hour = parse_u32_ascii(&bytes[11..13])?;
    let minute = parse_u32_ascii(&bytes[14..16])?;
    let second = parse_u32_ascii(&bytes[17..19])?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_opt(hour, minute, second)?;
    Some(NaiveDateTime::new(date, time))
}

/// Parse an ISO-8601 datetime string (like Python `datetime.fromisoformat`, also accepting
/// trailing `Z`/`z`, fractional seconds, date-only strings, and `±HH:MM` / `±HHMM` / `±HH:MM:SS`).
pub fn parse_iso_datetime(raw: &str) -> Option<ParsedDt> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_u32_ascii(&bytes[0..4])? as i32;
    let month = parse_u32_ascii(&bytes[5..7])?;
    let day = parse_u32_ascii(&bytes[8..10])?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;

    if bytes.len() == 10 {
        let time = NaiveTime::from_hms_opt(0, 0, 0)?;
        return Some(ParsedDt::Naive(NaiveDateTime::new(date, time)));
    }
    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }

    let rest = &s[11..];
    // Split optional timezone suffix (Z, z, +, -) from time part.
    let (time_part, tz_part) = if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
        (stripped, Some("Z"))
    } else if let Some(pos) = rest.rfind(['+', '-']) {
        (&rest[..pos], Some(&rest[pos..]))
    } else {
        (rest, None)
    };

    // Parse HH:MM[:SS[.frac]]
    let (hms_part, frac_part) = match time_part.split_once(['.', ',']) {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time_part, None),
    };
    let hms_bytes = hms_part.as_bytes();
    let (hour, minute, second) = match hms_bytes.len() {
        5 if hms_bytes[2] == b':' => (
            parse_u32_ascii(&hms_bytes[0..2])?,
            parse_u32_ascii(&hms_bytes[3..5])?,
            0,
        ),
        8 if hms_bytes[2] == b':' && hms_bytes[5] == b':' => (
            parse_u32_ascii(&hms_bytes[0..2])?,
            parse_u32_ascii(&hms_bytes[3..5])?,
            parse_u32_ascii(&hms_bytes[6..8])?,
        ),
        _ => return None,
    };

    let nanos = if let Some(frac) = frac_part {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Python supports microsecond (6-digit) precision; normalize to nanoseconds.
        let mut digits = String::with_capacity(9);
        for b in frac.bytes().take(9) {
            digits.push(b as char);
        }
        while digits.len() < 9 {
            digits.push('0');
        }
        digits.parse::<u32>().ok()?
    } else {
        0
    };

    let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nanos)?;
    let naive = NaiveDateTime::new(date, time);

    let Some(tz) = tz_part else {
        return Some(ParsedDt::Naive(naive));
    };

    let offset = if tz == "Z" {
        FixedOffset::east_opt(0)?
    } else {
        let tz_bytes = tz.as_bytes();
        let sign: i32 = match *tz_bytes.first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let mag = &tz_bytes[1..];
        let (oh, om, os) = match mag.len() {
            4 => (
                parse_u32_ascii(&mag[0..2])?,
                parse_u32_ascii(&mag[2..4])?,
                0,
            ),
            5 if mag[2] == b':' => (
                parse_u32_ascii(&mag[0..2])?,
                parse_u32_ascii(&mag[3..5])?,
                0,
            ),
            8 if mag[2] == b':' && mag[5] == b':' => (
                parse_u32_ascii(&mag[0..2])?,
                parse_u32_ascii(&mag[3..5])?,
                parse_u32_ascii(&mag[6..8])?,
            ),
            _ => return None,
        };
        if oh > 23 || om > 59 || os > 59 {
            return None;
        }
        let total = sign * ((oh as i32) * 3600 + (om as i32) * 60 + (os as i32));
        FixedOffset::east_opt(total)?
    };

    let offset_delta = chrono::TimeDelta::try_seconds(i64::from(offset.local_minus_utc()))?;
    let aware = DateTime::<FixedOffset>::from_naive_utc_and_offset(naive - offset_delta, offset);
    Some(ParsedDt::Aware(aware))
}

/// Require a naive cutoff datetime from payload field `key`.
/// If the ISO string carries a timezone offset, take its local wall-clock part only
/// if naive is expected — actually for `cutoff_local` Python always sends naive or
/// aware ISO; parse naive part cleanly.
pub fn req_naive_dt(payload: &Value, key: &str) -> StudioResult<NaiveDateTime> {
    let raw = payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::value_error(format!("missing string field '{key}'")))?;
    match parse_iso_datetime(raw) {
        Some(ParsedDt::Naive(dt)) => Ok(dt),
        Some(ParsedDt::Aware(dt)) => Ok(dt.naive_local()),
        None => Err(StudioError::value_error(format!(
            "invalid ISO datetime in '{key}': {raw}"
        ))),
    }
}

/// Require a `ParsedDt` (aware or naive) from payload field `key`.
pub fn req_parsed_dt(payload: &Value, key: &str) -> StudioResult<ParsedDt> {
    let raw = payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::value_error(format!("missing string field '{key}'")))?;
    parse_iso_datetime(raw)
        .ok_or_else(|| StudioError::value_error(format!("invalid ISO datetime in '{key}': {raw}")))
}

/// Python-compatible `str.splitlines()` (splits on `\r\n`, `\n`, `\r`, drops final terminator).
pub fn py_splitlines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(text[start..i].to_string());
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(text[start..i].to_string());
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(text[start..].to_string());
    }
    lines
}

struct PyJsonFormatter;

impl serde_json::ser::Formatter for PyJsonFormatter {
    fn begin_array_value<W: io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: io::Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

/// Format a `serde_json::Value` identically to Python `json.dumps(v, ensure_ascii=False)`
/// (default separators `(", ", ": ")`, raw UTF-8, preserved key order).
pub fn py_json_dumps(value: &Value) -> String {
    let mut buf = Vec::with_capacity(64);
    let mut ser = Serializer::with_formatter(&mut buf, PyJsonFormatter);
    if value.serialize(&mut ser).is_ok() {
        String::from_utf8(buf).unwrap_or_else(|_| value.to_string())
    } else {
        value.to_string()
    }
}

/// Python truthiness test (`not bool(v)`).
pub fn is_py_falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => !b,
        Some(Value::Number(n)) => {
            n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0)
        }
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::Object(m)) => m.is_empty(),
    }
}

/// Format a JSON value the way Python `str(v)` / f-string `{v}` does.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => py_json_dumps(value),
    }
}

/// Equivalent to Python `f'{opt}'` where `None` renders as `"None"`.
pub fn py_display_opt(value: Option<&Value>) -> String {
    match value {
        Some(v) => py_str(v),
        None => "None".to_string(),
    }
}

/// Equivalent to Python `str(v or '')`.
pub fn py_str_or_empty(value: Option<&Value>) -> String {
    if is_py_falsy(value) {
        String::new()
    } else {
        py_str(value.unwrap_or(&Value::Null))
    }
}

/// Equivalent to Python `int(v)` for JSON values (numbers, bools, numeric strings).
pub fn py_to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Equivalent to Python `float(v)` for JSON values.
pub fn py_to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Extract an optional `Vec<String>` from a JSON array field.
pub fn opt_string_list(payload: &Value, key: &str) -> Option<Vec<String>> {
    let arr = payload.get(key)?.as_array()?;
    Some(arr.iter().map(py_str).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_parse_app_log_ts() {
        let dt = parse_app_log_ts("2026-06-28 01:02:03 [INFO] hello").unwrap();
        assert_eq!(format_naive_iso(dt), "2026-06-28T01:02:03");
        let dt2 = parse_app_log_ts("2026-06-28T23:59:59 trailing").unwrap();
        assert_eq!(format_naive_iso(dt2), "2026-06-28T23:59:59");
        assert!(parse_app_log_ts("no timestamp here").is_none());
        assert!(parse_app_log_ts("2026-02-30 00:00:00 invalid date").is_none());
    }

    #[test]
    fn test_parse_iso_datetime_variants() {
        let z = parse_iso_datetime("2026-06-28T00:00:00Z").unwrap();
        assert_eq!(z.to_iso_string(), "2026-06-28T00:00:00+00:00");
        let off = parse_iso_datetime("2026-06-28T08:00:00+08:00").unwrap();
        assert_eq!(z.cmp_py(off).unwrap(), Ordering::Equal);
        let naive = parse_iso_datetime("2026-06-28T01:02:03.123456").unwrap();
        assert_eq!(naive.to_iso_string(), "2026-06-28T01:02:03.123456");
        assert!(z.cmp_py(naive).is_err());
        assert!(parse_iso_datetime("garbage").is_none());
    }

    #[test]
    fn test_py_json_dumps_spaces_and_unicode() {
        let v = json!({"cold_group": "conversation", "n": [1, 2], "zh": "中文"});
        assert_eq!(
            py_json_dumps(&v),
            r#"{"cold_group": "conversation", "n": [1, 2], "zh": "中文"}"#
        );
    }

    #[test]
    fn test_py_splitlines() {
        assert_eq!(py_splitlines(""), Vec::<String>::new());
        assert_eq!(py_splitlines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(py_splitlines("a\r\nb\rc"), vec!["a", "b", "c"]);
    }
}
