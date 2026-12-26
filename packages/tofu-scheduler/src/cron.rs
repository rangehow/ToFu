//! Cron expression validation, parsing, matching, lookahead and description.
//!
//! Single-path pure-Rust authority for all cron operations across ToFu.

use std::collections::BTreeSet;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Weekday};

pub const CRON_FIELD_BOUNDS: [(i32, i32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 6)];

/// Validate supported five-field cron syntax and return the 5 sorted value sets.
pub fn validate_cron_expression(expression: &str) -> Result<[BTreeSet<i32>; 5], String> {
    if expression.chars().count() > 160 {
        return Err("Cron expression must be a string of at most 160 characters".to_owned());
    }
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != CRON_FIELD_BOUNDS.len() {
        return Err("Cron expression requires five fields".to_owned());
    }
    let mut parsed: Vec<BTreeSet<i32>> = Vec::with_capacity(5);
    for (field, &(minimum, maximum)) in fields.iter().zip(CRON_FIELD_BOUNDS.iter()) {
        for part in field.split(',') {
            let mut slash_iter = part.split('/');
            let base = slash_iter.next().unwrap_or("");
            let steps: Vec<&str> = slash_iter.collect();
            if steps.len() > 1
                || (!steps.is_empty()
                    && (steps[0].is_empty()
                        || !steps[0].chars().all(|c| c.is_ascii_digit())
                        || steps[0].parse::<i64>().unwrap_or(0) <= 0))
            {
                return Err("Cron step must be a positive integer".to_owned());
            }
            if base == "*" {
                continue;
            }
            let numbers: Vec<&str> = base.split('-').collect();
            let invalid_numbers = numbers.len() > 2
                || numbers
                    .iter()
                    .any(|n| n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()))
                || numbers.iter().any(|n| {
                    let val = n.parse::<i64>().unwrap_or(-1);
                    val < i64::from(minimum) || val > i64::from(maximum)
                })
                || (numbers.len() == 2
                    && numbers[0].parse::<i64>().unwrap_or(0)
                        > numbers[1].parse::<i64>().unwrap_or(0))
                || (!steps.is_empty() && numbers.len() != 2);
            if invalid_numbers {
                return Err(format!("Cron field must stay within {minimum}..{maximum}"));
            }
        }
        let values = parse_field(field, minimum, maximum)?;
        if values.is_empty() {
            return Err("Cron field must select at least one value".to_owned());
        }
        parsed.push(values);
    }
    Ok([
        parsed[0].clone(),
        parsed[1].clone(),
        parsed[2].clone(),
        parsed[3].clone(),
        parsed[4].clone(),
    ])
}

fn parse_ascii_nonneg_i32(raw: &str) -> Option<i32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i32>().ok()
}

pub fn parse_field(field: &str, minimum: i32, maximum: i32) -> Result<BTreeSet<i32>, String> {
    if minimum > maximum {
        return Err(format!("Cron field must stay within {minimum}..{maximum}"));
    }
    let mut values = BTreeSet::new();
    for raw in field.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            return Err(format!("Cron field must stay within {minimum}..{maximum}"));
        }
        if part == "*" {
            values.extend(minimum..=maximum);
        } else if let Some(step_raw) = part.strip_prefix("*/") {
            let step = parse_ascii_nonneg_i32(step_raw)
                .ok_or_else(|| "Cron step must be a positive integer".to_owned())?;
            if step == 0 {
                return Err("range() arg 3 must not be zero".to_owned());
            }
            let mut value = minimum;
            while value <= maximum {
                values.insert(value);
                match value.checked_add(step) {
                    Some(next) => value = next,
                    None => break,
                }
            }
        } else if part.contains('-') {
            let mut pieces = part.split('/');
            let range_part = pieces.next().unwrap_or("");
            let step = match pieces.next() {
                Some(step_raw) => parse_ascii_nonneg_i32(step_raw)
                    .ok_or_else(|| "Cron step must be a positive integer".to_owned())?,
                None => 1,
            };
            if pieces.next().is_some() {
                return Err("Cron step must be a positive integer".to_owned());
            }
            if step == 0 {
                return Err("range() arg 3 must not be zero".to_owned());
            }
            let mut numbers = range_part.split('-');
            let start = parse_ascii_nonneg_i32(numbers.next().unwrap_or(""))
                .ok_or_else(|| format!("Cron field must stay within {minimum}..{maximum}"))?;
            let end = parse_ascii_nonneg_i32(numbers.next().unwrap_or(""))
                .ok_or_else(|| format!("Cron field must stay within {minimum}..{maximum}"))?;
            if numbers.next().is_some()
                || start < minimum
                || start > maximum
                || end < minimum
                || end > maximum
                || start > end
            {
                return Err(format!("Cron field must stay within {minimum}..{maximum}"));
            }
            let mut value = start;
            while value <= end {
                values.insert(value);
                match value.checked_add(step) {
                    Some(next) => value = next,
                    None => break,
                }
            }
        } else {
            let single = parse_ascii_nonneg_i32(part)
                .ok_or_else(|| format!("Cron field must stay within {minimum}..{maximum}"))?;
            if single < minimum || single > maximum {
                return Err(format!("Cron field must stay within {minimum}..{maximum}"));
            }
            values.insert(single);
        }
    }
    Ok(values)
}

fn fields(expression: &str) -> Result<Vec<&str>, String> {
    if expression.chars().count() > 160 {
        return Err("Cron expression must be a string of at most 160 characters".to_owned());
    }
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Invalid cron expression (need 5 fields): {expression}"
        ));
    }
    Ok(fields)
}

pub(crate) fn parse_cron_fields(expression: &str) -> Result<[BTreeSet<i32>; 5], String> {
    let fields = fields(expression)?;
    Ok([
        parse_field(fields[0], 0, 59)?,
        parse_field(fields[1], 0, 23)?,
        parse_field(fields[2], 1, 31)?,
        parse_field(fields[3], 1, 12)?,
        parse_field(fields[4], 0, 6)?,
    ])
}

fn has_possible_calendar_date(days: &BTreeSet<i32>, months: &BTreeSet<i32>) -> bool {
    const MAX_DAYS_PER_MONTH: [i32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    months.iter().any(|&month| {
        (1..=12).contains(&month)
            && days
                .iter()
                .any(|&day| day >= 1 && day <= MAX_DAYS_PER_MONTH[(month - 1) as usize])
    })
}

fn python_weekdays(dow: &BTreeSet<i32>) -> BTreeSet<i32> {
    dow.iter().map(|day| (day - 1).rem_euclid(7)).collect()
}

/// `cron_matches` over one datetime's fields (Python weekday: Monday = 0).
pub fn cron_matches_fields(
    expression: &str,
    minute: i32,
    hour: i32,
    day: i32,
    month: i32,
    weekday: i32,
) -> Result<bool, String> {
    let [minute_set, hour_set, day_set, month_set, dow_set] = parse_cron_fields(expression)?;
    Ok(minute_set.contains(&minute)
        && hour_set.contains(&hour)
        && day_set.contains(&day)
        && month_set.contains(&month)
        && python_weekdays(&dow_set).contains(&weekday))
}

fn weekday_matches(weekday: Weekday, dow: &BTreeSet<i32>) -> bool {
    let python = weekday.num_days_from_monday() as i32;
    dow.iter().any(|day| (day - 1).rem_euclid(7) == python)
}

fn day_matches(
    date: NaiveDate,
    days: &BTreeSet<i32>,
    months: &BTreeSet<i32>,
    dow: &BTreeSet<i32>,
) -> bool {
    months.contains(&(date.month() as i32))
        && days.contains(&(date.day() as i32))
        && weekday_matches(date.weekday(), dow)
}

/// Find the next naive datetime strictly after `from` (rounded down to minute + 1 min)
/// that matches `expression`, within `max_lookahead_days`.
pub fn next_cron_run_naive(
    expression: &str,
    from: NaiveDateTime,
    max_lookahead_days: i64,
) -> Result<Option<NaiveDateTime>, String> {
    let [minutes, hours, days, months, dow] = parse_cron_fields(expression)?;
    if max_lookahead_days <= 0 || !has_possible_calendar_date(&days, &months) {
        return Ok(None);
    }
    let truncated = from
        .with_second(0)
        .and_then(|value| value.with_nanosecond(0))
        .ok_or("invalid cron clock")?;
    let Some(mut current) = truncated.checked_add_signed(Duration::minutes(1)) else {
        return Ok(None);
    };
    let end = Duration::try_days(max_lookahead_days)
        .and_then(|delta| current.checked_add_signed(delta))
        .unwrap_or(NaiveDateTime::MAX);
    while current < end {
        if !day_matches(current.date(), &days, &months, &dow) {
            let Some(next) = current.date().succ_opt() else {
                return Ok(None);
            };
            let Some(next_dt) = next.and_hms_opt(0, 0, 0) else {
                return Ok(None);
            };
            current = next_dt;
            continue;
        }
        if minutes.contains(&(current.minute() as i32)) && hours.contains(&(current.hour() as i32))
        {
            return Ok(Some(current));
        }
        let Some(next) = current.checked_add_signed(Duration::minutes(1)) else {
            return Ok(None);
        };
        current = next;
    }
    Ok(None)
}

pub type CronDateTimeParts = (i32, u32, u32, u32, u32);

pub fn next_cron_run_parts(
    expression: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    max_lookahead_days: i64,
) -> Result<Option<CronDateTimeParts>, String> {
    let from = NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|d| d.and_hms_opt(hour, minute, 0))
        .ok_or("invalid cron clock")?;
    Ok(next_cron_run_naive(expression, from, max_lookahead_days)?
        .map(|dt| (dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute())))
}

/// Find the latest naive datetime at or before `from` (truncated to minute)
/// that matches `expression`, within `max_lookback_days`.
pub fn previous_cron_run_naive(
    expression: &str,
    from: NaiveDateTime,
    max_lookback_days: i64,
) -> Result<Option<NaiveDateTime>, String> {
    let [minutes, hours, days, months, dow] = parse_cron_fields(expression)?;
    if max_lookback_days < 0 || !has_possible_calendar_date(&days, &months) {
        return Ok(None);
    }
    let mut current = from
        .with_second(0)
        .and_then(|value| value.with_nanosecond(0))
        .ok_or("invalid cron clock")?;
    let end = Duration::try_days(max_lookback_days)
        .and_then(|delta| current.checked_sub_signed(delta))
        .unwrap_or(NaiveDateTime::MIN);
    while current >= end {
        if !day_matches(current.date(), &days, &months, &dow) {
            let Some(prev) = current.date().pred_opt() else {
                return Ok(None);
            };
            let Some(prev_dt) = prev.and_hms_opt(23, 59, 0) else {
                return Ok(None);
            };
            current = prev_dt;
            continue;
        }
        if minutes.contains(&(current.minute() as i32)) && hours.contains(&(current.hour() as i32))
        {
            return Ok(Some(current));
        }
        let Some(prev) = current.checked_sub_signed(Duration::minutes(1)) else {
            return Ok(None);
        };
        current = prev;
    }
    Ok(None)
}

pub fn previous_cron_run_parts(
    expression: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    max_lookback_days: i64,
) -> Result<Option<CronDateTimeParts>, String> {
    let from = NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|d| d.and_hms_opt(hour, minute, 0))
        .ok_or("invalid cron clock")?;
    Ok(
        previous_cron_run_naive(expression, from, max_lookback_days)?
            .map(|dt| (dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute())),
    )
}

/// The scheduler occurrence a claim at `(year, month, day, hour, minute)` executes.
///
/// A `once:` row has one occurrence (its schedule string). A cron row's
/// occurrence is the latest matching slot at or before the claim, formatted as
/// `YYYY-MM-DDTHH:MM`, so retries of one occurrence share one command identity.
pub fn scheduled_occurrence_parts(
    schedule: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
) -> Result<String, String> {
    if schedule.starts_with("once:") {
        return Ok(schedule.to_owned());
    }
    let moment = NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|d| d.and_hms_opt(hour, minute, 0))
        .ok_or("invalid cron clock")?;
    // 5-year lookback (1827 days) covers Feb 29 leap-day schedules across a full 4-year cycle.
    let slot = previous_cron_run_naive(schedule, moment, 1827)?.unwrap_or(moment);
    Ok(slot.format("%Y-%m-%dT%H:%M").to_string())
}

const DOW_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

pub fn describe_cron(expression: &str) -> String {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return expression.to_owned();
    }
    let (minute, hour, dom, mon, dow) = (fields[0], fields[1], fields[2], fields[3], fields[4]);
    let mut parts = Vec::new();

    if let Some(step) = minute.strip_prefix("*/") {
        parts.push(if hour == "*" {
            format!("every {step} minutes")
        } else {
            format!("every {step} minutes during hour(s) {hour}")
        });
    } else if minute == "*" {
        parts.push(if hour == "*" {
            "every minute".to_owned()
        } else {
            format!("every minute of hour(s) {hour}")
        });
    } else if hour == "*" {
        parts.push(format!("at minute {minute} of every hour"));
    } else {
        match (parse_field(minute, 0, 59), parse_field(hour, 0, 23)) {
            (Ok(minutes), Ok(hours)) => {
                let minutes: Vec<i32> = minutes.into_iter().collect();
                let hours: Vec<i32> = hours.into_iter().collect();
                let times: Vec<String> = hours
                    .iter()
                    .flat_map(|hour| {
                        minutes
                            .iter()
                            .map(move |minute| format!("{hour:02}:{minute:02}"))
                    })
                    .collect();
                if !times.is_empty() && times.len() <= 8 {
                    parts.push(format!("at {}", times.join(", ")));
                } else if !times.is_empty() {
                    parts.push(format!(
                        "at {} times daily ({}…{})",
                        times.len(),
                        times[0],
                        times[times.len() - 1]
                    ));
                }
            }
            _ => parts.push(format!("at {hour}:{minute:0>2}")),
        }
    }

    if dom != "*" && mon != "*" {
        parts.push(format!("on day {dom} of month {mon}"));
    } else if dom != "*" {
        parts.push(format!("on day {dom} of each month"));
    } else if mon != "*" {
        parts.push(format!("in month {mon}"));
    }

    if dow != "*" {
        if dow == "1-5" {
            parts.push("on weekdays".to_owned());
        } else if dow == "0,6" {
            parts.push("on weekends".to_owned());
        } else {
            let days: Vec<String> = dow
                .split(',')
                .map(|day| {
                    day.trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| DOW_NAMES.get(index).copied())
                        .unwrap_or(day)
                        .to_owned()
                })
                .collect();
            parts.push(format!("on {}", days.join(", ")));
        }
    } else if dom == "*" && mon == "*" && hour != "*" && minute != "*" && !minute.starts_with("*/")
    {
        parts.push("daily".to_owned());
    }

    if parts.is_empty() {
        expression.to_owned()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_parsing_matches_cron_forms() {
        assert_eq!(
            parse_field("*/15", 0, 59).unwrap(),
            BTreeSet::from([0, 15, 30, 45])
        );
        assert_eq!(
            parse_field("1-5/2", 0, 6).unwrap(),
            BTreeSet::from([1, 3, 5])
        );
        assert_eq!(
            parse_field("8,12,18", 0, 23).unwrap(),
            BTreeSet::from([8, 12, 18])
        );
        assert_eq!(
            parse_field("*/0", 0, 59).unwrap_err(),
            "range() arg 3 must not be zero"
        );
        assert_eq!(
            parse_field("x", 0, 59).unwrap_err(),
            "Cron field must stay within 0..59"
        );
        // Reject unbounded OOM ranges, negative steps, extra slashes, and out-of-bounds values.
        assert_eq!(
            parse_field("0-2147483647", 0, 59).unwrap_err(),
            "Cron field must stay within 0..59"
        );
        assert_eq!(
            parse_field("2147483647-0/-1", 0, 59).unwrap_err(),
            "Cron step must be a positive integer"
        );
        assert_eq!(
            parse_field("10-20/-1", 0, 59).unwrap_err(),
            "Cron step must be a positive integer"
        );
        assert_eq!(
            parse_field("*/-5", 0, 59).unwrap_err(),
            "Cron step must be a positive integer"
        );
        assert_eq!(
            parse_field("1-5/2/3", 0, 59).unwrap_err(),
            "Cron step must be a positive integer"
        );
        assert_eq!(
            parse_field("60", 0, 59).unwrap_err(),
            "Cron field must stay within 0..59"
        );
        assert_eq!(
            parse_field("0-59/2147483647", 0, 59).unwrap(),
            BTreeSet::from([0])
        );
    }

    #[test]
    fn validate_cron_expression_enforces_bounds_and_syntax() {
        let fields = validate_cron_expression("*/15 9-17 1,15 * 1-5").unwrap();
        assert_eq!(fields[0], BTreeSet::from([0, 15, 30, 45]));
        assert_eq!(fields[4], BTreeSet::from([1, 2, 3, 4, 5]));
        assert_eq!(
            validate_cron_expression("60 * * * *").unwrap_err(),
            "Cron field must stay within 0..59"
        );
        assert_eq!(
            validate_cron_expression("* 24 * * *").unwrap_err(),
            "Cron field must stay within 0..23"
        );
        assert_eq!(
            validate_cron_expression("*/0 * * * *").unwrap_err(),
            "Cron step must be a positive integer"
        );
        assert_eq!(
            validate_cron_expression("5-1 * * * *").unwrap_err(),
            "Cron field must stay within 0..59"
        );
        assert_eq!(
            validate_cron_expression("* * * *").unwrap_err(),
            "Cron expression requires five fields"
        );
        assert_eq!(
            validate_cron_expression(&"a".repeat(161)).unwrap_err(),
            "Cron expression must be a string of at most 160 characters"
        );
    }

    #[test]
    fn matching_uses_python_weekday_and_cron_sunday() {
        assert!(cron_matches_fields("30 9 * * 1", 30, 9, 30, 11, 0).unwrap());
        assert!(cron_matches_fields("30 9 * * 0", 30, 9, 30, 11, 6).unwrap());
        assert!(!cron_matches_fields("30 9 * * 1", 30, 9, 30, 11, 1).unwrap());
        assert!(cron_matches_fields("*/5 * * * *", 5, 0, 1, 1, 3).unwrap());
    }

    #[test]
    fn next_cron_run_handles_leap_day_and_impossible_date() {
        assert_eq!(
            next_cron_run_parts("*/5 * * * *", 2026, 11, 30, 9, 0, 366).unwrap(),
            Some((2026, 11, 30, 9, 5))
        );
        assert_eq!(
            next_cron_run_parts("0 0 29 2 *", 2025, 3, 1, 0, 0, 1200).unwrap(),
            Some((2028, 2, 29, 0, 0))
        );
        assert_eq!(
            next_cron_run_parts("0 0 31 2 *", 2026, 1, 1, 0, 0, 366).unwrap(),
            None
        );
    }

    #[test]
    fn descriptions_cover_lists_ranges_and_limits() {
        assert_eq!(describe_cron("0 9 * * *"), "at 09:00, daily");
        assert_eq!(
            describe_cron("30 8,12,18 * * *"),
            "at 08:30, 12:30, 18:30, daily"
        );
        assert_eq!(describe_cron("0 9 * * 1-5"), "at 09:00, on weekdays");
        assert_eq!(describe_cron("0 9 * * 0,6"), "at 09:00, on weekends");
        assert_eq!(describe_cron("*/15 * * * *"), "every 15 minutes");
        assert_eq!(
            describe_cron("0 0 1 * *"),
            "at 00:00, on day 1 of each month"
        );
    }

    #[test]
    fn previous_cron_run_and_scheduled_occurrence_match_contract() {
        assert_eq!(
            previous_cron_run_parts("0 9 * * *", 2026, 12, 1, 9, 5, 366).unwrap(),
            Some((2026, 12, 1, 9, 0))
        );
        assert_eq!(
            previous_cron_run_parts("0 9 * * *", 2026, 12, 1, 8, 59, 366).unwrap(),
            Some((2026, 11, 30, 9, 0))
        );
        assert_eq!(
            previous_cron_run_parts("0 0 31 2 *", 2026, 1, 1, 0, 0, 366).unwrap(),
            None
        );
        for minute in [8, 9, 10] {
            assert_eq!(
                scheduled_occurrence_parts("7,37 * * * *", 2026, 12, 1, 23, minute).unwrap(),
                "2026-12-01T23:07"
            );
        }
        assert_eq!(
            scheduled_occurrence_parts("7,37 * * * *", 2026, 12, 1, 23, 36).unwrap(),
            "2026-12-01T23:07"
        );
        assert_eq!(
            scheduled_occurrence_parts("7,37 * * * *", 2026, 12, 1, 23, 37).unwrap(),
            "2026-12-01T23:37"
        );
        assert_eq!(
            scheduled_occurrence_parts("once:2026-12-01 23:30", 2026, 12, 1, 23, 31).unwrap(),
            "once:2026-12-01 23:30"
        );
        // Malformed cron syntax propagates Err instead of fabricating the claim timestamp.
        assert!(scheduled_occurrence_parts("not a cron", 2026, 12, 1, 23, 31).is_err());
        // Feb 29 leap-day lookback succeeds across a full 4-year cycle (>366 days).
        assert_eq!(
            scheduled_occurrence_parts("0 0 29 2 *", 2027, 3, 1, 0, 0).unwrap(),
            "2024-02-29T00:00"
        );
    }

    #[test]
    fn extreme_lookahead_and_datetime_bounds_never_panic_and_reject_leading_plus_and_overlong() {
        let base = NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        assert!(next_cron_run_naive("0 9 * * *", base, i64::MAX)
            .unwrap()
            .is_some());
        assert_eq!(
            next_cron_run_naive("0 0 31 2 *", base, i64::MAX).unwrap(),
            None
        );
        assert_eq!(
            next_cron_run_naive("0 9 * * *", base, i64::MIN).unwrap(),
            None
        );
        assert_eq!(
            next_cron_run_naive("0 9 * * *", NaiveDateTime::MAX, 366).unwrap(),
            None
        );
        assert!(previous_cron_run_naive("0 9 * * *", base, i64::MAX)
            .unwrap()
            .is_some());
        assert_eq!(
            previous_cron_run_naive("0 0 31 2 *", base, i64::MAX).unwrap(),
            None
        );
        assert_eq!(
            previous_cron_run_naive("0 9 * * *", base, i64::MIN).unwrap(),
            None
        );
        assert_eq!(
            previous_cron_run_naive("0 9 * * *", NaiveDateTime::MIN, 366).unwrap(),
            None
        );

        // Leading '+' and overlong expressions are rejected consistently by parse_field & parse_cron_fields.
        assert!(parse_field("+5", 0, 59).is_err());
        assert!(parse_field("*/+5", 0, 59).is_err());
        assert!(parse_field("+1-5", 0, 59).is_err());
        assert!(parse_field("1-+5", 0, 59).is_err());
        assert!(parse_field("1-5/+2", 0, 59).is_err());
        assert!(
            cron_matches_fields(&format!("{} * * * *", "0,".repeat(90)), 0, 0, 1, 1, 0).is_err()
        );
    }

    #[test]
    fn describe_cron_preserves_month_and_dow_clauses() {
        let mon_only = describe_cron("0 9 * 1 *");
        assert!(mon_only.contains("month 1"), "missing month in: {mon_only}");
        let dom_and_dow = describe_cron("0 9 13 * 5");
        assert!(
            dom_and_dow.contains("day 13"),
            "missing dom in: {dom_and_dow}"
        );
        assert!(dom_and_dow.contains("Fri"), "missing dow in: {dom_and_dow}");
    }
}
