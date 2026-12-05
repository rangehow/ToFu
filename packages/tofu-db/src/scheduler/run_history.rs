//! Ordered owner-scoped scheduler completions recorded with the task result.

use serde_json::{Map, Value};
use tofu_contracts::scheduler_run_history::{last_agent_attempt, last_recorded_run, recorded_run};

use super::{invalid_data, owner_key, task_history_prefix, task_history_range};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;

pub(super) const NAMESPACE: &str = "scheduled_task_run_history";

fn key(
    transaction: &AuthorityTransaction,
    task_id: &str,
    run_number: i64,
) -> std::io::Result<EntityKey> {
    let mut suffix = task_history_prefix(task_id)?;
    suffix.extend_from_slice(&(i64::MAX - run_number).to_be_bytes());
    owner_key(transaction, NAMESPACE, &suffix)
}

pub(super) fn list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task_id: &str,
    limit: usize,
) -> std::io::Result<Vec<Value>> {
    let (start, end) = task_history_range(transaction, NAMESPACE, task_id)?;
    database
        .entity_scan(transaction, &start, &end, limit)?
        .iter()
        .rev()
        .map(|(_, bytes)| {
            serde_json::from_slice(bytes)
                .map_err(|_| invalid_data("scheduled run history is malformed"))
        })
        .collect()
}

pub(super) fn record_result(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task: &Map<String, Value>,
    time: &str,
    success: bool,
    result: &str,
) -> std::io::Result<()> {
    let (Some(task_id), Some(owner), Some(name)) = (
        task.get("id").and_then(Value::as_str),
        task.get("user_id").and_then(Value::as_u64),
        task.get("name").and_then(Value::as_str),
    ) else {
        return Err(invalid_data("scheduled run has no task witness"));
    };
    let entry = recorded_run(task_id, owner, name, time, success, result);
    append(database, transaction, task, task_id, &entry)
}

pub(super) fn record_completed_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task_id: &str,
    task: &Map<String, Value>,
) -> std::io::Result<()> {
    if let Some(entry) = last_agent_attempt(task) {
        append(database, transaction, task, task_id, &entry)?;
    }
    Ok(())
}

fn append(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task: &Map<String, Value>,
    task_id: &str,
    entry: &Value,
) -> std::io::Result<()> {
    let (start, end) = task_history_range(transaction, NAMESPACE, task_id)?;
    let existing = database.entity_scan(transaction, &start, &end, 1)?;
    let mut last_number = 0;
    if let Some((newest, _)) = existing.first() {
        let prefix = task_history_prefix(task_id)?;
        let encoded = newest
            .key_bytes()
            .strip_prefix(prefix.as_slice())
            .and_then(|bytes| bytes.try_into().ok())
            .map(i64::from_be_bytes)
            .filter(|number| (0..i64::MAX).contains(number))
            .ok_or_else(|| invalid_data("scheduled run history key is malformed"))?;
        last_number = i64::MAX - encoded;
    } else if let Some(legacy) = last_recorded_run(task) {
        write_entry(database, transaction, task_id, 1, &legacy)?;
        last_number = 1;
    }
    let next = last_number
        .checked_add(1)
        .ok_or_else(|| invalid_data("scheduled run history number overflows"))?;
    write_entry(database, transaction, task_id, next, entry)
}

fn write_entry(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task_id: &str,
    number: i64,
    entry: &Value,
) -> std::io::Result<()> {
    let key = key(transaction, task_id, number)?;
    if database.entity_get(transaction, &key)?.is_some() {
        return Err(invalid_data("scheduled run history already has this run"));
    }
    let encoded = serde_json::to_vec(entry)
        .map_err(|_| invalid_data("scheduled run history cannot be encoded"))?;
    database.entity_put(transaction, key, encoded)?;
    Ok(())
}
