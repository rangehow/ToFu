//! Pure protocol rate-limit, `Retry-After`, and quota-reset parsers shared
//! across native engine execution (`tofu-core-rs`) and the HTTP host
//! (`tofu-front-host`).
//!
//! Zero external date/time dependencies and zero client-invented backoff caps:
//! every timestamp is extracted directly from upstream HTTP headers, structured
//! provider error envelopes, or explicit upstream reset prose.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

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

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Convert validated civil date-time components plus UTC offset (in seconds)
/// into non-negative unix epoch milliseconds.
pub fn utc_components_to_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    offset_secs: i64,
) -> Option<u64> {
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(offset_secs)?;
    if secs < 0 {
        return None;
    }
    (secs as u64).checked_mul(1000)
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
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let minute: u32 = s[14..16].parse().ok()?;
    let second: u32 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &s[19..];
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
        let off_h: i64 = rest[1..3].parse().ok()?;
        let off_m: i64 = rest[4..6].parse().ok()?;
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

/// Parse RFC-9110 IMF-fixdate (e.g. `"Wed, 21 Oct 2026 07:28:00 GMT"`) into unix ms.
fn parse_http_date_unix_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let (_, rest) = trimmed.split_once(',')?;
    let mut parts = rest.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month: u32 = match parts.next()?.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let hms = parts.next()?;
    let tz = parts.next()?;
    if !tz.eq_ignore_ascii_case("gmt") && !tz.eq_ignore_ascii_case("utc") {
        return None;
    }
    let mut tparts = hms.split(':');
    let hour: u32 = tparts.next()?.parse().ok()?;
    let minute: u32 = tparts.next()?.parse().ok()?;
    let second: u32 = tparts.next()?.parse().ok()?;
    if day == 0 || day > days_in_month(year, month) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?;
    if secs < 0 {
        return None;
    }
    (secs as u64).checked_mul(1000)
}

/// Parse a Go/OpenAI/Google duration string (`"1h2m3s"`, `"34s"`, `"1.5s"`, `"500ms"`)
/// into milliseconds.
fn parse_protocol_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(secs) = s.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some((secs * 1000.0).ceil() as u64);
        }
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
        matched_any = true;
    }
    if matched_any && total_ms.is_finite() {
        Some(total_ms.ceil() as u64)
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
            .map(|d| d.as_millis() as u64);
    }
    if let Some(http_ms) = parse_http_date_unix_ms(s) {
        return Some(http_ms);
    }
    if let Ok(num) = s.parse::<f64>() {
        if !num.is_finite() || num <= 0.0 {
            return None;
        }
        // Distinguish absolute unix timestamp (seconds >= 1e9 or ms >= 1e12) from relative seconds.
        if num >= 1_000_000_000_000.0 {
            return Some(num.ceil() as u64);
        }
        if num >= 1_000_000_000.0 {
            return Some((num * 1000.0).ceil() as u64);
        }
        return Some(now_ms.saturating_add((num * 1000.0).ceil() as u64));
    }
    parse_protocol_duration_ms(s).map(|delta| now_ms.saturating_add(delta))
}

/// Parse `Retry-After` (integer/float seconds or RFC-9110 HTTP-date) into
/// `(retry_after_secs, exact_retry_after_at_ms)`.
pub fn parse_retry_after_header(raw: &str, now_ms: u64) -> (Option<u64>, Option<u64>) {
    let s = raw.trim();
    if s.is_empty() {
        return (None, None);
    }
    if let Ok(secs) = s.parse::<u64>() {
        return (
            Some(secs),
            Some(now_ms.saturating_add(secs.saturating_mul(1000))),
        );
    }
    if let Ok(secs_f) = s.parse::<f64>() {
        if secs_f.is_finite() && secs_f >= 0.0 {
            let delta_ms = (secs_f * 1000.0).ceil() as u64;
            let secs = delta_ms.div_ceil(1000);
            return (Some(secs), Some(now_ms.saturating_add(delta_ms)));
        }
    }
    if let Some(target_ms) = parse_http_date_unix_ms(s) {
        let delta_ms = target_ms.saturating_sub(now_ms);
        let secs = delta_ms.div_ceil(1000);
        return (Some(secs), Some(target_ms));
    }
    (None, None)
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
                if secs.is_some() {
                    retry_after_secs = secs;
                }
                if let Some(ms) = at_ms {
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
                    codex_primary_reset_ms =
                        Some(now_ms.saturating_add((secs * 1000.0).ceil() as u64));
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
                    codex_secondary_reset_ms =
                        Some(now_ms.saturating_add((secs * 1000.0).ceil() as u64));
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
                    anthropic_5h_util = Some(if u <= 1.0 { u * 100.0 } else { u });
                }
            }
            "anthropic-ratelimit-unified-5h-reset" => {
                anthropic_5h_reset_ms = parse_reset_timestamp_ms(val, now_ms);
            }
            "anthropic-ratelimit-unified-7d-utilization" => {
                if let Some(u) = parse_pct(val) {
                    anthropic_7d_util = Some(if u <= 1.0 { u * 100.0 } else { u });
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
    if req_remaining == Some(0) {
        if let Some(reset_ms) = req_reset_ms {
            exhausted_reset = Some(exhausted_reset.map_or(reset_ms, |p| p.max(reset_ms)));
        }
    }
    if tok_remaining == Some(0) {
        if let Some(reset_ms) = tok_reset_ms {
            exhausted_reset = Some(exhausted_reset.map_or(reset_ms, |p| p.max(reset_ms)));
        }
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
    let check_obj = |obj: &serde_json::Map<String, Value>, observe: &mut dyn FnMut(Option<u64>)| {
        for key in ["resets_at", "reset_at", "retry_at"] {
            if let Some(val) = obj.get(key) {
                let ts = match val {
                    Value::Number(n) => n.as_f64().and_then(|f| {
                        if !f.is_finite() || f <= 0.0 {
                            None
                        } else if f >= 1_000_000_000_000.0 {
                            Some(f.ceil() as u64)
                        } else if f >= 1_000_000_000.0 {
                            Some((f * 1000.0).ceil() as u64)
                        } else {
                            Some(now_ms.saturating_add((f * 1000.0).ceil() as u64))
                        }
                    }),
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
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .map(|f| now_ms.saturating_add((f * 1000.0).ceil() as u64)),
                    Value::String(s) => {
                        parse_protocol_duration_ms(s).map(|delta| now_ms.saturating_add(delta))
                    }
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
                        parse_protocol_duration_ms(delay).map(|delta| now_ms.saturating_add(delta)),
                    );
                }
            }
        }
        for text_key in ["message", "detail", "error_description"] {
            if let Some(text) = obj.get(text_key).and_then(Value::as_str) {
                observe(parse_reset_timestamp_from_text(text, now_ms));
                if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
                    if end > start {
                        if let Ok(Value::Object(embedded)) =
                            serde_json::from_str::<Value>(&text[start..=end])
                        {
                            for key in ["resets_at", "reset_at", "retry_at"] {
                                if let Some(val) = embedded.get(key) {
                                    let ts = match val {
                                        Value::Number(n) => n.as_f64().and_then(|f| {
                                            if !f.is_finite() || f <= 0.0 {
                                                None
                                            } else if f >= 1_000_000_000_000.0 {
                                                Some(f.ceil() as u64)
                                            } else if f >= 1_000_000_000.0 {
                                                Some((f * 1000.0).ceil() as u64)
                                            } else {
                                                Some(
                                                    now_ms
                                                        .saturating_add((f * 1000.0).ceil() as u64),
                                                )
                                            }
                                        }),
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
                                if let Some(val) = embedded.get(key) {
                                    let ts = match val {
                                        Value::Number(n) => n
                                            .as_f64()
                                            .filter(|f| f.is_finite() && *f > 0.0)
                                            .map(|f| {
                                                now_ms.saturating_add((f * 1000.0).ceil() as u64)
                                            }),
                                        Value::String(s) => parse_protocol_duration_ms(s)
                                            .map(|delta| now_ms.saturating_add(delta)),
                                        _ => None,
                                    };
                                    observe(ts);
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    let trimmed = body.trim();
    if let Some(env) = extract_provider_error_envelope(trimmed) {
        for obj in env.error_objects() {
            check_obj(obj, &mut observe);
        }
        for detail in &env.details {
            if let Some(delay) = detail
                .get("retryDelay")
                .or_else(|| detail.get("retry_delay"))
                .and_then(Value::as_str)
            {
                observe(
                    parse_protocol_duration_ms(delay).map(|delta| now_ms.saturating_add(delta)),
                );
            }
        }
        if let Some(ref msg) = env.message {
            observe(parse_reset_timestamp_from_text(msg, now_ms));
        }
    }
    best.or_else(|| parse_reset_timestamp_from_text(trimmed, now_ms).filter(|&ms| ms > now_ms))
}

/// Extract an exact upstream-declared reset timestamp from error prose such as:
/// - `"The quota will reset at 12-24 16:00:00 UTC."` (yearless UTC date-time)
/// - `"reset at 2026-12-24 16:00:00 UTC"` / `"2026-12-24T16:00:00Z"` / `"2026-12-24T24:00:00+08:00"`
/// - `"try again in 15 minutes"` / `"resets in 2 hours"` / `"retry in 45s"`
pub fn parse_reset_timestamp_from_text(text: &str, now_ms: u64) -> Option<u64> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut best: Option<u64> = None;
    let observe = |best: &mut Option<u64>, candidate: Option<u64>| {
        if let Some(ms) = candidate {
            if ms > now_ms {
                *best = Some(best.map_or(ms, |p| p.max(ms)));
            }
        }
    };

    // 1. Scan for full `YYYY-MM-DD[T ]HH:MM:SS` (with optional `.frac`, `Z`, `±HH:MM`, or ` UTC`).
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
                let rest_trim = rest.trim_start();
                let is_utc = rest_trim.starts_with('Z')
                    || rest_trim.starts_with('z')
                    || (rest_trim.len() >= 3
                        && (rest_trim[..3].eq_ignore_ascii_case("UTC")
                            || rest_trim[..3].eq_ignore_ascii_case("GMT")));
                let offset_secs = if is_utc {
                    Some(0i64)
                } else if rest_trim.len() >= 6
                    && matches!(rest_trim.as_bytes()[0], b'+' | b'-')
                    && rest_trim.as_bytes()[3] == b':'
                {
                    let sign = if rest_trim.as_bytes()[0] == b'+' {
                        1i64
                    } else {
                        -1i64
                    };
                    match (
                        rest_trim[1..3].parse::<i64>(),
                        rest_trim[4..6].parse::<i64>(),
                    ) {
                        (Ok(oh), Ok(om)) if oh <= 23 && om <= 59 => {
                            Some(sign * (oh * 3600 + om * 60))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(off) = offset_secs {
                    observe(&mut best, utc_components_to_ms(y, m, d, hh, mm, ss, off));
                    i += 19;
                    continue;
                }
            }
        }
        i += 1;
    }

    // 2. Scan for yearless UTC date-times such as `12-24 16:00:00 UTC` or `12/24 16:00:00 UTC`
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
            let rest = text[j + 14..].trim_start();
            let is_utc = rest.starts_with('Z')
                || rest.starts_with('z')
                || (rest.len() >= 3 && rest[..3].eq_ignore_ascii_case("UTC"))
                || (rest.len() >= 3 && rest[..3].eq_ignore_ascii_case("GMT"));
            if is_utc {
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
                            utc_components_to_ms(now_year + year_offset, m, d, hh, mm, ss, 0)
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

    // 3. Relative prose reset durations (`reset in 2 hours`, `try again in 30 minutes`).
    let lower = text.to_ascii_lowercase();
    for needle in ["reset in ", "resets in ", "try again in ", "retry in "] {
        if let Some(pos) = lower.find(needle) {
            let tail = lower[pos + needle.len()..].trim_start();
            let num_len = tail
                .bytes()
                .take_while(|b| b.is_ascii_digit() || *b == b'.')
                .count();
            if num_len > 0 {
                if let Ok(val) = tail[..num_len].parse::<f64>() {
                    if val.is_finite() && val > 0.0 {
                        let unit = tail[num_len..].trim_start();
                        let mult_ms: Option<f64> =
                            if unit.starts_with("day") || unit.starts_with('d') {
                                Some(86_400_000.0)
                            } else if unit.starts_with("hour")
                                || unit.starts_with("hr")
                                || unit.starts_with('h')
                            {
                                Some(3_600_000.0)
                            } else if unit.starts_with("min") || unit.starts_with('m') {
                                Some(60_000.0)
                            } else if unit.starts_with("sec") || unit.starts_with('s') {
                                Some(1_000.0)
                            } else {
                                None
                            };
                        if let Some(mult) = mult_ms {
                            observe(
                                &mut best,
                                Some(now_ms.saturating_add((val * mult).ceil() as u64)),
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
            .map(|secs| now_ms.saturating_add(secs.saturating_mul(1000)))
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
}
