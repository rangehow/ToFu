//! Pure scheduler-manager validation helpers, ported from
//! `lib/scheduler/manager.py`.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Weekday};

use crate::cron::{cron_matches_fields, parse_field};

pub const SCHEDULABLE_TASK_TYPES: [&str; 4] = ["command", "python", "prompt", "agent"];
pub const CODE_EXEC_TASK_TYPES: [&str; 2] = ["command", "python"];

pub fn claim_column(task_type: Option<&str>) -> &'static str {
    if task_type == Some("agent") {
        "last_poll_at"
    } else {
        "last_run"
    }
}

pub fn owner_user_id(value: &str) -> Result<i64, String> {
    let owner: i64 = value
        .trim()
        .parse()
        .map_err(|_| "scheduled task is missing a numeric owner".to_owned())?;
    if owner < 1 {
        return Err("scheduled task owner must be positive".to_owned());
    }
    Ok(owner)
}

pub fn require_agent_command(command: &str) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err(
            "task_type='agent' requires a non-empty command: it is the instruction the agent \
             executes when ready (condition_command only decides when), so an agent without one \
             could never act."
                .to_owned(),
        );
    }
    Ok(())
}

pub fn require_code_exec_allowed(task_type: &str, allow_code_exec: bool) -> Result<(), String> {
    if CODE_EXEC_TASK_TYPES.contains(&task_type) && !allow_code_exec {
        return Err(format!(
            "task_type='{task_type}' is disabled on this deployment \
             (SCHEDULER_ALLOW_CODE_EXEC is off). Use task_type='prompt' or 'agent' for \
             LLM-driven tasks."
        ));
    }
    Ok(())
}

pub fn require_schedulable_type_change(
    current_type: &str,
    new_type: &str,
    allow_code_exec: bool,
) -> Result<(), String> {
    if !SCHEDULABLE_TASK_TYPES.contains(&current_type)
        || !SCHEDULABLE_TASK_TYPES.contains(&new_type)
    {
        return Err(format!(
            "task_type cannot change from '{current_type}' to '{new_type}': only {} are \
             interchangeable; built-in and service tasks keep the type their owner created.",
            SCHEDULABLE_TASK_TYPES.join(", ")
        ));
    }
    require_code_exec_allowed(new_type, allow_code_exec)
}

fn weekday_matches(weekday: Weekday, dow: &std::collections::BTreeSet<i32>) -> bool {
    let python = weekday.num_days_from_monday() as i32;
    dow.iter().any(|day| (day - 1).rem_euclid(7) == python)
}

fn day_matches(
    date: NaiveDate,
    days: &std::collections::BTreeSet<i32>,
    months: &std::collections::BTreeSet<i32>,
    dow: &std::collections::BTreeSet<i32>,
) -> bool {
    months.contains(&(date.month() as i32))
        && days.contains(&(date.day() as i32))
        && weekday_matches(date.weekday(), dow)
}

pub fn next_cron_run_naive(
    expression: &str,
    from: NaiveDateTime,
    max_lookahead_days: i64,
) -> Result<Option<NaiveDateTime>, String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Invalid cron expression (need 5 fields): {expression}"
        ));
    }
    let minutes = parse_field(fields[0], 0, 59)?;
    let hours = parse_field(fields[1], 0, 23)?;
    let days = parse_field(fields[2], 1, 31)?;
    let months = parse_field(fields[3], 1, 12)?;
    let dow = parse_field(fields[4], 0, 6)?;
    let mut current = from
        .with_second(0)
        .and_then(|value| value.with_nanosecond(0))
        .ok_or("invalid cron clock")?
        + Duration::minutes(1);
    let end = current + Duration::days(max_lookahead_days);
    while current < end {
        if !day_matches(current.date(), &days, &months, &dow) {
            let next = current.date().succ_opt().ok_or("cron date overflow")?;
            current = next.and_hms_opt(0, 0, 0).ok_or("cron clock overflow")?;
            continue;
        }
        if minutes.contains(&(current.minute() as i32)) && hours.contains(&(current.hour() as i32))
        {
            return Ok(Some(current));
        }
        current += Duration::minutes(1);
    }
    Ok(None)
}

/// `validate_schedule`'s cron branch; the `once:` branch stays Python.
pub fn validate_cron_schedule(
    expression: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
) -> Result<(), String> {
    // Mirror the oracle's first cron_matches parse before the bounded walk.
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Invalid cron expression (need 5 fields): {expression}"
        ));
    }
    cron_matches_fields(
        expression,
        minute as i32,
        hour as i32,
        day as i32,
        month as i32,
        0,
    )?;
    let now = NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(hour, minute, 0))
        .ok_or("invalid cron clock")?;
    match next_cron_run_naive(expression, now, 366)? {
        Some(_) => Ok(()),
        None => Err(format!(
            "Cron expression '{expression}' does not match any date in the next year — check \
             the day-of-month / month fields."
        )),
    }
}

/// Stable command identity of one Watchdog review occurrence.
///
/// A retry of the same scheduler occurrence passes the same `occurrence`, so
/// the conversation command service replays the first Turn instead of opening
/// another one; the next cron point passes a different occurrence.
pub fn watchdog_review_command_id(owner: i64, task_id: &str, occurrence: &str) -> String {
    use sha2::{Digest, Sha256};

    let identity = serde_json::json!([owner, task_id, occurrence]).to_string();
    let mut hasher = Sha256::new();
    hasher.update(identity.as_bytes());
    format!("router-watchdog-review:{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_column_follows_the_task_lane() {
        assert_eq!(claim_column(Some("agent")), "last_poll_at");
        assert_eq!(claim_column(Some("prompt")), "last_run");
        assert_eq!(claim_column(None), "last_run");
    }

    #[test]
    fn owner_and_command_validation_match_python() {
        assert_eq!(owner_user_id("7"), Ok(7));
        assert!(owner_user_id("0").is_err());
        assert!(owner_user_id("x").is_err());
        assert!(require_agent_command("  ").is_err());
        assert!(require_agent_command("do work").is_ok());
    }

    #[test]
    fn type_changes_require_schedulable_types_and_code_permission() {
        assert!(require_schedulable_type_change("prompt", "agent", false).is_ok());
        assert!(require_schedulable_type_change("command", "python", false).is_err());
        assert!(require_schedulable_type_change("command", "python", true).is_ok());
        assert!(require_schedulable_type_change("project_wake", "prompt", true).is_err());
    }

    #[test]
    fn cron_validation_finds_the_next_run_or_rejects_impossible_dates() {
        assert!(validate_cron_schedule("*/5 * * * *", 2026, 11, 30, 9, 0).is_ok());
        assert!(validate_cron_schedule("0 0 31 2 *", 2026, 1, 1, 0, 0).is_err());
    }

    #[test]
    fn watchdog_review_command_id_is_stable_for_one_occurrence() {
        let first = watchdog_review_command_id(7, "review-task", "2026-12-01T23:07");
        let retry = watchdog_review_command_id(7, "review-task", "2026-12-01T23:07");
        assert_eq!(first, retry);
        assert!(first.starts_with("router-watchdog-review:"));
        assert_eq!(first.rsplit(':').next().unwrap().len(), 64);
    }

    #[test]
    fn watchdog_review_command_id_changes_at_the_next_occurrence() {
        assert_ne!(
            watchdog_review_command_id(7, "review-task", "2026-12-01T23:07"),
            watchdog_review_command_id(7, "review-task", "2026-12-01T23:37")
        );
        assert_ne!(
            watchdog_review_command_id(7, "review-task", "2026-12-01T23:07"),
            watchdog_review_command_id(8, "review-task", "2026-12-01T23:07")
        );
    }
}
