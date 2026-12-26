//! Timezone-aware automation calendar validation and UTC slot queries.

use std::collections::BTreeSet;
use std::str::FromStr;

use chrono::{DateTime, Datelike, LocalResult, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

use crate::cron::{parse_cron_fields, validate_cron_expression};

pub type UtcParts = (i32, u32, u32, u32, u32, u32, u32);

pub const CALENDAR_CYCLE_YEARS: i32 = 400;
pub const MIN_YEAR: i32 = 1;
pub const MAX_YEAR: i32 = 9999;

#[derive(Clone, Debug)]
pub struct CalendarFields {
    pub minutes: BTreeSet<i32>,
    pub hours: BTreeSet<i32>,
    pub days: BTreeSet<i32>,
    pub months: BTreeSet<i32>,
    pub weekdays: BTreeSet<i32>,
}

pub fn parse_calendar(expression: &str) -> Result<CalendarFields, String> {
    let [minutes, hours, days, months, weekdays] = parse_cron_fields(expression)?;
    Ok(CalendarFields {
        minutes,
        hours,
        days,
        months,
        weekdays,
    })
}

/// Validate both the IANA timezone and five-field cron expression, rejecting
/// impossible month/day combinations such as Feb 31 or Apr 31.
pub fn validate_calendar_schedule(
    expression: &str,
    timezone: &str,
) -> Result<CalendarFields, String> {
    let _zone = parse_zone(timezone)?;
    let [minutes, hours, days, months, weekdays] = validate_cron_expression(expression)?;
    let has_possible_date = months.iter().any(|&month| {
        days.iter()
            .any(|&day| day as u32 <= month_days(2000, month as u32))
    });
    if !has_possible_date {
        return Err("Cron expression selects no possible calendar date".to_owned());
    }
    let fields = CalendarFields {
        minutes,
        hours,
        days,
        months,
        weekdays,
    };
    // Verify at least one real wall-clock occurrence exists in `zone`, rejecting
    // schedules pinned solely to nonexistent DST spring-forward gaps. Check the
    // 13-year window 2024..=2036 first (covers every non-Feb-29 month/day/weekday
    // combination within active IANA DST transition tables), falling back to a
    // full 400-year cycle only when no calendar date occurs in that window (e.g.
    // a specific Feb 29 weekday).
    let mut saw_window_date = false;
    let mut saw_valid_slot = false;
    let window_start = NaiveDate::from_ymd_opt(2024, 1, 1)
        .ok_or_else(|| "invalid calendar validation anchor".to_owned())?;
    let window_end = NaiveDate::from_ymd_opt(2036, 12, 31)
        .ok_or_else(|| "invalid calendar validation anchor".to_owned())?;
    fields.visit_dates(window_start, true, |day| {
        if day > window_end {
            return false;
        }
        saw_window_date = true;
        if !fields.slots(day, _zone).is_empty() {
            saw_valid_slot = true;
            return false;
        }
        true
    });
    if saw_window_date {
        if !saw_valid_slot {
            return Err(format!(
                "Cron expression selects no valid wall-clock occurrence in timezone {timezone}"
            ));
        }
    } else {
        let probe_start = Utc
            .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
            .single()
            .ok_or_else(|| "invalid calendar validation anchor".to_owned())?;
        if fields.nearest(probe_start, _zone, true).is_none() {
            return Err(format!(
                "Cron expression selects no valid wall-clock occurrence in timezone {timezone}"
            ));
        }
    }
    Ok(fields)
}

pub fn parse_zone(name: &str) -> Result<Tz, String> {
    Tz::from_str(name).map_err(|_| format!("unknown timezone: {name}"))
}

fn month_days(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        let Some(next_year) = year.checked_add(1) else {
            return 0;
        };
        (next_year, 1)
    } else {
        (year, month.saturating_add(1))
    };
    let (Some(first), Some(next)) = (
        NaiveDate::from_ymd_opt(year, month, 1),
        NaiveDate::from_ymd_opt(next_year, next_month, 1),
    ) else {
        return 0;
    };
    u32::try_from((next - first).num_days()).unwrap_or(0)
}

impl CalendarFields {
    fn python_weekdays(&self) -> BTreeSet<i32> {
        self.weekdays
            .iter()
            .map(|day| (day - 1).rem_euclid(7))
            .collect()
    }

    fn visit_dates(
        &self,
        start: NaiveDate,
        forward: bool,
        mut visit: impl FnMut(NaiveDate) -> bool,
    ) {
        let years: Vec<i32> = if forward {
            (start.year()..=MAX_YEAR.min(start.year() + CALENDAR_CYCLE_YEARS)).collect()
        } else {
            (MIN_YEAR.max(start.year() - CALENDAR_CYCLE_YEARS)..=start.year())
                .rev()
                .collect()
        };
        let mut months: Vec<i32> = self.months.iter().copied().collect();
        let mut days: Vec<i32> = self.days.iter().copied().collect();
        if !forward {
            months.reverse();
            days.reverse();
        }
        let weekdays = self.python_weekdays();
        for year in years {
            for month in &months {
                let last_day = month_days(year, *month as u32);
                for day in &days {
                    if *day < 1 || *day as u32 > last_day {
                        continue;
                    }
                    let Some(candidate) = NaiveDate::from_ymd_opt(year, *month as u32, *day as u32)
                    else {
                        continue;
                    };
                    if !weekdays.contains(&(candidate.weekday().num_days_from_monday() as i32)) {
                        continue;
                    }
                    if ((forward && candidate >= start) || (!forward && candidate <= start))
                        && !visit(candidate)
                    {
                        return;
                    }
                }
            }
        }
    }

    fn slots(&self, day: NaiveDate, zone: Tz) -> Vec<DateTime<Utc>> {
        let mut out = Vec::new();
        for hour in &self.hours {
            for minute in &self.minutes {
                let Some(wall) = day.and_hms_opt(*hour as u32, *minute as u32, 0) else {
                    continue;
                };
                match zone.from_local_datetime(&wall) {
                    LocalResult::Single(local) => {
                        if local.with_timezone(&zone).naive_local() == wall {
                            out.push(local.with_timezone(&Utc));
                        }
                    }
                    LocalResult::Ambiguous(first, second) => {
                        if first.offset() != second.offset() {
                            for local in [first, second] {
                                if local.with_timezone(&zone).naive_local() == wall {
                                    out.push(local.with_timezone(&Utc));
                                }
                            }
                        } else if first.with_timezone(&zone).naive_local() == wall {
                            out.push(first.with_timezone(&Utc));
                        }
                    }
                    LocalResult::None => {}
                }
            }
        }
        out
    }

    fn nearest(&self, boundary: DateTime<Utc>, zone: Tz, forward: bool) -> Option<DateTime<Utc>> {
        if !(MIN_YEAR..=MAX_YEAR).contains(&boundary.year()) {
            return None;
        }
        let boundary_date = boundary.date_naive();
        let start = if forward {
            boundary_date.pred_opt().unwrap_or(boundary_date)
        } else {
            boundary_date.succ_opt().unwrap_or(boundary_date)
        };
        let min_date = NaiveDate::from_ymd_opt(MIN_YEAR, 1, 1)?;
        let max_date = NaiveDate::from_ymd_opt(MAX_YEAR, 12, 31)?;
        let start = start.max(min_date).min(max_date);
        let mut best: Option<DateTime<Utc>> = None;
        self.visit_dates(start, forward, |day| {
            if let Some(best) = best {
                let best_ordinal = best.date_naive().num_days_from_ce();
                let day_ordinal = day.num_days_from_ce();
                if (forward && day_ordinal > best_ordinal + 1)
                    || (!forward && day_ordinal < best_ordinal - 1)
                {
                    return false;
                }
            }
            for slot in self.slots(day, zone) {
                let eligible = if forward {
                    slot > boundary
                } else {
                    slot <= boundary
                };
                if !eligible {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some(current) => {
                        if forward {
                            slot < current
                        } else {
                            slot > current
                        }
                    }
                };
                if better {
                    best = Some(slot);
                }
            }
            true
        });
        best
    }

    /// Return the first UTC slot strictly after a Unix millisecond timestamp.
    pub fn next_after_ms(&self, zone: Tz, clock_ms: i64) -> Result<Option<i64>, String> {
        let clock = DateTime::from_timestamp_millis(clock_ms).ok_or("invalid UTC clock")?;
        if !(MIN_YEAR..=MAX_YEAR).contains(&clock.year()) {
            return Err("UTC clock year out of supported range 1..=9999".to_owned());
        }
        Ok(self
            .nearest(clock, zone, true)
            .filter(|slot| (MIN_YEAR..=MAX_YEAR).contains(&slot.year()))
            .map(|slot| slot.timestamp_millis()))
    }

    /// Select one occurrence from an interval under the definition’s catch-up policy.
    pub fn due_slot_ms(
        &self,
        zone: Tz,
        after_ms: i64,
        through_ms: i64,
        catch_up: &str,
    ) -> Result<Option<i64>, String> {
        let after = DateTime::from_timestamp_millis(after_ms).ok_or("invalid UTC clock")?;
        let through = DateTime::from_timestamp_millis(through_ms).ok_or("invalid UTC clock")?;
        if !(MIN_YEAR..=MAX_YEAR).contains(&after.year())
            || !(MIN_YEAR..=MAX_YEAR).contains(&through.year())
        {
            return Err("UTC clock year out of supported range 1..=9999".to_owned());
        }
        Ok(self
            .select_due(zone, after, through, catch_up)?
            .map(|slot| slot.timestamp_millis()))
    }

    fn select_due(
        &self,
        zone: Tz,
        after: DateTime<Utc>,
        through: DateTime<Utc>,
        catch_up: &str,
    ) -> Result<Option<DateTime<Utc>>, String> {
        if !matches!(catch_up, "skip" | "latest") {
            return Err("Unsupported automation catch-up policy".into());
        }
        if through < after {
            return Err("Calendar interval regressed".into());
        }
        Ok(self
            .nearest(through, zone, false)
            .filter(|slot| (MIN_YEAR..=MAX_YEAR).contains(&slot.year()))
            .filter(|slot| {
                *slot > after
                    && (catch_up == "latest"
                        || slot.timestamp().div_euclid(60) == through.timestamp().div_euclid(60))
            }))
    }
}

fn utc_from_parts(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    microsecond: u32,
) -> Result<DateTime<Utc>, String> {
    if !(MIN_YEAR..=MAX_YEAR).contains(&year) {
        return Err("UTC clock year out of supported range 1..=9999".to_owned());
    }
    let date = NaiveDate::from_ymd_opt(year, month, day).ok_or("invalid UTC date")?;
    let naive = date
        .and_hms_micro_opt(hour, minute, second, microsecond)
        .ok_or("invalid UTC time")?;
    Ok(Utc.from_utc_datetime(&naive))
}

fn parts(value: DateTime<Utc>) -> Option<UtcParts> {
    if !(MIN_YEAR..=MAX_YEAR).contains(&value.year()) {
        return None;
    }
    Some((
        value.year(),
        value.month(),
        value.day(),
        value.hour(),
        value.minute(),
        value.second(),
        value.nanosecond() / 1_000,
    ))
}

pub fn next_after(
    expression: &str,
    timezone: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    microsecond: u32,
) -> Result<Option<UtcParts>, String> {
    let fields = parse_calendar(expression)?;
    let zone = parse_zone(timezone)?;
    let clock = utc_from_parts(year, month, day, hour, minute, second, microsecond)?;
    Ok(fields.nearest(clock, zone, true).and_then(parts))
}

pub fn latest_between(
    expression: &str,
    timezone: &str,
    after: UtcParts,
    through: UtcParts,
) -> Result<Option<UtcParts>, String> {
    let fields = parse_calendar(expression)?;
    let zone = parse_zone(timezone)?;
    let lower = utc_from_parts(
        after.0, after.1, after.2, after.3, after.4, after.5, after.6,
    )?;
    let upper = utc_from_parts(
        through.0, through.1, through.2, through.3, through.4, through.5, through.6,
    )?;
    if upper < lower {
        return Err("Calendar interval regressed".to_owned());
    }
    if upper == lower {
        return Ok(None);
    }
    Ok(fields
        .nearest(upper, zone, false)
        .filter(|candidate| *candidate > lower)
        .and_then(parts))
}

pub fn due_slot(
    expression: &str,
    timezone: &str,
    after: UtcParts,
    now: UtcParts,
    catch_up: &str,
) -> Result<Option<UtcParts>, String> {
    let fields = parse_calendar(expression)?;
    let zone = parse_zone(timezone)?;
    let lower = utc_from_parts(
        after.0, after.1, after.2, after.3, after.4, after.5, after.6,
    )?;
    let upper = utc_from_parts(now.0, now.1, now.2, now.3, now.4, now.5, now.6)?;
    Ok(fields
        .select_due(zone, lower, upper, catch_up)?
        .and_then(parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(value: &str) -> UtcParts {
        let parsed = DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc);
        parts(parsed).unwrap()
    }

    #[test]
    fn next_slot_and_latest_are_strict_and_upper_inclusive() {
        let start = utc("2026-10-03T03:00:00Z");
        assert_eq!(
            next_after(
                "*/5 * * * *",
                "Asia/Shanghai",
                start.0,
                start.1,
                start.2,
                start.3,
                start.4,
                start.5,
                start.6
            )
            .unwrap(),
            Some(utc("2026-10-03T03:05:00Z"))
        );
        assert_eq!(
            latest_between(
                "*/5 * * * *",
                "Asia/Shanghai",
                start,
                utc("2026-10-03T03:20:00Z")
            )
            .unwrap(),
            Some(utc("2026-10-03T03:20:00Z"))
        );
    }

    #[test]
    fn unix_clock_keeps_distinct_dst_slots_and_cron_day_conjunction() {
        let new_york = parse_zone("America/New_York").unwrap();
        let utc = parse_zone("UTC").unwrap();
        let instant = |month, day, hour, minute| {
            Utc.with_ymd_and_hms(2026, month, day, hour, minute, 0)
                .unwrap()
                .timestamp_millis()
        };
        let fold = validate_calendar_schedule("30 1 * * *", "America/New_York").unwrap();
        let first = instant(11, 1, 5, 30);
        let second = instant(11, 1, 6, 30);
        assert_eq!(
            fold.next_after_ms(new_york, first - 1).unwrap(),
            Some(first)
        );
        assert_eq!(fold.next_after_ms(new_york, first).unwrap(), Some(second));
        assert_eq!(
            fold.due_slot_ms(new_york, first - 1, second + 60_000, "latest")
                .unwrap(),
            Some(second)
        );
        assert_eq!(
            fold.due_slot_ms(new_york, first - 1, second + 60_000, "skip")
                .unwrap(),
            None
        );
        let gap = validate_calendar_schedule("30 2 * * *", "America/New_York").unwrap();
        assert_eq!(
            gap.next_after_ms(new_york, instant(3, 8, 0, 0)).unwrap(),
            Some(instant(3, 9, 6, 30))
        );
        let friday_thirteenth = validate_calendar_schedule("0 9 13 * 5", "UTC").unwrap();
        assert_eq!(
            friday_thirteenth
                .next_after_ms(utc, instant(10, 1, 0, 0))
                .unwrap(),
            Some(instant(11, 13, 9, 0))
        );
    }

    #[test]
    fn dst_gap_and_fold_follow_iana_rules() {
        let before = utc("2026-03-08T00:00:00Z");
        assert_eq!(
            next_after(
                "30 2 * * *",
                "America/New_York",
                before.0,
                before.1,
                before.2,
                before.3,
                before.4,
                before.5,
                before.6
            )
            .unwrap(),
            Some(utc("2026-03-09T06:30:00Z"))
        );
        let first = utc("2026-11-01T05:30:00Z");
        assert_eq!(
            next_after(
                "30 1 * * *",
                "America/New_York",
                first.0,
                first.1,
                first.2,
                first.3,
                first.4,
                first.5,
                first.6
            )
            .unwrap(),
            Some(utc("2026-11-01T06:30:00Z"))
        );
    }

    #[test]
    fn leap_day_and_impossible_dates() {
        let start = utc("2025-03-01T00:00:00Z");
        assert_eq!(
            next_after(
                "0 0 29 2 *",
                "UTC",
                start.0,
                start.1,
                start.2,
                start.3,
                start.4,
                start.5,
                start.6
            )
            .unwrap(),
            Some(utc("2028-02-29T00:00:00Z"))
        );
        assert_eq!(
            validate_calendar_schedule("0 0 31 2 *", "UTC").unwrap_err(),
            "Cron expression selects no possible calendar date"
        );
        assert_eq!(
            validate_calendar_schedule("0 0 31 4,6,9,11 *", "UTC").unwrap_err(),
            "Cron expression selects no possible calendar date"
        );
        assert_eq!(
            validate_calendar_schedule("0 0 29 2 *", "Mars/Phobos").unwrap_err(),
            "unknown timezone: Mars/Phobos"
        );
        let leap = validate_calendar_schedule("0 0 29 2 *", "UTC").unwrap();
        assert_eq!(leap.days, BTreeSet::from([29]));
        assert_eq!(leap.months, BTreeSet::from([2]));
    }

    #[test]
    fn rejects_out_of_range_years_and_leading_plus_or_overlong_calendar_expressions() {
        let fields = parse_calendar("0 9 * * *").unwrap();
        let utc_zone = parse_zone("UTC").unwrap();
        let before_min = Utc
            .with_ymd_and_hms(0, 12, 31, 23, 59, 0)
            .unwrap()
            .timestamp_millis();
        let after_max = Utc
            .with_ymd_and_hms(10_000, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp_millis();
        let valid = Utc
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp_millis();

        assert!(fields.next_after_ms(utc_zone, before_min).is_err());
        assert!(fields.next_after_ms(utc_zone, after_max).is_err());
        assert!(fields
            .due_slot_ms(utc_zone, before_min, valid, "latest")
            .is_err());
        assert!(fields
            .due_slot_ms(utc_zone, valid, after_max, "latest")
            .is_err());
        assert!(next_after("0 9 * * *", "UTC", 0, 6, 1, 0, 0, 0, 0).is_err());
        assert!(next_after("0 9 * * *", "UTC", 10_000, 1, 1, 0, 0, 0, 0).is_err());

        assert!(parse_calendar("+5 9 * * *").is_err());
        assert!(parse_calendar(&format!("{} * * * *", "1,".repeat(90))).is_err());
    }

    #[test]
    fn validate_calendar_schedule_rejects_nonexistent_dst_gap_only_schedule() {
        // In America/New_York, the 2nd Sunday of March (always day 8..=14) springs forward
        // 02:00 -> 03:00 every year, so 02:30 on March 14 Sunday never exists.
        assert!(validate_calendar_schedule("30 2 14 3 0", "America/New_York").is_err());
        // The same expression is valid in UTC (no DST).
        assert!(validate_calendar_schedule("30 2 14 3 0", "UTC").is_ok());
    }
}
