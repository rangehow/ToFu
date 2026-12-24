//! UTC timestamp formatting shared by native storage and execution.

use std::path::{Path, PathBuf};

/// Format Unix epoch seconds into an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`)
/// without external datetime crates (exact Gregorian civil conversion).
pub fn format_utc_iso8601(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (exact proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Resolve the local timezone's UTC offset (seconds east of UTC) at `unix_secs`
/// by reading `TZ` or `/etc/localtime` (RFC 8536 TZif). Falls back to UTC (`0`)
/// if no timezone data is available.
pub fn local_utc_offset_seconds(unix_secs: i64) -> i64 {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim();
        if !tz.is_empty() {
            if tz.eq_ignore_ascii_case("UTC")
                || tz.eq_ignore_ascii_case("GMT")
                || tz == "UTC0"
                || tz == "GMT0"
            {
                return 0;
            }
            let spec = tz.strip_prefix(':').unwrap_or(tz);
            let candidate = if Path::new(spec).is_absolute() {
                PathBuf::from(spec)
            } else {
                PathBuf::from("/usr/share/zoneinfo").join(spec)
            };
            if let Ok(bytes) = std::fs::read(&candidate) {
                if let Some(offset) = parse_tzif_offset(&bytes, unix_secs) {
                    return offset;
                }
            }
            if let Some(offset) = parse_simple_posix_tz_offset(spec) {
                return offset;
            }
        }
    }
    if let Ok(bytes) = std::fs::read("/etc/localtime") {
        if let Some(offset) = parse_tzif_offset(&bytes, unix_secs) {
            return offset;
        }
    }
    0
}

fn parse_simple_posix_tz_offset(spec: &str) -> Option<i64> {
    // Handle fixed POSIX TZ strings without DST rules like `CST-8` or `EST+5:00`.
    let mut chars = spec.chars().peekable();
    if chars.peek() == Some(&'<') {
        chars.next();
        for ch in chars.by_ref() {
            if ch == '>' {
                break;
            }
        }
    } else {
        while chars.peek().is_some_and(|ch| ch.is_ascii_alphabetic()) {
            chars.next();
        }
    }
    let rest: String = chars.collect();
    if rest.is_empty() || rest.contains(',') {
        return None;
    }
    // POSIX TZ sign is inverted: negative means east of UTC (`CST-8` == +08:00).
    let (sign, digits) = if let Some(r) = rest.strip_prefix('-') {
        (1i64, r)
    } else if let Some(r) = rest.strip_prefix('+') {
        (-1i64, r)
    } else {
        (-1i64, rest.as_str())
    };
    let mut parts = digits.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let mins: i64 = parts.next().map(|s| s.parse().ok()).unwrap_or(Some(0))?;
    let secs: i64 = parts.next().map(|s| s.parse().ok()).unwrap_or(Some(0))?;
    if parts.next().is_some() {
        return None;
    }
    Some(sign * (hours * 3_600 + mins * 60 + secs))
}

fn read_be_u32(data: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_be_i32(data: &[u8], offset: usize) -> Option<i32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(i32::from_be_bytes(slice))
}

fn read_be_i64(data: &[u8], offset: usize) -> Option<i64> {
    let slice: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(i64::from_be_bytes(slice))
}

fn parse_tzif_offset(data: &[u8], unix_secs: i64) -> Option<i64> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let isutcnt = read_be_u32(data, 20)? as usize;
    let isstdcnt = read_be_u32(data, 24)? as usize;
    let leapcnt = read_be_u32(data, 28)? as usize;
    let timecnt = read_be_u32(data, 32)? as usize;
    let typecnt = read_be_u32(data, 36)? as usize;
    let charcnt = read_be_u32(data, 40)? as usize;

    let (base, is_64, timecnt, typecnt) = if version >= b'2' {
        let v1_body = timecnt
            .checked_mul(5)?
            .checked_add(typecnt.checked_mul(6)?)?
            .checked_add(charcnt)?
            .checked_add(leapcnt.checked_mul(8)?)?
            .checked_add(isstdcnt)?
            .checked_add(isutcnt)?;
        let h2 = 44usize.checked_add(v1_body)?;
        if data.get(h2..h2 + 4) != Some(b"TZif") || data.len() < h2 + 44 {
            return None;
        }
        let t2 = read_be_u32(data, h2 + 32)? as usize;
        let ty2 = read_be_u32(data, h2 + 36)? as usize;
        (h2 + 44, true, t2, ty2)
    } else {
        (44, false, timecnt, typecnt)
    };

    if typecnt == 0 {
        return None;
    }
    let time_size = if is_64 { 8 } else { 4 };
    let transitions_bytes = timecnt.checked_mul(time_size)?;
    let types_offset = base.checked_add(transitions_bytes)?;
    let ttinfo_offset = types_offset.checked_add(timecnt)?;
    if data.len() < ttinfo_offset.checked_add(typecnt.checked_mul(6)?)? {
        return None;
    }

    let type_index = if timecnt == 0 {
        0usize
    } else {
        // Binary search for the last transition <= unix_secs.
        let mut lo = 0usize;
        let mut hi = timecnt;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let ts = if is_64 {
                read_be_i64(data, base + mid * 8)?
            } else {
                i64::from(read_be_i32(data, base + mid * 4)?)
            };
            if ts <= unix_secs {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            0usize
        } else {
            usize::from(*data.get(types_offset + lo - 1)?)
        }
    };
    if type_index >= typecnt {
        return None;
    }
    let gmtoff = read_be_i32(data, ttinfo_offset + type_index * 6)?;
    Some(i64::from(gmtoff))
}

/// Read persisted UTC, numeric-offset, or historical server-local timestamps.
/// A repeated local time uses its later occurrence so a timer cannot run early.
pub fn parse_timestamp_millis(value: &str) -> Option<u64> {
    parse_with_offset(value, local_utc_offset_seconds)
}

pub fn format_timestamp_millis(millis: u64) -> String {
    let mut utc = format_utc_iso8601((millis / 1000) as i64);
    utc.pop();
    format!("{utc}.{:03}Z", millis % 1000)
}

fn parse_with_offset(value: &str, local_offset: impl Fn(i64) -> i64) -> Option<u64> {
    let field = |start, end| {
        let text: &str = value.get(start..end)?;
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse::<i64>().ok())
            .flatten()
    };
    let delimiters = value.as_bytes();
    if delimiters.get(4) != Some(&b'-')
        || delimiters.get(7) != Some(&b'-')
        || !matches!(delimiters.get(10), Some(b'T' | b' '))
        || delimiters.get(13) != Some(&b':')
        || delimiters.get(16) != Some(&b':')
    {
        return None;
    }
    let year = field(0, 4)?;
    let month = field(5, 7)?;
    let day = field(8, 10)?;
    let hour = field(11, 13)?;
    let minute = field(14, 16)?;
    let second = field(17, 19)?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let end_of_month = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if !(1..=end_of_month).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year.rem_euclid(400);
    let month_of_year = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_of_year + 2) / 5 + day - 1;
    let days = era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100
        + day_of_year
        - 719_468;
    let civil = days * 86_400 + hour * 3_600 + minute * 60 + second;
    let mut suffix = value.get(19..)?;
    let mut millis = 0;
    if let Some(fraction) = suffix.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let first = digits.min(3);
        millis = fraction[..first].parse::<i64>().ok()? * 10i64.pow((3 - first) as u32);
        millis += i64::from(
            fraction.as_bytes()[first..digits]
                .iter()
                .any(|b| *b != b'0'),
        );
        suffix = &fraction[digits..];
    }
    let utc = match suffix.as_bytes() {
        b"Z" => civil,
        b"" => [civil - 86_400, civil, civil + 86_400]
            .into_iter()
            .map(|sample| civil - local_offset(sample))
            .filter(|candidate| candidate + local_offset(*candidate) == civil)
            .max()?,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2]
            if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit) =>
        {
            let hours = i64::from((h1 - b'0') * 10 + h2 - b'0');
            let minutes = i64::from((m1 - b'0') * 10 + m2 - b'0');
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = hours * 3_600 + minutes * 60;
            civil + if *sign == b'+' { -offset } else { offset }
        }
        _ => return None,
    };
    u64::try_from(utc * 1_000 + millis).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_tz_offset_parser_handles_east_and_west() {
        assert_eq!(parse_simple_posix_tz_offset("CST-8"), Some(28_800));
        assert_eq!(parse_simple_posix_tz_offset("EST+5"), Some(-18_000));
        assert_eq!(parse_simple_posix_tz_offset("IST-5:30"), Some(19_800));
    }

    #[test]
    fn parses_explicit_and_legacy_timer_clocks() {
        let utc = parse_with_offset("2026-12-04T01:02:03Z", |_| 0).unwrap();
        assert_eq!(
            parse_with_offset("2026-12-04T09:02:03.000001+08:00", |_| 0),
            Some(utc + 1)
        );
        assert_eq!(
            parse_with_offset("2026-12-04T09:02:03", |_| 28_800),
            Some(utc)
        );
        assert!(parse_with_offset("2026-02-29T00:00:00Z", |_| 0).is_none());
    }

    #[test]
    fn millisecond_round_trip_is_identity_and_sub_ms_never_rounds_down() {
        // Millisecond-aligned instants survive format -> parse exactly.
        for millis in [0u64, 1, 999, 1_700_000_000_123, 4_102_444_800_000] {
            let text = format_timestamp_millis(millis);
            assert_eq!(
                parse_with_offset(&text, |_| 0),
                Some(millis),
                "round trip via {text}"
            );
        }
        // Sub-millisecond remainders round UP (a timer must never fire
        // before the persisted instant), never down to the truncated ms.
        let base = parse_with_offset("2026-12-04T01:02:03Z", |_| 0).unwrap();
        assert_eq!(
            parse_with_offset("2026-12-04T01:02:03.0009Z", |_| 0),
            Some(base + 1)
        );
        assert_eq!(
            parse_with_offset("2026-12-04T01:02:03.0019Z", |_| 0),
            Some(base + 2)
        );
        assert_eq!(
            parse_with_offset("2026-12-04T01:02:03.0010Z", |_| 0),
            Some(base + 1),
            "exact millisecond fractions stay exact"
        );
        assert_eq!(
            parse_with_offset("2026-12-04T01:02:03.0000Z", |_| 0),
            Some(base)
        );
        // Impossible fields are rejected rather than normalized.
        for bad in [
            "2026-13-04T01:02:03Z",
            "2026-12-32T01:02:03Z",
            "2026-12-04T24:02:03Z",
            "2026-12-04T01:60:03Z",
            "2026-12-04T01:02:60Z",
            "2026-12-04T01:02:03+25:00",
            "2026-12-04T01:02:03.",
            "04-12-2026T01:02:03Z",
        ] {
            assert!(parse_with_offset(bad, |_| 0).is_none(), "must reject {bad}");
        }
    }
}
