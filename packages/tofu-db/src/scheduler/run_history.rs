//! Ordered owner-scoped scheduler completions recorded with the task result.

use serde_json::{Map, Value};
use tofu_contracts::scheduler_run_history::{last_recorded_run, recorded_run};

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
    run_number: i64,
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
    if run_number <= 0 {
        return Err(invalid_data("scheduled run number is invalid"));
    }
    if let Some(legacy) = last_recorded_run(task) {
        let previous = key(transaction, task_id, run_number - 1)?;
        if database.entity_get(transaction, &previous)?.is_none() {
            database.entity_put(transaction, previous, encode(&legacy)?)?;
        }
    }
    let key = key(transaction, task_id, run_number)?;
    if database.entity_get(transaction, &key)?.is_some() {
        return Err(invalid_data("scheduled run history already has this run"));
    }
    let entry = recorded_run(task_id, owner, name, time, success, result);
    database.entity_put(transaction, key, encode(&entry)?)?;
    Ok(())
}

fn encode(entry: &Value) -> std::io::Result<Vec<u8>> {
    serde_json::to_vec(entry).map_err(|_| invalid_data("scheduled run history cannot be encoded"))
}
