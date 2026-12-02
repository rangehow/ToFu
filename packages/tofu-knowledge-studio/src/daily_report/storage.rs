//! Daily-report date validation, report normalization, provider-key redaction,
//! and payload preparation.

use crate::daily_report::todos::merge_manual_state;
use crate::error::{StudioError, StudioResult};
use crate::util::sha256_hex;
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};

/// Validate a canonical Gregorian `YYYY-MM-DD` report date (1..=9999).
pub fn validate_report_date(date_str: &str) -> StudioResult<(i32, u32, u32)> {
    let bytes = date_str.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return Err(StudioError::value_error("report date must use YYYY-MM-DD"));
    }
    let year: i32 = date_str[0..4]
        .parse()
        .map_err(|_| StudioError::value_error("report date is not a valid calendar date"))?;
    let month: u32 = date_str[5..7]
        .parse()
        .map_err(|_| StudioError::value_error("report date is not a valid calendar date"))?;
    let day: u32 = date_str[8..10]
        .parse()
        .map_err(|_| StudioError::value_error("report date is not a valid calendar date"))?;
    if year < 1 {
        return Err(StudioError::value_error(
            "report date is not a valid calendar date",
        ));
    }
    let Some(parsed) = NaiveDate::from_ymd_opt(year, month, day) else {
        return Err(StudioError::value_error(
            "report date is not a valid calendar date",
        ));
    };
    Ok((parsed.year(), parsed.month(), parsed.day()))
}

pub fn is_report_date(date_str: &str) -> bool {
    validate_report_date(date_str).is_ok()
}

/// Normalize stream/task status fields in place. Returns false if `report` is not an object.
pub fn normalize_report(report: &mut Value) -> bool {
    let Some(obj) = report.as_object_mut() else {
        return false;
    };
    if let Some(Value::Array(streams)) = obj.get_mut("streams") {
        for stream in streams.iter_mut() {
            if let Some(so) = stream.as_object_mut() {
                let valid = matches!(
                    so.get("status").and_then(Value::as_str),
                    Some("done" | "in_progress" | "blocked")
                );
                if !valid {
                    so.insert("status".into(), Value::String("in_progress".into()));
                }
            }
        }
    }
    if let Some(Value::Array(tasks)) = obj.get_mut("tasks") {
        for task in tasks.iter_mut() {
            if let Some(to) = task.as_object_mut() {
                let valid = matches!(
                    to.get("status").and_then(Value::as_str),
                    Some("done" | "incomplete")
                );
                if !valid {
                    to.insert("status".into(), Value::String("incomplete".into()));
                }
            }
        }
    }
    true
}

#[inline]
fn is_key_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Redact bare `sk-` provider key shapes matching `(?<![A-Za-z0-9_-])sk-[A-Za-z0-9_-]{16,}`
/// with a non-reversible 12-hex SHA-256 fingerprint.
pub fn redact_key_shapes_str(s: &str) -> String {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return s.to_owned();
    }
    let mut out: Option<String> = None;
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        if bytes[i] == b's'
            && bytes[i + 1] == b'k'
            && bytes[i + 2] == b'-'
            && (i == 0 || !is_key_ident_byte(bytes[i - 1]))
        {
            let mut j = i + 3;
            while j < bytes.len() && is_key_ident_byte(bytes[j]) {
                j += 1;
            }
            if j - (i + 3) >= 16 {
                let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 32));
                buf.push_str(&s[last..i]);
                let digest = sha256_hex(&bytes[i..j]);
                buf.push_str("[redacted credential: sk-key sha256:");
                buf.push_str(&digest[..12]);
                buf.push(']');
                last = j;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&s[last..]);
            buf
        }
        None => s.to_owned(),
    }
}

/// Recursively redact `sk-` key shapes across strings, arrays, and object values.
pub fn redact_key_shapes_value(val: &mut Value) {
    match val {
        Value::String(s) => {
            if s.contains("sk-") {
                *s = redact_key_shapes_str(s);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_key_shapes_value(item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                redact_key_shapes_value(item);
            }
        }
        _ => {}
    }
}

/// Prepare a daily report payload with storage-owned metadata and `sk-` redaction.
pub fn prepare_payload(
    date_str: &str,
    report_data: &Value,
    generated_at_ms: i64,
    merge_current: Option<&Value>,
    path_for_error: Option<&str>,
) -> StudioResult<Value> {
    if !report_data.is_object() {
        return Err(StudioError::type_error(
            "daily report payload must be a dict",
        ));
    }
    let mut payload = report_data.clone();
    if let Some(current) = merge_current {
        if !current.is_null() {
            if !current.is_object() {
                let p = path_for_error.unwrap_or("<unknown>");
                return Err(StudioError::json_store_read_error(format!(
                    "daily report is not a JSON object: {p}"
                )));
            }
            merge_manual_state(&mut payload, current);
        }
    }
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("date".into(), Value::String(date_str.to_owned()));
        obj.insert("generated_at".into(), Value::from(generated_at_ms));
        obj.remove("ok");
        obj.remove("error");
    }
    redact_key_shapes_value(&mut payload);
    Ok(payload)
}

// ── RPC Handlers ──────────────────────────────────────────────────────────

pub fn op_validate_report_date(payload: &Value) -> StudioResult<Value> {
    let date_str = payload
        .get("date")
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::value_error("report date must use YYYY-MM-DD"))?;
    let (year, month, day) = validate_report_date(date_str)?;
    Ok(json!({ "year": year, "month": month, "day": day }))
}

pub fn op_is_report_date(payload: &Value) -> StudioResult<Value> {
    let valid = payload
        .get("date")
        .and_then(Value::as_str)
        .is_some_and(is_report_date);
    Ok(Value::Bool(valid))
}

pub fn op_normalize_report(payload: &Value) -> StudioResult<Value> {
    let mut report = payload.get("report").cloned().unwrap_or(Value::Null);
    if !normalize_report(&mut report) {
        return Ok(Value::Null);
    }
    Ok(report)
}

pub fn op_redact_key_shapes(payload: &Value) -> StudioResult<Value> {
    let mut val = payload.get("value").cloned().unwrap_or(Value::Null);
    redact_key_shapes_value(&mut val);
    Ok(val)
}

pub fn op_prepare_payload(payload: &Value) -> StudioResult<Value> {
    let date_str = payload
        .get("date")
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::value_error("report date must use YYYY-MM-DD"))?;
    let report_data = payload.get("report_data").unwrap_or(&Value::Null);
    let generated_at = payload
        .get("generated_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let merge_current = payload.get("merge_current");
    let path_for_error = payload.get("path").and_then(Value::as_str);
    prepare_payload(
        date_str,
        report_data,
        generated_at,
        merge_current,
        path_for_error,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_report_date() {
        assert_eq!(validate_report_date("2026-08-13").unwrap(), (2026, 8, 13));
        assert!(validate_report_date("../secrets").is_err());
        assert!(validate_report_date("2026-08-13/../../secrets").is_err());
        assert!(validate_report_date("2026-8-13").is_err());
        assert!(validate_report_date("2026-02-30").is_err());
        assert!(validate_report_date("").is_err());
        assert!(validate_report_date("0000-01-01").is_err());
    }

    #[test]
    fn test_redact_key_shapes() {
        let key = format!("sk-{}", "Q7m2".repeat(8));
        let input = format!("export OPENAI_API_KEY={key}");
        let out = redact_key_shapes_str(&input);
        assert!(out.starts_with("export OPENAI_API_KEY=[redacted credential: sk-key sha256:"));
        assert!(!out.contains(&key));
        assert!(!out.contains(&key[key.len() - 4..]));

        let safe = "set sk-xxx then ask-me about task-123 and the sk-learn docs";
        assert_eq!(redact_key_shapes_str(safe), safe);

        let attached = format!("ask-{}", "Q7m2".repeat(8));
        assert_eq!(redact_key_shapes_str(&attached), attached);
    }

    #[test]
    fn test_normalize_and_prepare() {
        let mut r = json!({
            "streams": [{"id": "s1", "status": "weird"}, {"id": "s2", "status": "done"}],
            "tasks": [{"id": "t1", "status": "unknown"}, {"id": "t2", "status": "done"}]
        });
        assert!(normalize_report(&mut r));
        assert_eq!(r["streams"][0]["status"], "in_progress");
        assert_eq!(r["streams"][1]["status"], "done");
        assert_eq!(r["tasks"][0]["status"], "incomplete");
        assert_eq!(r["tasks"][1]["status"], "done");

        let prepared = prepare_payload(
            "2026-11-18",
            &json!({"ok": true, "error": "x", "streams": []}),
            123456,
            None,
            None,
        )
        .unwrap();
        assert_eq!(prepared["date"], "2026-11-18");
        assert_eq!(prepared["generated_at"], 123456);
        assert!(prepared.get("ok").is_none());
        assert!(prepared.get("error").is_none());
    }
}
