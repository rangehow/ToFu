//! Board patch CAS conflict detection and replacement/checklist removal checks.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::error::RpcError;
use crate::progress::{task_is_limit, OPEN_TASK_STATUSES};
use crate::text::py_repr_str;

/// Task fields cleared automatically whenever a row's `status` changes (unless
/// explicitly provided in the same patch) or when explicitly set to `null`.
pub const STATUS_CLEARED_FIELDS: &[&str] = &["reason", "blocker", "evidence"];

pub fn check_replacement_removals(snapshot: &Value, request: &Value) -> Result<(), RpcError> {
    let mut before: HashMap<&str, i64> = HashMap::new();
    if let Some(tasks) = snapshot
        .get("board")
        .and_then(|b| b.get("tasks"))
        .and_then(Value::as_array)
    {
        for row in tasks {
            if let Some(t) = row.get("title").and_then(Value::as_str) {
                *before.entry(t).or_insert(0) += 1;
            }
        }
    }
    let mut after: HashMap<&str, i64> = HashMap::new();
    if let Some(tasks) = request.get("tasks").and_then(Value::as_array) {
        for row in tasks {
            if let Some(t) = row.get("title").and_then(Value::as_str) {
                *after.entry(t).or_insert(0) += 1;
            }
        }
    }
    let mut removed: HashMap<&str, i64> = HashMap::new();
    for (t, count) in before {
        let rem = count - after.get(t).copied().unwrap_or(0);
        if rem > 0 {
            removed.insert(t, rem);
        }
    }
    let mut named: HashMap<&str, i64> = HashMap::new();
    if let Some(arr) = request.get("remove_titles").and_then(Value::as_array) {
        for item in arr {
            if let Some(t) = item.as_str() {
                *named.entry(t).or_insert(0) += 1;
            }
        }
    }
    if removed != named {
        return Err(crate::error::value(
            "For a complete replacement, explicitly list every omitted task title in remove_titles (repeat duplicate titles), or keep those tasks on the board.",
        ));
    }
    Ok(())
}

pub fn check_checklist_removals(snapshot: &Value, todos: &[Value]) -> Result<(), RpcError> {
    let mut active: HashMap<&str, i64> = HashMap::new();
    if let Some(tasks) = snapshot
        .get("board")
        .and_then(|b| b.get("tasks"))
        .and_then(Value::as_array)
    {
        for row in tasks {
            if row.get("status").and_then(Value::as_str) != Some("cancelled") {
                if let Some(t) = row.get("title").and_then(Value::as_str) {
                    *active.entry(t).or_insert(0) += 1;
                }
            }
        }
    }
    let mut retained: HashMap<&str, i64> = HashMap::new();
    for row in todos {
        if let Some(c) = row.get("content").and_then(Value::as_str) {
            *retained.entry(c).or_insert(0) += 1;
        }
    }
    for (t, count) in active {
        if count > retained.get(t).copied().unwrap_or(0) {
            return Err(crate::error::value(
                "The checklist would remove board tasks. Keep them, or explicitly remove them with update_task_progress after reading the complete board.",
            ));
        }
    }
    Ok(())
}

fn find_unique_task<'a>(board: &'a Value, title: &str) -> Result<Option<&'a Value>, RpcError> {
    let matches: Vec<&Value> = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|t| t.get("title").and_then(Value::as_str) == Some(title))
                .collect()
        })
        .unwrap_or_default();
    if matches.len() > 1 {
        return Err(crate::error::value(format!(
            "ambiguous open-row task update(s) {}: an update cannot tell which same-title or renamed row is being edited, so an open row could be lost; keep the open row unchanged and give each duplicate a distinct title in a complete replacement (a renamed open row keeps its fields and has exactly one matching new title; list the old title in remove_titles), then edit or close it by exact title; terminal rows need completed with evidence (or `verified-free: <reason>`) or cancelled with a non-empty reason before prune or remove",
            py_repr_str(title)
        )));
    }
    Ok(matches.first().copied())
}

// remove_titles consumes occurrences in board order. Compare that order within
// each requested title so unrelated board edits cannot block cleanup.
fn removal_rows<'a>(board: &'a Value, titles: &HashSet<&str>) -> HashMap<&'a str, Vec<&'a Value>> {
    let mut rows = HashMap::<_, Vec<_>>::new();
    let Some(tasks) = board.get("tasks").and_then(Value::as_array) else {
        return rows;
    };
    for task in tasks {
        let Some(title) = task.get("title").and_then(Value::as_str) else {
            continue;
        };
        if titles.contains(title) {
            rows.entry(title).or_default().push(task);
        }
    }
    rows
}

fn filtered_rows(board: &Value, pred: impl Fn(&Value) -> bool) -> Vec<&Value> {
    board
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| tasks.iter().filter(|t| pred(t)).collect())
        .unwrap_or_default()
}

fn is_open_active_dispatch(task: &Value) -> bool {
    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
    OPEN_TASK_STATUSES.contains(&status)
        && task
            .get("blocker")
            .and_then(Value::as_object)
            .and_then(|b| b.get("kind"))
            .and_then(Value::as_str)
            == Some("active_dispatch")
}

fn is_open_limit(task: &Value) -> bool {
    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
    OPEN_TASK_STATUSES.contains(&status) && task_is_limit(task)
}

enum Desired<'a> {
    NoIntent,
    Missing,
    Value(&'a Value),
}

fn field_changed(before: &Value, current: &Value, field: &str, desired: Desired<'_>) -> bool {
    let old = before.get(field);
    let new = current.get(field);
    if old == new {
        return false;
    }
    match desired {
        Desired::NoIntent => true,
        Desired::Missing => new.is_some(),
        Desired::Value(v) => new != Some(v),
    }
}

pub fn check_board_patch_conflict(
    before: &Value,
    current: &Value,
    request: &Value,
) -> Result<(), RpcError> {
    if let Some(summary) = request.get("summary") {
        if field_changed(before, current, "summary", Desired::Value(summary)) {
            return Err(crate::error::task_board_changed("TaskBoardChanged"));
        }
    }
    if let Some(changes) = request.get("changes").and_then(Value::as_array) {
        for change in changes {
            let Some(ch) = change.as_object() else {
                continue;
            };
            let title = ch.get("title").and_then(Value::as_str).unwrap_or("");
            let old = find_unique_task(before, title)?;
            let new = find_unique_task(current, title)?;
            if old.is_none() != new.is_none() {
                return Err(crate::error::task_board_changed("TaskBoardChanged"));
            }
            let (Some(old_t), Some(new_t)) = (old, new) else {
                continue;
            };
            let mut fields: HashSet<&str> = ch
                .keys()
                .map(String::as_str)
                .filter(|&k| k != "title")
                .collect();
            fields.insert("status");
            if ch.contains_key("status") {
                for cleared in STATUS_CLEARED_FIELDS {
                    fields.insert(cleared);
                }
            }
            for field in fields {
                let desired = match ch.get(field) {
                    None => Desired::NoIntent,
                    Some(Value::Null) if STATUS_CLEARED_FIELDS.contains(&field) => Desired::Missing,
                    Some(v) => Desired::Value(v),
                };
                if field_changed(old_t, new_t, field, desired) {
                    return Err(crate::error::task_board_changed("TaskBoardChanged"));
                }
            }
        }
    }
    if let Some(removals) = request.get("remove_titles").and_then(Value::as_array) {
        let titles: HashSet<_> = removals.iter().filter_map(Value::as_str).collect();
        if !titles.is_empty() && removal_rows(before, &titles) != removal_rows(current, &titles) {
            return Err(crate::error::task_board_changed("TaskBoardChanged"));
        }
    }
    let mut prune_status_set: HashSet<&str> = HashSet::new();
    if request
        .get("prune_terminal")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        prune_status_set.insert("completed");
        prune_status_set.insert("cancelled");
    }
    if let Some(arr) = request.get("prune_statuses").and_then(Value::as_array) {
        for st in arr.iter().filter_map(Value::as_str) {
            prune_status_set.insert(st);
        }
    }
    if !prune_status_set.is_empty() {
        let matches_prune = |t: &Value| {
            t.get("status")
                .and_then(Value::as_str)
                .is_some_and(|st| prune_status_set.contains(st))
        };
        if filtered_rows(before, matches_prune) != filtered_rows(current, matches_prune) {
            return Err(crate::error::task_board_changed("TaskBoardChanged"));
        }
    }
    if request
        .get("prune_orphaned_dispatches")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && filtered_rows(before, is_open_active_dispatch)
            != filtered_rows(current, is_open_active_dispatch)
    {
        return Err(crate::error::task_board_changed("TaskBoardChanged"));
    }
    if request
        .get("prune_limits")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && filtered_rows(before, is_open_limit) != filtered_rows(current, is_open_limit)
    {
        return Err(crate::error::task_board_changed("TaskBoardChanged"));
    }
    Ok(())
}
