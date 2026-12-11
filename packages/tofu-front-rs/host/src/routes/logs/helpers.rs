//! Shared timestamp, numeric rounding, identifier, and argument parsing helpers for log routes.

use super::*;

/// Mirror Python `datetime.fromtimestamp(ms / 1000, timezone.utc).isoformat()`.
pub(super) fn utc_iso_from_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let sub_ms = ms.rem_euclid(1000) as u32;
    let dt = civil_from_unix_secs(secs, sub_ms * 1000);
    format!("{}+00:00", dt.format_iso())
}

pub(super) fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn val_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

pub(super) fn project_aggregate_row(r: &Map<String, Value>) -> Option<Value> {
    let fp = r.get("fingerprint")?.as_str()?;
    let level = r.get("level")?.as_str()?;
    let logger = r.get("logger")?.as_str()?;
    let template = r.get("template")?.as_str()?;
    let sample = r.get("sample")?.as_str()?;
    let count = val_i64(r.get("count"));
    let first_seen = val_i64(r.get("first_seen"));
    let last_seen = val_i64(r.get("last_seen"));
    Some(json!({
        "fingerprint": fp,
        "level": level,
        "logger": logger,
        "template": template,
        "sample": sample,
        "count": count,
        "first_seen": first_seen,
        "last_seen": last_seen,
        "first_seen_iso": utc_iso_from_ms(first_seen),
        "last_seen_iso": utc_iso_from_ms(last_seen),
    }))
}

pub(super) fn snapshot_interval_sec() -> f64 {
    std::env::var("TOFU_LOG_DIGEST_SNAPSHOT_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.max(60.0))
        .unwrap_or(3600.0)
}

fn is_uuid_36(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !matches!(ch, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

fn is_lower_hex_len(s: &str, lo: usize, hi: usize) -> bool {
    s.len() >= lo && s.len() <= hi && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Mirror `packages/tofu-front-rs/host/src/routes/logs`.
pub(super) fn sample_rid(sample: &str) -> String {
    // Pattern 1: `[rid:([0-9A-Za-z._-]{1,64})]`
    let mut rest = sample;
    while let Some(pos) = rest.find("[rid:") {
        let after = &rest[pos + 5..];
        if let Some(end) = after.find(']') {
            let cand = &after[..end];
            if !cand.is_empty()
                && cand.len() <= 64
                && cand
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return cand.to_owned();
            }
        }
        rest = &rest[pos + 5..];
    }
    // Pattern 2: `[Task (<uuid>|[0-9a-f]{6,12})]`
    rest = sample;
    while let Some(pos) = rest.find("[Task ") {
        let after = &rest[pos + 6..];
        if let Some(end) = after.find(']') {
            let cand = &after[..end];
            if is_uuid_36(cand) || is_lower_hex_len(cand, 6, 12) {
                return cand.to_owned();
            }
        }
        rest = &rest[pos + 6..];
    }
    // Pattern 3: `[(<uuid>|[0-9a-f]{8}(?:-\d+)?)]`
    rest = sample;
    while let Some(pos) = rest.find('[') {
        let after = &rest[pos + 1..];
        if let Some(end) = after.find(']') {
            let cand = &after[..end];
            if is_uuid_36(cand) {
                return cand.to_owned();
            }
            if let Some((head, tail)) = cand.split_once('-') {
                if is_lower_hex_len(head, 8, 8)
                    && !tail.is_empty()
                    && tail.bytes().all(|b| b.is_ascii_digit())
                {
                    return cand.to_owned();
                }
            } else if is_lower_hex_len(cand, 8, 8) {
                return cand.to_owned();
            }
        }
        rest = &rest[pos + 1..];
    }
    String::new()
}

pub(super) fn grep_hint(template: &str) -> String {
    let prefix = template.split('<').next().unwrap_or("").trim();
    if prefix.chars().count() >= 8 {
        prefix.chars().take(60).collect()
    } else {
        template.chars().take(60).collect()
    }
}

pub(super) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub(super) fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

pub(super) fn split_root(raw_path: &str) -> (String, String) {
    if raw_path.is_empty() || raw_path.starts_with('/') || raw_path.starts_with('~') {
        return (String::new(), raw_path.to_owned());
    }
    let Some(ci) = raw_path.find(':') else {
        return (String::new(), raw_path.to_owned());
    };
    if ci == 0 || ci >= 40 {
        return (String::new(), raw_path.to_owned());
    }
    if let Some(si) = raw_path.find('/') {
        if si < ci {
            return (String::new(), raw_path.to_owned());
        }
    }
    let rest = &raw_path[ci + 1..];
    let rel = if rest.is_empty() { "." } else { rest };
    (raw_path[..ci].to_owned(), rel.to_owned())
}

pub(super) fn coerce_args(raw: Option<&Value>) -> Option<Map<String, Value>> {
    match raw? {
        Value::Object(m) => Some(m.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned()),
        _ => None,
    }
}

pub(super) fn py_round_half_to_even(v: f64) -> i64 {
    let floor = v.floor();
    let frac = v - floor;
    if (frac - 0.5).abs() < 1e-12 {
        let f = floor as i64;
        if f % 2 == 0 {
            f
        } else {
            f + 1
        }
    } else {
        v.round() as i64
    }
}

pub(super) fn utc_iso_from_f64(secs: f64) -> String {
    let whole = secs.floor() as i64;
    let micros = ((secs - secs.floor()) * 1_000_000.0).round() as u32;
    let (s, us) = if micros >= 1_000_000 {
        (whole + 1, 0)
    } else {
        (whole, micros)
    };
    format!("{}+00:00", civil_from_unix_secs(s, us).format_iso())
}
