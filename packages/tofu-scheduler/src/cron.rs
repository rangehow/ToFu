//! Cron parsing, matching and description, ported from
//! `lib/scheduler/cron.py`.
//!
//! `next_cron_run` stays Python because it walks `datetime` values; it calls
//! the native matcher. Validation stays Python because it returns frozensets.

use std::collections::BTreeSet;

pub fn parse_field(field: &str, minimum: i32, maximum: i32) -> Result<BTreeSet<i32>, String> {
    let mut values = BTreeSet::new();
    for raw in field.split(',') {
        let part = raw.trim();
        if part == "*" {
            values.extend(minimum..=maximum);
        } else if let Some(step) = part.strip_prefix("*/") {
            let step = step
                .parse::<i32>()
                .map_err(|_| "Cron step must be a positive integer".to_owned())?;
            if step == 0 {
                return Err("range() arg 3 must not be zero".to_owned());
            }
            let mut value = minimum;
            if step > 0 {
                while value <= maximum {
                    values.insert(value);
                    value += step;
                }
            }
        } else if part.contains('-') {
            let mut pieces = part.split('/');
            let range_part = pieces.next().unwrap_or("");
            let step = match pieces.next() {
                Some(step) => step
                    .parse::<i32>()
                    .map_err(|_| "Cron step must be a positive integer".to_owned())?,
                None => 1,
            };
            let mut numbers = range_part.split('-');
            let start = numbers
                .next()
                .unwrap_or("")
                .parse::<i32>()
                .map_err(|_| format!("Cron field must stay within {minimum}..{maximum}"))?;
            let end = numbers
                .next()
                .unwrap_or("")
                .parse::<i32>()
                .map_err(|_| format!("Cron field must stay within {minimum}..{maximum}"))?;
            if step == 0 {
                return Err("range() arg 3 must not be zero".to_owned());
            }
            let mut value = start;
            if step > 0 {
                while value <= end {
                    values.insert(value);
                    value += step;
                }
            } else {
                while value > end {
                    values.insert(value);
                    value += step;
                }
            }
        } else {
            values.insert(
                part.parse::<i32>()
                    .map_err(|_| format!("Cron field must stay within {minimum}..{maximum}"))?,
            );
        }
    }
    Ok(values)
}

fn fields(expression: &str) -> Result<Vec<&str>, String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Invalid cron expression (need 5 fields): {expression}"
        ));
    }
    Ok(fields)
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
    let fields = fields(expression)?;
    let minute_set = parse_field(fields[0], 0, 59)?;
    let hour_set = parse_field(fields[1], 0, 23)?;
    let day_set = parse_field(fields[2], 1, 31)?;
    let month_set = parse_field(fields[3], 1, 12)?;
    let dow_set = parse_field(fields[4], 0, 6)?;
    Ok(minute_set.contains(&minute)
        && hour_set.contains(&hour)
        && day_set.contains(&day)
        && month_set.contains(&month)
        && python_weekdays(&dow_set).contains(&weekday))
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
    } else if dow != "*" {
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
    } else if hour != "*" && minute != "*" && !minute.starts_with("*/") {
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
        assert!(parse_field("*/0", 0, 59).is_err());
        assert!(parse_field("x", 0, 59).is_err());
    }

    #[test]
    fn matching_uses_python_weekday_and_cron_sunday() {
        // 2026-11-30 is a Monday.
        assert!(cron_matches_fields("30 9 * * 1", 30, 9, 30, 11, 0).unwrap());
        assert!(cron_matches_fields("30 9 * * 0", 30, 9, 30, 11, 6).unwrap());
        assert!(!cron_matches_fields("30 9 * * 1", 30, 9, 30, 11, 1).unwrap());
        assert!(cron_matches_fields("*/5 * * * *", 5, 0, 1, 1, 3).unwrap());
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
}
