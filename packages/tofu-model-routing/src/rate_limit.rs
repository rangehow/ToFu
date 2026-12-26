//! Pure protocol rate-limit, `Retry-After`, and quota-reset parsers shared
//! across native engine execution (`tofu-core-rs`) and the HTTP host
//! (`tofu-front-host`).
//!
//! Zero external date/time dependencies and zero client-invented backoff caps:
//! every timestamp is extracted directly from upstream HTTP headers, structured
//! provider error envelopes, or explicit upstream reset prose.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tofu_bytes_util::civil::{
    civil_from_days, days_from_civil, days_in_month, finite_duration_ms, parse_http_date_unix_ms,
    MAX_PROTOCOL_UNIX_MS,
};
pub use tofu_bytes_util::civil::{parse_retry_after_header, utc_components_to_ms};

use crate::health::extract_provider_error_envelope;

/// One observed upstream rate-limit / quota window (e.g. Codex 5h/7d, Claude 5h/7d).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpstreamQuotaWindow {
    pub window_minutes: Option<u64>,
    pub used_percent: f64,
    pub reset_at_ms: Option<u64>,
}

/// Real upstream quota window telemetry parsed directly from provider response headers
/// (`x-codex-*`, `anthropic-ratelimit-*`, `x-ratelimit-*`). Zero client heuristics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpstreamQuotaSnapshot {
    /// Highest observed window utilization percentage (`0.0..=100.0`).
    pub max_used_percent: Option<f64>,
    /// Exact protocol reset timestamp (unix ms) when upstream explicitly reports
    /// an exhausted window (`used_percent >= 100.0` or `remaining == 0`).
    pub exhausted_reset_at_ms: Option<u64>,
    /// True when upstream explicitly signals credits/unlimited bypass.
    pub has_credits_override: bool,
    /// Primary rolling window (e.g. 5h = 300 min) when reported.
    pub primary: Option<UpstreamQuotaWindow>,
    /// Secondary rolling window (e.g. 7d = 10080 min) when reported.
    pub secondary: Option<UpstreamQuotaWindow>,
}

/// Exact protocol metadata captured from upstream HTTP/1.1 or HTTP/2 response headers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpstreamResponseMeta {
    /// Exact unix ms timestamp parsed from `Retry-After` (seconds, float seconds, or
    /// RFC-9110 IMF-fixdate) or rate-limit reset headers.
    pub retry_after_at_ms: Option<u64>,
    /// Latest `x-codex-turn-state` header echoed by ChatGPT Codex backend for stateful
    /// prompt-cache routing affinity.
    pub codex_turn_state: Option<String>,
    /// Real upstream quota telemetry when reported in response headers.
    pub quota: Option<UpstreamQuotaSnapshot>,
}

fn parse_ascii_digits_i64(s: &str) -> Option<i64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn parse_ascii_digits_u32(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// Zero-dependency RFC 3339 timestamp parser (`YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)`).
pub fn parse_rfc3339_system_time(input: &str) -> Option<SystemTime> {
    let s = input.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_ascii_digits_i64(s.get(0..4)?)?;
    let month = parse_ascii_digits_u32(s.get(5..7)?)?;
    let day = parse_ascii_digits_u32(s.get(8..10)?)?;
    let hour = parse_ascii_digits_u32(s.get(11..13)?)?;
    let minute = parse_ascii_digits_u32(s.get(14..16)?)?;
    let second = parse_ascii_digits_u32(s.get(17..19)?)?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = s.get(19..)?;
    let mut nanos: u32 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            return None;
        }
        let frac = &after_dot[..digits_len];
        let mut scale = 100_000_000u32;
        for b in frac.bytes().take(9) {
            nanos += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        rest = &after_dot[digits_len..];
    }
    let offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else if rest.len() == 6 && rest.as_bytes()[3] == b':' {
        let sign: i64 = match rest.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let off_h = parse_ascii_digits_i64(rest.get(1..3)?)?;
        let off_m = parse_ascii_digits_i64(rest.get(4..6)?)?;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(offset_secs)?;
    if secs < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::new(secs as u64, nanos))
}

/// Convert a numeric unix timestamp (ms >= 1e12, secs >= 1e9) or relative seconds
/// into a protocol-bounded unix ms timestamp without saturating to `u64::MAX`.
fn numeric_timestamp_or_delay_ms(num: f64, now_ms: u64) -> Option<u64> {
    if !num.is_finite() || num <= 0.0 {
        return None;
    }
    if num >= 1_000_000_000_000.0 {
        let ceil = num.ceil();
        return (ceil.is_finite() && ceil <= MAX_PROTOCOL_UNIX_MS as f64).then_some(ceil as u64);
    }
    if num >= 1_000_000_000.0 {
        let ms = (num * 1000.0).ceil();
        return (ms.is_finite() && ms <= MAX_PROTOCOL_UNIX_MS as f64).then_some(ms as u64);
    }
    finite_duration_ms(num * 1000.0, now_ms).map(|delta| now_ms + delta)
}

/// Parse a Go/OpenAI/Google duration string (`"1h2m3s"`, `"34s"`, `"1.5s"`, `"500ms"`)
/// into milliseconds without overflowing `u64`.
fn parse_protocol_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(secs) = s.parse::<f64>() {
        return finite_duration_ms(secs * 1000.0, 0);
    }
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    let mut total_ms: f64 = 0.0;
    let mut matched_any = false;
    while idx < bytes.len() {
        let start_num = idx;
        while idx < bytes.len() && (bytes[idx].is_ascii_digit() || bytes[idx] == b'.') {
            idx += 1;
        }
        if idx == start_num {
            return None;
        }
        let val: f64 = s[start_num..idx].parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        let start_unit = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
            idx += 1;
        }
        let unit = &s[start_unit..idx];
        let mult_ms = match unit {
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        total_ms += val * mult_ms;
        if !total_ms.is_finite() {
            return None;
        }
        matched_any = true;
    }
    if matched_any {
        finite_duration_ms(total_ms, 0)
    } else {
        None
    }
}

/// Parse an exact reset timestamp header value (RFC 3339, unix seconds/ms, or relative duration)
/// into absolute unix milliseconds.
fn parse_reset_timestamp_ms(raw: &str, now_ms: u64) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(sys) = parse_rfc3339_system_time(s) {
        return sys
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS);
    }
    if let Some(http_ms) = parse_http_date_unix_ms(s) {
        return Some(http_ms);
    }
    if let Ok(num) = s.parse::<f64>() {
        return numeric_timestamp_or_delay_ms(num, now_ms);
    }
    parse_protocol_duration_ms(s)
        .and_then(|delta| now_ms.checked_add(delta))
        .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS)
}

/// Parse unified upstream response metadata (Codex, Anthropic, OpenAI/standard headers)
/// from any `(header_name, header_value)` iterator.
pub fn parse_upstream_response_meta<'a, I>(
    headers: I,
    now_ms: u64,
) -> (Option<u64>, UpstreamResponseMeta)
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut retry_after_secs: Option<u64> = None;
    let mut meta = UpstreamResponseMeta::default();

    let mut codex_primary_used: Option<f64> = None;
    let mut codex_primary_window_mins: Option<u64> = None;
    let mut codex_primary_reset_ms: Option<u64> = None;
    let mut codex_secondary_used: Option<f64> = None;
    let mut codex_secondary_window_mins: Option<u64> = None;
    let mut codex_secondary_reset_ms: Option<u64> = None;
    let mut has_credits_override = false;

    let mut anthropic_5h_util: Option<f64> = None;
    let mut anthropic_5h_reset_ms: Option<u64> = None;
    let mut anthropic_7d_util: Option<f64> = None;
    let mut anthropic_7d_reset_ms: Option<u64> = None;
    let mut req_remaining: Option<u64> = None;
    let mut req_reset_ms: Option<u64> = None;
    let mut tok_remaining: Option<u64> = None;
    let mut tok_reset_ms: Option<u64> = None;

    let parse_pct = |v: &str| -> Option<f64> {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite() && *f >= 0.0)
    };
    let parse_bool = |v: &str| -> bool {
        matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
    };

    for (raw_name, raw_val) in headers {
        let name = raw_name.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        if val.is_empty() {
            continue;
        }
        match name.as_str() {
            "retry-after" => {
                let (secs, at_ms) = parse_retry_after_header(val, now_ms);
                if let Some(ms) = at_ms {
                    if secs.is_some() {
                        retry_after_secs = secs;
                    }
                    meta.retry_after_at_ms = Some(meta.retry_after_at_ms.map_or(ms, |p| p.max(ms)));
                }
            }
            "x-codex-turn-state" => {
                meta.codex_turn_state = Some(val.to_owned());
            }
            "x-codex-primary-used-percent" => {
                codex_primary_used = parse_pct(val);
            }
            "x-codex-primary-window-minutes" => {
                codex_primary_window_mins = val.parse::<u64>().ok().filter(|&m| m > 0);
            }
            "x-codex-primary-reset-after-seconds" => {
                if let Some(secs) = parse_pct(val) {
                    if let Some(delta_ms) = finite_duration_ms(secs * 1000.0, now_ms) {
                        codex_primary_reset_ms = Some(now_ms + delta_ms);
                    }
                }
            }
            "x-codex-primary-reset-at" => {
                if let Some(ms) = parse_reset_timestamp_ms(val, now_ms) {
                    codex_primary_reset_ms = Some(ms);
                }
            }
            "x-codex-secondary-used-percent" => {
                codex_secondary_used = parse_pct(val);
            }
            "x-codex-secondary-window-minutes" => {
                codex_secondary_window_mins = val.parse::<u64>().ok().filter(|&m| m > 0);
            }
            "x-codex-secondary-reset-after-seconds" => {
                if let Some(secs) = parse_pct(val) {
                    if let Some(delta_ms) = finite_duration_ms(secs * 1000.0, now_ms) {
                        codex_secondary_reset_ms = Some(now_ms + delta_ms);
                    }
                }
            }
            "x-codex-secondary-reset-at" => {
                if let Some(ms) = parse_reset_timestamp_ms(val, now_ms) {
                    codex_secondary_reset_ms = Some(ms);
                }
            }
            "x-codex-credits-unlimited" | "x-codex-credits-has-credits" => {
                if parse_bool(val) {
                    has_credits_override = true;
                }
            }
            "anthropic-ratelimit-unified-5h-utilization" => {
                if let Some(u) = parse_pct(val) {
                    // Anthropic unified utilization headers are always fractional ratios
                    // (0.0 = 0%, 1.0 = 100%, 1.05 = 105% overage).
                    anthropic_5h_util = Some(u * 100.0);
                }
            }
            "anthropic-ratelimit-unified-5h-reset" => {
                anthropic_5h_reset_ms = parse_reset_timestamp_ms(val, now_ms);
            }
            "anthropic-ratelimit-unified-7d-utilization" => {
                if let Some(u) = parse_pct(val) {
                    anthropic_7d_util = Some(u * 100.0);
                }
            }
            "anthropic-ratelimit-unified-7d-reset" => {
                anthropic_7d_reset_ms = parse_reset_timestamp_ms(val, now_ms);
            }
            "anthropic-ratelimit-requests-remaining" | "x-ratelimit-remaining-requests" => {
                req_remaining = val.parse::<u64>().ok();
            }
            "anthropic-ratelimit-requests-reset"
            | "x-ratelimit-reset-requests"
            | "ratelimit-reset" => {
                if let Some(ms) = parse_reset_timestamp_ms(val, now_ms) {
                    req_reset_ms = Some(req_reset_ms.map_or(ms, |p| p.max(ms)));
                }
            }
            "anthropic-ratelimit-tokens-remaining"
            | "anthropic-ratelimit-input-tokens-remaining"
            | "anthropic-ratelimit-output-tokens-remaining"
            | "x-ratelimit-remaining-tokens" => {
                if let Ok(rem) = val.parse::<u64>() {
                    tok_remaining = Some(tok_remaining.map_or(rem, |p| p.min(rem)));
                }
            }
            "anthropic-ratelimit-tokens-reset"
            | "anthropic-ratelimit-input-tokens-reset"
            | "anthropic-ratelimit-output-tokens-reset"
            | "x-ratelimit-reset-tokens" => {
                if let Some(ms) = parse_reset_timestamp_ms(val, now_ms) {
                    tok_reset_ms = Some(tok_reset_ms.map_or(ms, |p| p.max(ms)));
                }
            }
            _ => {}
        }
    }

    let mut max_used: Option<f64> = None;
    let mut exhausted_reset: Option<u64> = None;
    for (used_opt, reset_opt) in [
        (codex_primary_used, codex_primary_reset_ms),
        (codex_secondary_used, codex_secondary_reset_ms),
        (anthropic_5h_util, anthropic_5h_reset_ms),
        (anthropic_7d_util, anthropic_7d_reset_ms),
    ] {
        if let Some(used) = used_opt {
            max_used = Some(max_used.map_or(used, |prev| prev.max(used)));
            if used >= 100.0 {
                if let Some(reset_ms) = reset_opt {
                    exhausted_reset = Some(exhausted_reset.map_or(reset_ms, |p| p.max(reset_ms)));
                }
            }
        }
    }
    // Transient per-minute RPM/TPM headers (`x-ratelimit-remaining-requests: 0`
    // or `x-ratelimit-remaining-tokens: 0`) reflect short burst pacing, NOT
    // durable rolling-plan quota exhaustion: keep their reset times for burst
    // `retry_after_at_ms` without falsely marking the credential `QuotaExhausted`
    // on HTTP 200 responses.
    let mut burst_reset_ms: Option<u64> = None;
    if req_remaining == Some(0) {
        if let Some(reset_ms) = req_reset_ms {
            burst_reset_ms = Some(burst_reset_ms.map_or(reset_ms, |p| p.max(reset_ms)));
        }
    }
    if tok_remaining == Some(0) {
        if let Some(reset_ms) = tok_reset_ms {
            burst_reset_ms = Some(burst_reset_ms.map_or(reset_ms, |p| p.max(reset_ms)));
        }
    }
    if let Some(b_ms) = burst_reset_ms.filter(|&ms| ms > now_ms) {
        meta.retry_after_at_ms = Some(meta.retry_after_at_ms.map_or(b_ms, |p| p.max(b_ms)));
    }

    let primary_window = codex_primary_used
        .map(|used| UpstreamQuotaWindow {
            window_minutes: codex_primary_window_mins.or(Some(300)),
            used_percent: used,
            reset_at_ms: codex_primary_reset_ms,
        })
        .or_else(|| {
            anthropic_5h_util.map(|used| UpstreamQuotaWindow {
                window_minutes: Some(300),
                used_percent: used,
                reset_at_ms: anthropic_5h_reset_ms,
            })
        });
    let secondary_window = codex_secondary_used
        .map(|used| UpstreamQuotaWindow {
            window_minutes: codex_secondary_window_mins.or(Some(10_080)),
            used_percent: used,
            reset_at_ms: codex_secondary_reset_ms,
        })
        .or_else(|| {
            anthropic_7d_util.map(|used| UpstreamQuotaWindow {
                window_minutes: Some(10_080),
                used_percent: used,
                reset_at_ms: anthropic_7d_reset_ms,
            })
        });

    if max_used.is_some()
        || exhausted_reset.is_some()
        || has_credits_override
        || primary_window.is_some()
        || secondary_window.is_some()
    {
        meta.quota = Some(UpstreamQuotaSnapshot {
            max_used_percent: max_used,
            exhausted_reset_at_ms: exhausted_reset,
            has_credits_override,
            primary: primary_window,
            secondary: secondary_window,
        });
    }

    (retry_after_secs, meta)
}

/// Extract an exact protocol reset timestamp (unix ms) from a 429/402/403 error body
/// across Codex/OpenAI (`resets_at`, `resets_in_seconds`), Anthropic, Gemini
/// (`error.details[].retryDelay`), and upstream prose reset messages (e.g. Bailian
/// Token Plan `"Your token-plan 1-month quota has been exhausted. The quota will
/// reset at 12-24 16:00:00 UTC."`, ISO-8601 timestamps, or relative `"reset in Nh/Nm/Ns"`).
/// Returns `None` when no exact upstream reset time exists.
pub fn parse_rate_limit_reset_from_body(body: &str, now_ms: u64) -> Option<u64> {
    let mut best: Option<u64> = None;
    let mut observe = |candidate: Option<u64>| {
        if let Some(ms) = candidate {
            if ms > now_ms {
                best = Some(best.map_or(ms, |p| p.max(ms)));
            }
        }
    };
    fn check_obj(
        obj: &serde_json::Map<String, Value>,
        now_ms: u64,
        depth: u8,
        observe: &mut dyn FnMut(Option<u64>),
    ) {
        for key in ["resets_at", "reset_at", "retry_at"] {
            if let Some(val) = obj.get(key) {
                let ts = match val {
                    Value::Number(n) => n
                        .as_f64()
                        .and_then(|f| numeric_timestamp_or_delay_ms(f, now_ms)),
                    Value::String(s) => parse_reset_timestamp_ms(s, now_ms),
                    _ => None,
                };
                observe(ts);
            }
        }
        for key in [
            "resets_in_seconds",
            "retry_after",
            "retry_after_seconds",
            "retry_after_s",
        ] {
            if let Some(val) = obj.get(key) {
                let ts = match val {
                    Value::Number(n) => n
                        .as_f64()
                        .filter(|f| *f > 0.0)
                        .and_then(|f| finite_duration_ms(f * 1000.0, now_ms))
                        .map(|delta| now_ms + delta),
                    Value::String(s) => parse_protocol_duration_ms(s)
                        .and_then(|delta| now_ms.checked_add(delta))
                        .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS),
                    _ => None,
                };
                observe(ts);
            }
        }
        if let Some(details) = obj.get("details").and_then(Value::as_array) {
            for detail in details {
                if let Some(delay) = detail
                    .get("retryDelay")
                    .or_else(|| detail.get("retry_delay"))
                    .and_then(Value::as_str)
                {
                    observe(
                        parse_protocol_duration_ms(delay)
                            .and_then(|delta| now_ms.checked_add(delta))
                            .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS),
                    );
                }
            }
        }
        if depth < 3 {
            if let Some(inner) = obj.get("error").and_then(Value::as_object) {
                check_obj(inner, now_ms, depth + 1, observe);
            }
        }
        for text_key in ["message", "detail", "error_description"] {
            if let Some(text) = obj.get(text_key).and_then(Value::as_str) {
                observe(parse_reset_timestamp_from_text(text, now_ms));
                if depth < 3 {
                    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
                        if end > start {
                            if let Ok(Value::Object(embedded)) =
                                serde_json::from_str::<Value>(&text[start..=end])
                            {
                                check_obj(&embedded, now_ms, depth + 1, observe);
                            }
                        }
                    }
                }
            }
        }
    }

    let trimmed = body.trim();
    if let Some(env) = extract_provider_error_envelope(trimmed) {
        for obj in env.error_objects() {
            check_obj(obj, now_ms, 0, &mut observe);
        }
        for detail in &env.details {
            if let Some(delay) = detail
                .get("retryDelay")
                .or_else(|| detail.get("retry_delay"))
                .and_then(Value::as_str)
            {
                observe(
                    parse_protocol_duration_ms(delay)
                        .and_then(|delta| now_ms.checked_add(delta))
                        .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS),
                );
            }
        }
        if let Some(ref msg) = env.message {
            observe(parse_reset_timestamp_from_text(msg, now_ms));
        }
    }
    best.or_else(|| parse_reset_timestamp_from_text(trimmed, now_ms).filter(|&ms| ms > now_ms))
}

/// Parse an explicit timezone suffix after a date-time token (`Z`, `UTC`, `GMT`,
/// `UTC+8`, `UTC+08:00`, `GMT-0500`, `+08:00`, `+0800`) without panicking on
/// multi-byte UTF-8 prose such as `"(北京时间)"`.
fn parse_text_timezone_offset(raw: &str) -> Option<i64> {
    let s = raw.trim_start();
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    // `Z` / `z` (must not be the start of a longer ASCII word like "Zone").
    if matches!(bytes[0], b'Z' | b'z') && !bytes.get(1).is_some_and(u8::is_ascii_alphanumeric) {
        return Some(0);
    }
    // `UTC` / `GMT`, optionally followed by an explicit offset like `+8` / `+08:00` / `-0500`.
    if bytes
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"UTC") || p.eq_ignore_ascii_case(b"GMT"))
        && !bytes.get(3).is_some_and(u8::is_ascii_alphabetic)
    {
        let after = &s[3..];
        if after
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b'+' | b'-'))
        {
            return parse_numeric_tz_offset(after);
        }
        return Some(0);
    }
    parse_numeric_tz_offset(s)
}

fn parse_numeric_tz_offset(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    let sign = match *bytes.first()? {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let tail = &bytes[1..];
    // `+HH:MM`
    if tail.len() >= 5
        && tail[0].is_ascii_digit()
        && tail[1].is_ascii_digit()
        && tail[2] == b':'
        && tail[3].is_ascii_digit()
        && tail[4].is_ascii_digit()
    {
        let oh = i64::from((tail[0] - b'0') * 10 + (tail[1] - b'0'));
        let om = i64::from((tail[3] - b'0') * 10 + (tail[4] - b'0'));
        return (oh <= 23 && om <= 59).then_some(sign * (oh * 3600 + om * 60));
    }
    // `+HHMM`
    if tail.len() >= 4
        && tail[0].is_ascii_digit()
        && tail[1].is_ascii_digit()
        && tail[2].is_ascii_digit()
        && tail[3].is_ascii_digit()
    {
        let oh = i64::from((tail[0] - b'0') * 10 + (tail[1] - b'0'));
        let om = i64::from((tail[2] - b'0') * 10 + (tail[3] - b'0'));
        return (oh <= 23 && om <= 59).then_some(sign * (oh * 3600 + om * 60));
    }
    // `+H` or `+HH` (e.g. `UTC+8`, `UTC+08`)
    let digit_len = tail.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=2).contains(&digit_len) && !tail.get(digit_len).is_some_and(|b| *b == b':') {
        let oh = if digit_len == 1 {
            i64::from(tail[0] - b'0')
        } else {
            i64::from((tail[0] - b'0') * 10 + (tail[1] - b'0'))
        };
        return (oh <= 23).then_some(sign * oh * 3600);
    }
    None
}

/// Extract an exact upstream-declared reset timestamp from error prose such as:
/// - `"The quota will reset at 12-24 16:00:00 UTC."` (yearless UTC date-time)
/// - `"reset at 2026-12-24 16:00:00 UTC+8"` / `"2026-12-24T16:00:00Z"`
/// - `"try again in 15 minutes"` / `"try again in 200ms"` / `"retry after 6m12s"`
pub fn parse_reset_timestamp_from_text(text: &str, now_ms: u64) -> Option<u64> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut best: Option<u64> = None;
    let observe = |best: &mut Option<u64>, candidate: Option<u64>| {
        if let Some(ms) = candidate {
            if ms > now_ms && ms <= MAX_PROTOCOL_UNIX_MS {
                *best = Some(best.map_or(ms, |p| p.max(ms)));
            }
        }
    };

    // 1. Scan for full `YYYY-MM-DD[T ]HH:MM:SS` (with optional `.frac` and timezone).
    let mut i = 0;
    while i + 19 <= len {
        if bytes[i].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && matches!(bytes[i + 4], b'-' | b'/')
            && bytes[i + 5].is_ascii_digit()
            && bytes[i + 6].is_ascii_digit()
            && matches!(bytes[i + 7], b'-' | b'/')
            && bytes[i + 8].is_ascii_digit()
            && bytes[i + 9].is_ascii_digit()
            && matches!(bytes[i + 10], b'T' | b't' | b' ')
            && bytes[i + 11].is_ascii_digit()
            && bytes[i + 12].is_ascii_digit()
            && bytes[i + 13] == b':'
            && bytes[i + 14].is_ascii_digit()
            && bytes[i + 15].is_ascii_digit()
            && bytes[i + 16] == b':'
            && bytes[i + 17].is_ascii_digit()
            && bytes[i + 18].is_ascii_digit()
        {
            let year = text[i..i + 4].parse::<i64>().ok();
            let month = text[i + 5..i + 7].parse::<u32>().ok();
            let day = text[i + 8..i + 10].parse::<u32>().ok();
            let hour = text[i + 11..i + 13].parse::<u32>().ok();
            let minute = text[i + 14..i + 16].parse::<u32>().ok();
            let second = text[i + 17..i + 19].parse::<u32>().ok();
            if let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) =
                (year, month, day, hour, minute, second)
            {
                let mut rest = &text[i + 19..];
                if let Some(after_dot) = rest.strip_prefix('.') {
                    let digits = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
                    rest = &after_dot[digits..];
                }
                if let Some(off) = parse_text_timezone_offset(rest) {
                    observe(&mut best, utc_components_to_ms(y, m, d, hh, mm, ss, off));
                    i += 19;
                    continue;
                }
            }
        }
        i += 1;
    }

    // 2. Scan for yearless date-times such as `12-24 16:00:00 UTC` or `12-24 16:00:00+08:00`
    //    (Bailian Token Plan's exact format). Avoid matching the tail of a `YYYY-MM-DD` date.
    let (now_year, _, _) = civil_from_days((now_ms / 86_400_000) as i64);
    let mut j = 0;
    while j + 14 <= len {
        let preceded_by_year = j >= 5
            && matches!(bytes[j - 1], b'-' | b'/')
            && bytes[j - 2].is_ascii_digit()
            && bytes[j - 3].is_ascii_digit();
        let preceded_by_digit = j > 0 && bytes[j - 1].is_ascii_digit();
        if !preceded_by_year
            && !preceded_by_digit
            && bytes[j].is_ascii_digit()
            && bytes[j + 1].is_ascii_digit()
            && matches!(bytes[j + 2], b'-' | b'/')
            && bytes[j + 3].is_ascii_digit()
            && bytes[j + 4].is_ascii_digit()
            && matches!(bytes[j + 5], b' ' | b'T' | b't')
            && bytes[j + 6].is_ascii_digit()
            && bytes[j + 7].is_ascii_digit()
            && bytes[j + 8] == b':'
            && bytes[j + 9].is_ascii_digit()
            && bytes[j + 10].is_ascii_digit()
            && bytes[j + 11] == b':'
            && bytes[j + 12].is_ascii_digit()
            && bytes[j + 13].is_ascii_digit()
        {
            if let Some(off) = parse_text_timezone_offset(&text[j + 14..]) {
                if let (Ok(m), Ok(d), Ok(hh), Ok(mm), Ok(ss)) = (
                    text[j..j + 2].parse::<u32>(),
                    text[j + 3..j + 5].parse::<u32>(),
                    text[j + 6..j + 8].parse::<u32>(),
                    text[j + 9..j + 11].parse::<u32>(),
                    text[j + 12..j + 14].parse::<u32>(),
                ) {
                    // Resolve deterministically in `now_year`, advancing up to 4 years
                    // (for Feb 29 leap-day safety) until strictly greater than `now_ms`.
                    for year_offset in 0..=4 {
                        if let Some(ms) =
                            utc_components_to_ms(now_year + year_offset, m, d, hh, mm, ss, off)
                        {
                            if ms > now_ms {
                                observe(&mut best, Some(ms));
                                break;
                            }
                        }
                    }
                    j += 14;
                    continue;
                }
            }
        }
        j += 1;
    }

    if best.is_some() {
        return best;
    }

    // 3. Relative prose reset durations (`reset in 2 hours`, `try again in 200ms`,
    //    `retry after 6m12s`, `try again in 30 minutes`).
    let lower = text.to_ascii_lowercase();
    for needle in [
        "reset in ",
        "resets in ",
        "try again in ",
        "retry in ",
        "retry after ",
    ] {
        if let Some(pos) = lower.find(needle) {
            let tail = lower[pos + needle.len()..].trim_start();
            // First try compact / compound protocol duration token (e.g. "200ms", "6m12s", "1.5s").
            let compact_token = tail
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                .next()
                .unwrap_or("")
                .trim_end_matches('.');
            if !compact_token.is_empty() && compact_token.bytes().any(|b| b.is_ascii_alphabetic()) {
                if let Some(delta_ms) = parse_protocol_duration_ms(compact_token) {
                    if delta_ms > 0 {
                        observe(&mut best, now_ms.checked_add(delta_ms));
                        continue;
                    }
                }
            }
            let num_len = tail
                .bytes()
                .take_while(|b| b.is_ascii_digit() || *b == b'.')
                .count();
            if num_len > 0 {
                if let Ok(val) = tail[..num_len].parse::<f64>() {
                    if val.is_finite() && val > 0.0 {
                        let unit_word = tail[num_len..]
                            .trim_start()
                            .split(|c: char| !c.is_ascii_alphabetic())
                            .next()
                            .unwrap_or("");
                        let mult_ms: Option<f64> = match unit_word {
                            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => Some(1.0),
                            "s" | "sec" | "secs" | "second" | "seconds" => Some(1_000.0),
                            "m" | "min" | "mins" | "minute" | "minutes" => Some(60_000.0),
                            "h" | "hr" | "hrs" | "hour" | "hours" => Some(3_600_000.0),
                            "d" | "day" | "days" => Some(86_400_000.0),
                            _ => None,
                        };
                        if let Some(mult) = mult_ms {
                            observe(
                                &mut best,
                                finite_duration_ms(val * mult, now_ms).map(|d| now_ms + d),
                            );
                        }
                    }
                }
            }
        }
    }
    best
}

/// Resolve the latest strictly-future exact reset timestamp (unix ms) across
/// `Retry-After`, parsed upstream quota headers, and an optional raw error body.
///
/// Prefers `response_meta.retry_after_at_ms` over rounding `header_retry_after_secs`
/// so RFC-9110 HTTP-date and fractional-second headers keep millisecond fidelity.
pub fn resolve_exact_reset_at_ms(
    header_retry_after_secs: Option<u64>,
    response_meta: &UpstreamResponseMeta,
    body: &str,
    now_ms: u64,
) -> Option<u64> {
    let retry_after_ms = response_meta.retry_after_at_ms.or_else(|| {
        header_retry_after_secs
            .filter(|&secs| secs > 0)
            .and_then(|secs| secs.checked_mul(1000))
            .and_then(|delta| now_ms.checked_add(delta))
            .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS)
    });
    let body_reset_ms = parse_rate_limit_reset_from_body(body, now_ms);
    [
        retry_after_ms,
        response_meta
            .quota
            .as_ref()
            .and_then(|q| q.exhausted_reset_at_ms),
        body_reset_ms,
    ]
    .into_iter()
    .flatten()
    .filter(|&ms| ms > now_ms)
    .max()
}

/// Unwrap the innermost non-empty error message from a raw provider error body
/// (supporting nested/double-encoded JSON envelopes), returning the trimmed raw
/// text when the payload is not a JSON error envelope.
pub fn unwrap_provider_error_message(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let extracted = match extract_provider_error_envelope(trimmed) {
        Some(env) => env.message?,
        None => trimmed.to_owned(),
    };
    let clean = extracted.trim();
    (!clean.is_empty()).then(|| clean.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_retry_after_header_handles_integer_float_http_date_and_invalid() {
        let now_ms = 1_760_000_000_123u64;
        assert_eq!(parse_retry_after_header("", now_ms), (None, None));
        assert_eq!(parse_retry_after_header("not-a-date", now_ms), (None, None));
        assert_eq!(
            parse_retry_after_header("120", now_ms),
            (Some(120), Some(now_ms + 120_000))
        );
        assert_eq!(
            parse_retry_after_header("1.5", now_ms),
            (Some(2), Some(now_ms + 1_500))
        );
        let expected_date_ms = utc_components_to_ms(2026, 10, 21, 7, 28, 0, 0).unwrap();
        let (date_secs, date_ms) =
            parse_retry_after_header("Wed, 21 Oct 2026 07:28:00 GMT", now_ms);
        assert_eq!(date_ms, Some(expected_date_ms));
        assert_eq!(
            date_secs,
            Some(expected_date_ms.saturating_sub(now_ms).div_ceil(1000))
        );

        // `resolve_exact_reset_at_ms` preserves exact HTTP-date ms without sub-second drift.
        let (hdr_secs, meta) = parse_upstream_response_meta(
            [("Retry-After", "Wed, 21 Oct 2026 07:28:00 GMT")],
            now_ms,
        );
        assert_eq!(
            resolve_exact_reset_at_ms(hdr_secs, &meta, "", now_ms),
            Some(expected_date_ms)
        );
    }

    #[test]
    fn parse_rate_limit_reset_from_body_handles_structured_and_prose_formats() {
        let now_ms = utc_components_to_ms(2026, 12, 17, 10, 0, 0, 0).unwrap();
        let resets_at_secs = (now_ms / 1000) + 5 * 86_400;
        let openai_body =
            format!(r#"{{"error":{{"code":"insufficient_quota","resets_at":{resets_at_secs}}}}}"#);
        assert_eq!(
            parse_rate_limit_reset_from_body(&openai_body, now_ms),
            Some(resets_at_secs * 1000)
        );
        assert_eq!(
            parse_rate_limit_reset_from_body(r#"{"error":{"resets_in_seconds":45}}"#, now_ms),
            Some(now_ms + 45_000)
        );
        assert_eq!(
            parse_rate_limit_reset_from_body(
                r#"[{"error":{"details":[{"retryDelay":"42s"}]}}]"#,
                now_ms
            ),
            Some(now_ms + 42_000)
        );
        let double_encoded = r#"{"error":{"message":"{\"error\":{\"message\":\"Quota will reset at 12-24 16:00:00 UTC.\"}}"}}"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(double_encoded, now_ms),
            utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0)
        );
        assert_eq!(
            parse_rate_limit_reset_from_body("Please try again in 15 minutes", now_ms),
            Some(now_ms + 900_000)
        );
        // Past timestamps are ignored.
        assert_eq!(
            parse_rate_limit_reset_from_body(r#"{"error":{"resets_at":1700000000}}"#, now_ms),
            None
        );
        assert_eq!(
            unwrap_provider_error_message(double_encoded).as_deref(),
            Some("Quota will reset at 12-24 16:00:00 UTC.")
        );
    }

    #[test]
    fn parse_upstream_response_meta_extracts_exhausted_windows_and_retry_after() {
        let now_ms = utc_components_to_ms(2026, 12, 17, 10, 0, 0, 0).unwrap();
        let expected = utc_components_to_ms(2026, 12, 20, 0, 0, 0, 0).unwrap();
        let (secs, meta) = parse_upstream_response_meta(
            [
                ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
                (
                    "anthropic-ratelimit-unified-5h-reset",
                    "2026-12-20T00:00:00Z",
                ),
                ("retry-after", "30"),
            ],
            now_ms,
        );
        assert_eq!(secs, Some(30));
        assert_eq!(meta.retry_after_at_ms, Some(now_ms + 30_000));
        assert_eq!(
            meta.quota.as_ref().and_then(|q| q.exhausted_reset_at_ms),
            Some(expected)
        );
        assert_eq!(
            resolve_exact_reset_at_ms(secs, &meta, "", now_ms),
            Some(expected)
        );
    }

    #[test]
    fn rate_limit_prose_handles_utf8_ms_utc_offsets_overage_and_overflow() {
        let now_ms = utc_components_to_ms(2026, 12, 17, 10, 0, 0, 0).unwrap();
        // UTF-8 prose after date-time must never panic on char boundary slicing.
        assert_eq!(
            parse_reset_timestamp_from_text("将在 2026-12-24 16:00:00 (北京时间) 恢复", now_ms),
            None
        );
        assert_eq!(
            parse_reset_timestamp_from_text("配额将于 12-24 16:00:00 (东八区) 重置", now_ms),
            None
        );
        assert_eq!(
            parse_reset_timestamp_from_text("2026-12-24 16:00:00+08:🦀", now_ms),
            None
        );
        // UTC+8 offset must shift by 8 hours, not default to UTC+0.
        assert_eq!(
            parse_reset_timestamp_from_text("reset at 2026-12-24 16:00:00 UTC+8", now_ms),
            utc_components_to_ms(2026, 12, 24, 8, 0, 0, 0)
        );
        assert_eq!(
            parse_reset_timestamp_from_text("reset at 12-24 16:00:00+08:00", now_ms),
            utc_components_to_ms(2026, 12, 24, 8, 0, 0, 0)
        );
        // "200ms" must parse as 200ms (NOT 200 minutes = 12,000,000ms!).
        assert_eq!(
            parse_reset_timestamp_from_text("Please try again in 200ms.", now_ms),
            Some(now_ms + 200)
        );
        assert_eq!(
            parse_reset_timestamp_from_text("Please retry after 6m12s.", now_ms),
            Some(now_ms + 372_000)
        );
        // Unrelated words starting with 'd'/'m' must not match duration units.
        assert_eq!(
            parse_reset_timestamp_from_text("Please try again in 5 different models", now_ms),
            None
        );
        // Embedded JSON retryDelay inside error.message must be preserved.
        let nested =
            r#"{"error":{"message":"{\"error\":{\"details\":[{\"retryDelay\":\"37s\"}]}}"}}"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(nested, now_ms),
            Some(now_ms + 37_000)
        );
        // Huge float values must never saturate to u64::MAX.
        assert_eq!(
            parse_rate_limit_reset_from_body(r#"{"error":{"resets_at":1e308}}"#, now_ms),
            None
        );
        assert_eq!(
            parse_reset_timestamp_from_text("Please try again in 1e308 hours", now_ms),
            None
        );
        // Signed "+1" digits in RFC 3339 must be rejected.
        assert!(parse_rfc3339_system_time("2026-+1-+2T+3:+4:+5Z").is_none());
        // Anthropic overage utilization > 1.0 (e.g. 1.05 = 105%) remains exhausted.
        let reset_at = utc_components_to_ms(2026, 12, 20, 0, 0, 0, 0).unwrap();
        let (_, meta) = parse_upstream_response_meta(
            [
                ("anthropic-ratelimit-unified-5h-utilization", "1.05"),
                (
                    "anthropic-ratelimit-unified-5h-reset",
                    "2026-12-20T00:00:00Z",
                ),
            ],
            now_ms,
        );
        assert_eq!(
            meta.quota.as_ref().and_then(|q| q.exhausted_reset_at_ms),
            Some(reset_at)
        );
        assert!(
            meta.quota
                .as_ref()
                .and_then(|q| q.max_used_percent)
                .unwrap()
                >= 100.0
        );
    }
}
