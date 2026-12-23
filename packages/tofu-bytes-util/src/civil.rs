//! Zero-dependency exact proleptic Gregorian calendar arithmetic and
//! RFC 9110 §10.2.3 HTTP-date / `Retry-After` parsing.
//!
//! Single canonical source shared by `tofu-core-utils`, `tofu-model-routing`,
//! `tofu-front-host`, `tofu-db`, `tofu-sql-authority`, `tofu-storage-client`,
//! and `tofu-search-native`.

/// RFC 3339 / Gregorian calendar ceiling (`9999-12-31T23:59:59Z` in unix ms).
/// Used strictly to reject overflowing or non-protocol timestamps (e.g. `1e308`)
/// that would otherwise saturate to `u64::MAX` and permanently blackhole routes.
pub const MAX_PROTOCOL_UNIX_MS: u64 = 253_402_300_799_000;

/// True when `year` is a proleptic Gregorian leap year.
pub const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Number of days in `(year, month)` (`1..=12`), or `0` for invalid months.
pub const fn days_in_month(year: i64, month: u32) -> u32 {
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

/// Howard Hinnant's exact `days_from_civil` (days since 1970-01-01).
pub const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's exact `civil_from_days` -> `(year, month, day)`.
pub const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Decompose Unix epoch seconds into UTC `(year, month, day, hour, minute, second)`.
pub const fn utc_ymdhms(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    (year, month, day, hour, minute, second)
}

/// Format Unix epoch seconds into RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_utc_iso8601_secs(unix_secs: i64) -> String {
    let (year, month, day, hour, minute, second) = utc_ymdhms(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Format Unix epoch milliseconds into RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_utc_iso8601_millis(unix_ms: u64) -> String {
    let secs = (unix_ms / 1_000) as i64;
    let millis = (unix_ms % 1_000) as u32;
    let (year, month, day, hour, minute, second) = utc_ymdhms(secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Format Unix epoch seconds into a UTC date string (`YYYY-MM-DD`).
pub fn format_utc_date(unix_secs: i64) -> String {
    let (year, month, day) = civil_from_days(unix_secs.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Format a finite Unix timestamp in seconds (`f64`) into Python's
/// `datetime.fromtimestamp(ts, tz=timezone.utc).isoformat()` string
/// (`YYYY-MM-DDTHH:MM:SS.uuuuuu+00:00`, omitting `.uuuuuu` when `micros == 0`).
///
/// Rounds fractional microseconds with exact carry into the next whole second
/// so `.1000000+00:00` can never be emitted, and maps non-finite inputs to epoch 0.
pub fn format_utc_iso8601_micros_from_f64(unix_secs: f64) -> String {
    let safe_ts = if unix_secs.is_finite() {
        unix_secs
    } else {
        0.0
    };
    let mut whole = safe_ts.floor() as i64;
    let frac = (safe_ts - safe_ts.floor()).clamp(0.0, 1.0);
    let mut micros = (frac * 1_000_000.0).round() as u32;
    if micros >= 1_000_000 {
        whole = whole.saturating_add(1);
        micros = 0;
    }
    let (year, month, day, hour, minute, second) = utc_ymdhms(whole);
    if micros == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}+00:00")
    }
}

/// Convert validated civil date-time components plus UTC offset (in seconds)
/// into non-negative unix epoch milliseconds within RFC 3339 calendar bounds.
pub fn utc_components_to_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    offset_secs: i64,
) -> Option<u64> {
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
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(offset_secs)?;
    if secs < 0 {
        return None;
    }
    (secs as u64)
        .checked_mul(1000)
        .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS)
}

/// Convert a non-negative finite `f64` millisecond duration into a bounded `u64`
/// without `f64 -> u64` infinity saturation (`u64::MAX` blackholing).
pub fn finite_duration_ms(ms: f64, now_ms: u64) -> Option<u64> {
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    let ceil_ms = ms.ceil();
    if !ceil_ms.is_finite() || ceil_ms > MAX_PROTOCOL_UNIX_MS as f64 {
        return None;
    }
    let delta_ms = ceil_ms as u64;
    let target_ms = now_ms.checked_add(delta_ms)?;
    if target_ms > MAX_PROTOCOL_UNIX_MS {
        return None;
    }
    Some(delta_ms)
}

fn parse_ascii_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_ascii_i64(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse RFC 9110 IMF-fixdate (e.g. `"Wed, 21 Oct 2026 07:28:00 GMT"`) into unix ms.
pub fn parse_http_date_unix_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let (_, rest) = trimmed.split_once(',')?;
    let mut parts = rest.split_whitespace();
    let day = parse_ascii_u32(parts.next()?)?;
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
    let year = parse_ascii_i64(parts.next()?)?;
    let hms = parts.next()?;
    let tz = parts.next()?;
    if !tz.eq_ignore_ascii_case("gmt") && !tz.eq_ignore_ascii_case("utc") {
        return None;
    }
    if parts.next().is_some() {
        return None;
    }
    let mut tparts = hms.split(':');
    let hour = parse_ascii_u32(tparts.next()?)?;
    let minute = parse_ascii_u32(tparts.next()?)?;
    let second = parse_ascii_u32(tparts.next()?)?;
    if tparts.next().is_some() {
        return None;
    }
    utc_components_to_ms(year, month, day, hour, minute, second, 0)
}

/// Parse RFC 9110 §10.2.3 `Retry-After` (integer/float seconds or HTTP-date)
/// into `(retry_after_secs, exact_retry_after_at_ms)`.
///
/// For pure ASCII-digit `delay-seconds` values whose absolute timestamp would
/// overflow or exceed [`MAX_PROTOCOL_UNIX_MS`], the parsed/saturated delay in
/// seconds is still returned so callers that apply their own ceiling (such as
/// HTTP pollers and registry clients) can clamp it, while `exact_retry_after_at_ms`
/// is returned as `None` so cooldown ledgers never saturate to `u64::MAX`.
pub fn parse_retry_after_header(raw: &str, now_ms: u64) -> (Option<u64>, Option<u64>) {
    let s = raw.trim();
    if s.is_empty() {
        return (None, None);
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let secs = s.parse::<u64>().unwrap_or(u64::MAX);
        let at_ms = secs
            .checked_mul(1000)
            .and_then(|delta_ms| now_ms.checked_add(delta_ms))
            .filter(|&ms| ms <= MAX_PROTOCOL_UNIX_MS);
        return (Some(secs), at_ms);
    }
    if let Ok(secs_f) = s.parse::<f64>() {
        if secs_f.is_finite() && secs_f >= 0.0 {
            if let Some(delta_ms) = finite_duration_ms(secs_f * 1000.0, now_ms) {
                let secs = delta_ms.div_ceil(1000);
                return (Some(secs), Some(now_ms + delta_ms));
            }
            return (None, None);
        }
    }
    if let Some(target_ms) = parse_http_date_unix_ms(s) {
        let delta_ms = target_ms.saturating_sub(now_ms);
        let secs = delta_ms.div_ceil(1000);
        return (Some(secs), Some(target_ms));
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip_and_leap_years() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2026));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2026, 13), 0);

        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2026, 12, 24), (2099, 7, 4)] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }

        assert_eq!(format_utc_iso8601_secs(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_iso8601_millis(1_234), "1970-01-01T00:00:01.234Z");
        assert_eq!(format_utc_date(86_400), "1970-01-02");
        // Microsecond rounding carry must roll into the next second instead of `.1000000`.
        assert_eq!(
            format_utc_iso8601_micros_from_f64(0.999_999_9),
            "1970-01-01T00:00:01+00:00"
        );
        assert_eq!(
            format_utc_iso8601_micros_from_f64(1.25),
            "1970-01-01T00:00:01.250000+00:00"
        );
        assert_eq!(
            format_utc_iso8601_micros_from_f64(f64::NAN),
            "1970-01-01T00:00:00+00:00"
        );
    }

    #[test]
    fn retry_after_and_http_date_reject_trailing_junk_and_overflow() {
        let now_ms = 1_760_000_000_123u64;
        assert_eq!(
            parse_retry_after_header("120", now_ms),
            (Some(120), Some(now_ms + 120_000))
        );
        assert_eq!(
            parse_retry_after_header("1.5", now_ms),
            (Some(2), Some(now_ms + 1_500))
        );
        // Huge floats reject; huge integer delay-seconds preserve saturated secs for
        // caller clamping while leaving exact_retry_after_at_ms as None so cooldown
        // timestamps never saturate to u64::MAX and blackhole routes.
        assert_eq!(parse_retry_after_header("1e308", now_ms), (None, None));
        assert_eq!(parse_retry_after_header("1e20", now_ms), (None, None));
        assert_eq!(
            parse_retry_after_header("9999999999999999999", now_ms),
            (Some(9_999_999_999_999_999_999), None)
        );
        assert_eq!(
            parse_retry_after_header("99999999999999999999", now_ms),
            (Some(u64::MAX), None)
        );
        assert_eq!(parse_retry_after_header("NaN", now_ms), (None, None));
        assert_eq!(parse_retry_after_header("inf", now_ms), (None, None));
        assert_eq!(parse_retry_after_header("-5", now_ms), (None, None));

        // Strict HTTP-date parsing rejects trailing garbage and signed digits.
        assert!(parse_http_date_unix_ms("Wed, 21 Oct 2026 07:28:00 GMT").is_some());
        assert_eq!(
            parse_http_date_unix_ms("Wed, 21 Oct 2026 07:28:00 GMT extra"),
            None
        );
        assert_eq!(
            parse_http_date_unix_ms("Wed, 21 Oct 2026 07:28:00:99 GMT"),
            None
        );
        assert_eq!(
            parse_http_date_unix_ms("Wed, +21 Oct 2026 07:28:00 GMT"),
            None
        );
    }
}
