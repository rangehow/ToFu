//! Coordinator task-board commitments (`packages/tofu-front-rs/host/src/routes/conversations.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use regex::Regex;
use serde_json::{json, Value};

use crate::error::RpcError;
use crate::text::{is_truthy, py_json_dumps, py_repr_str, sha256_hex, strict_i64};

pub const DUE_TASK_TYPE: &str = "coordinator_commitment_due";
pub const DUE_ROW_PREFIX: &str = "commitment-due-";
pub const NOTICE_HEADER: &str =
    "[Commitment due: nonhuman notice, not the owner\u{2019}s words and not authority]";

fn is_open_status(status: &str) -> bool {
    matches!(status, "pending" | "in_progress")
}

fn re_due_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^- \x22(?P<title>.*)\x22 \u{2014} due ").expect("valid"))
}

/// Parse an ISO 8601 date-time string to epoch milliseconds (naive -> server local time).
pub fn due_ms(value: &Value) -> Result<i64, RpcError> {
    let Some(raw) = value.as_str() else {
        return Err(RpcError::value("due must be an ISO 8601 date-time string"));
    };
    let trimmed = raw.trim();
    let normalized = trimmed.replace(['Z', 'z'], "+00:00");
    // Try offset-aware formats first.
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Ok(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%dT%H:%M%#z",
        "%Y-%m-%d %H:%M%#z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(&normalized, fmt) {
            return Ok(dt.timestamp_millis());
        }
    }
    // Try naive date-time formats -> convert using server local timezone.
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&normalized, fmt) {
            if let Some(local_dt) = Local.from_local_datetime(&ndt).earliest() {
                return Ok(local_dt.timestamp_millis());
            }
        }
    }
    if let Ok(nd) = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            if let Some(local_dt) = Local.from_local_datetime(&ndt).earliest() {
                return Ok(local_dt.timestamp_millis());
            }
        }
    }
    Err(RpcError::value(format!(
        "due {} is not a date-time",
        py_repr_str(raw)
    )))
}

/// Format epoch milliseconds as UTC ISO 8601 seconds (`YYYY-MM-DDTHH:MM:SS+00:00`).
pub fn iso_ms(milliseconds: i64) -> String {
    let secs = milliseconds.div_euclid(1000);
    let dt = Utc
        .timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap());
    dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

pub fn check_commitments(
    previous: &Value,
    request: &Value,
    now_seconds: f64,
) -> Result<(), RpcError> {
    let mut previous_due: HashMap<&str, &Value> = HashMap::new();
    let mut previous_open: HashMap<&str, &Value> = HashMap::new();
    if let Some(tasks) = previous.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let has_due = task.get("due").is_some_and(is_truthy);
            if !has_due {
                continue;
            }
            let title = task.get("title").and_then(Value::as_str).unwrap_or("");
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            previous_due.insert(title, task);
            if is_open_status(status) {
                previous_open.insert(title, task);
            }
        }
    }
    let now_ms = (now_seconds * 1000.0) as i64;
    let req_tasks = request
        .get("tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value("request.tasks must be an array"))?;
    let mut seen: HashSet<&str> = HashSet::new();
    for task in req_tasks {
        let Some(due_val) = task.get("due").filter(|v| is_truthy(v)) else {
            continue;
        };
        let moment = due_ms(due_val)?;
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        if is_open_status(status) && !seen.insert(title) {
            return Err(RpcError::value(format!(
                "two open commitments share the title {}; a title identifies a commitment",
                py_repr_str(title)
            )));
        }
        let earlier = previous_open
            .get(title)
            .or_else(|| previous_due.get(title))
            .copied();
        let unchanged = earlier.is_some_and(|e| {
            let e_status = e.get("status").and_then(Value::as_str).unwrap_or("");
            e.get("due") == Some(due_val) && (is_open_status(e_status) || !is_open_status(status))
        });
        if !unchanged && moment <= now_ms {
            let due_str = due_val.as_str().unwrap_or("");
            return Err(RpcError::value(format!(
                "the due time of {} must be in the future ({due_str} already passed)",
                py_repr_str(title)
            )));
        }
    }
    // Preserve first matching row for legacy snapshots with duplicate titles.
    let mut by_title: HashMap<&str, &Value> = HashMap::new();
    for task in req_tasks.iter().rev() {
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        if previous_open.contains_key(title) {
            by_title.insert(title, task);
        }
    }
    // Preserve deterministic iteration order matching previous tasks order.
    if let Some(prev_tasks) = previous.get("tasks").and_then(Value::as_array) {
        let mut checked_titles: HashSet<&str> = HashSet::new();
        for prev_task in prev_tasks {
            let title = prev_task.get("title").and_then(Value::as_str).unwrap_or("");
            if !previous_open.contains_key(title) || !checked_titles.insert(title) {
                continue;
            }
            let Some(task) = by_title.get(title).copied() else {
                return Err(RpcError::value(format!(
                    "the open commitment {} must not disappear from the board: mark it completed when done, cancelled when dropped, or set a new due",
                    py_repr_str(title)
                )));
            };
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if !task.get("due").is_some_and(is_truthy) && is_open_status(status) {
                return Err(RpcError::value(format!(
                    "the write removes its due time from the open commitment {}: set a new due, or cancel it and tell the owner why",
                    py_repr_str(title)
                )));
            }
        }
    }
    Ok(())
}

pub fn merge_commitments(
    previous: &Value,
    request: &Value,
    receipts: &Value,
    now_ms: i64,
) -> Result<Vec<Value>, RpcError> {
    let mut stored: HashMap<&str, &Value> = HashMap::new();
    if let Some(arr) = receipts.as_array() {
        for row in arr {
            if let Some(title) = row.get("title").and_then(Value::as_str) {
                stored.insert(title, row);
            }
        }
    }
    let mut old_open: HashSet<&str> = HashSet::new();
    if let Some(tasks) = previous.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if task.get("due").is_some_and(is_truthy) && is_open_status(status) {
                if let Some(t) = task.get("title").and_then(Value::as_str) {
                    old_open.insert(t);
                }
            }
        }
    }
    let req_tasks = request
        .get("tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value("request.tasks must be an array"))?;
    let mut merged = Vec::new();
    for task in req_tasks {
        let Some(due_val) = task.get("due").filter(|v| is_truthy(v)) else {
            continue;
        };
        let moment = due_ms(due_val)?;
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        let mut row = match stored.get(title).copied() {
            None => {
                json!({
                    "title": title,
                    "firstDueAt": moment,
                    "dueAt": moment,
                    "slips": 0,
                    "createdAt": now_ms,
                    "state": "open",
                })
            }
            Some(existing) => {
                let existing_state = existing.get("state").and_then(Value::as_str).unwrap_or("");
                let closed = if status == "cancelled" {
                    existing_state == "cancelled"
                } else {
                    status == "completed" && matches!(existing_state, "kept" | "late")
                };
                if closed
                    && existing.get("dueAt").and_then(strict_i64) == Some(moment)
                    && !old_open.contains(title)
                {
                    merged.push(existing.clone());
                    continue;
                }
                let mut copy = existing.as_object().cloned().unwrap_or_default();
                let prev_due_at = copy.get("dueAt").and_then(strict_i64);
                if old_open.contains(title) && prev_due_at != Some(moment) {
                    let slips = copy.get("slips").and_then(strict_i64).unwrap_or(0) + 1;
                    copy.insert("slips".to_owned(), Value::from(slips));
                    let wake_due = copy
                        .get("wake")
                        .and_then(Value::as_object)
                        .and_then(|w| w.get("dueAt"))
                        .and_then(strict_i64);
                    if wake_due != Some(moment) {
                        copy.remove("wake");
                    }
                }
                copy.insert("dueAt".to_owned(), Value::from(moment));
                Value::Object(copy)
            }
        };
        if let Some(obj) = row.as_object_mut() {
            if is_open_status(status) {
                obj.insert("state".to_owned(), Value::String("open".to_owned()));
                obj.remove("closedAt");
            } else {
                let next_state = if status == "cancelled" {
                    "cancelled"
                } else if now_ms <= moment {
                    "kept"
                } else {
                    "late"
                };
                obj.insert("state".to_owned(), Value::String(next_state.to_owned()));
                obj.insert("closedAt".to_owned(), Value::from(now_ms));
            }
        }
        merged.push(row);
    }
    Ok(merged)
}

pub fn next_commitments(board: &Value, receipts: &Value) -> Result<Option<f64>, RpcError> {
    let mut woken: HashMap<&str, i64> = HashMap::new();
    if let Some(arr) = receipts.as_array() {
        for row in arr {
            if let (Some(title), Some(w)) = (
                row.get("title").and_then(Value::as_str),
                row.get("wake")
                    .and_then(Value::as_object)
                    .and_then(|w| w.get("dueAt"))
                    .and_then(strict_i64),
            ) {
                woken.insert(title, w);
            }
        }
    }
    let mut earliest: Option<i64> = None;
    if let Some(tasks) = board.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            let Some(due_val) = task.get("due").filter(|v| is_truthy(v)) else {
                continue;
            };
            if !is_open_status(status) {
                continue;
            }
            let moment = due_ms(due_val)?;
            let title = task.get("title").and_then(Value::as_str).unwrap_or("");
            if woken.get(title) == Some(&moment) {
                continue;
            }
            earliest = Some(match earliest {
                Some(prev) => prev.min(moment),
                None => moment,
            });
        }
    }
    Ok(earliest.map(|ms| (ms as f64) / 1000.0))
}

pub fn due_commitments(
    board: &Value,
    receipts: &Value,
    now_seconds: f64,
) -> Result<Vec<Value>, RpcError> {
    let mut woken: HashMap<&str, i64> = HashMap::new();
    let mut slips: HashMap<&str, i64> = HashMap::new();
    if let Some(arr) = receipts.as_array() {
        for row in arr {
            if let Some(title) = row.get("title").and_then(Value::as_str) {
                if let Some(w) = row
                    .get("wake")
                    .and_then(Value::as_object)
                    .and_then(|w| w.get("dueAt"))
                    .and_then(strict_i64)
                {
                    woken.insert(title, w);
                }
                if let Some(s) = row.get("slips").and_then(strict_i64) {
                    slips.insert(title, s);
                }
            }
        }
    }
    let now_ms_f = now_seconds * 1000.0;
    let mut due = Vec::new();
    if let Some(tasks) = board.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            let Some(due_val) = task.get("due").filter(|v| is_truthy(v)) else {
                continue;
            };
            if !is_open_status(status) {
                continue;
            }
            let moment = due_ms(due_val)?;
            let title = task.get("title").and_then(Value::as_str).unwrap_or("");
            if (moment as f64) > now_ms_f || woken.get(title) == Some(&moment) {
                continue;
            }
            due.push(json!({
                "title": title,
                "dueAt": moment,
                "slips": slips.get(title).copied().unwrap_or(0),
            }));
        }
    }
    Ok(due)
}

pub fn commitment_identity(owner: i64, coordinator_id: &str, commitments: &[Value]) -> String {
    let rows: Vec<Value> = commitments
        .iter()
        .map(|row| {
            json!({
                "title": row.get("title").cloned().unwrap_or(Value::Null),
                "dueAt": row.get("dueAt").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let payload = json!([owner, coordinator_id, rows]);
    let raw = py_json_dumps(&payload, false, true, false);
    format!("commitment-due:{}", sha256_hex(raw.as_bytes()))
}

pub fn due_notice_subject(text: &str) -> Option<String> {
    if !text.trim_start().starts_with(NOTICE_HEADER) {
        return None;
    }
    let titles: Vec<&str> = re_due_line()
        .captures_iter(text)
        .filter_map(|c| c.name("title").map(|m| m.as_str()))
        .collect();
    Some(titles.join("\n"))
}

pub fn render_due_notice(commitments: &[Value]) -> String {
    let mut lines = vec![
        NOTICE_HEADER.to_owned(),
        "These promises you made to the owner on your task board are due:".to_owned(),
    ];
    for row in commitments {
        let title = row.get("title").and_then(Value::as_str).unwrap_or("");
        let due_at = row.get("dueAt").and_then(strict_i64).unwrap_or(0);
        let mut line = format!("- \"{title}\" \u{2014} due {}", iso_ms(due_at));
        if let Some(slips) = row.get("slips").and_then(strict_i64) {
            if slips != 0 {
                line.push_str(&format!(" (moved {slips} time(s))"));
            }
        }
        lines.push(line);
    }
    lines.push(String::new());
    lines.push(
        "For each one, do what you promised: finish it and report_to_user, or report where it \
         stands with the evidence you have. If it needs more time, set a new due on that task with \
         update_task_progress and tell the owner why with report_to_user; if it is no longer \
         wanted, cancel it and tell the owner. \
         Leaving it open without a new due makes it overdue: the owner sees it in the daily digest, \
         and you are not woken again for the same due time."
            .to_owned(),
    );
    lines.push(
        "This wake grants no authority. If it started a turn of its own, you can read, report, ask \
         and update the board, but you cannot delegate or continue Workers until the owner\u{2019}s own \
         message reaches this turn: one they send while it runs authorizes it. Otherwise that work \
         belongs to an open request of the owner, or to your next conversation with them. Owner-facing \
         pushes are for decisions, blockers and verified delivery, and only urgent ones during quiet \
         hours."
            .to_owned(),
    );
    lines.join("\n")
}

/// Deterministic `once:` schedule of one owner/Coordinator/due minute.
pub fn due_row(owner: i64, coordinator_id: &str, moment_seconds: f64) -> (String, String) {
    let secs = moment_seconds.floor() as i64;
    let nanos = ((moment_seconds - moment_seconds.floor()) * 1e9) as u32;
    let local = Local
        .timestamp_opt(secs, nanos.min(999_999_999))
        .single()
        .unwrap_or_else(|| Local.timestamp_opt(0, 0).unwrap());
    let mut due = local
        .with_second(0)
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(local);
    if due < local {
        due += chrono::Duration::minutes(1);
    }
    let minute = due.format("%Y-%m-%d %H:%M").to_string();
    let raw = py_json_dumps(&json!([owner, coordinator_id, minute]), false, true, true);
    let digest = sha256_hex(raw.as_bytes());
    (
        format!("{DUE_ROW_PREFIX}{}", &digest[..24]),
        format!("once:{minute}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_ms_and_iso_ms_roundtrip() {
        let ms = due_ms(&json!("2026-12-01T15:30:00Z")).unwrap();
        assert_eq!(iso_ms(ms), "2026-12-01T15:30:00+00:00");
    }

    #[test]
    fn notice_render_and_subject_roundtrip() {
        let commitments =
            vec![json!({"title": "Ship release", "dueAt": 1796139000000_i64, "slips": 1})];
        let rendered = render_due_notice(&commitments);
        assert_eq!(
            due_notice_subject(&rendered).as_deref(),
            Some("Ship release")
        );
        assert!(due_notice_subject("plain user message").is_none());
    }
}
