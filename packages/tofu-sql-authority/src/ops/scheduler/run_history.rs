//! Completed scheduler runs owned by the task row and written with its result.

use serde_json::Value;
use tofu_contracts::scheduler_run_history::{last_recorded_run, recorded_run};

use crate::codec::{dump_param, load};
use crate::error::{fail, OpResult};
use crate::params;
use crate::session::Session;

pub(super) fn list(
    session: &Session<'_>,
    owner: i64,
    task_id: &str,
    limit: i64,
) -> OpResult<Vec<Value>> {
    session
        .fetch_all(
            "SELECT entry_json FROM storage_scheduled_task_run_history
             WHERE user_id=? AND task_id=? ORDER BY run_number DESC LIMIT ?",
            &params![owner, task_id, limit],
        )?
        .iter()
        .rev()
        .map(|row| load(row.require("entry_json")?))
        .collect()
}

pub(super) fn record_result(
    session: &Session<'_>,
    task: &Value,
    time: &str,
    success: bool,
    result: &str,
) -> OpResult<()> {
    let (Some(owner), Some(task_id), Some(name), Some(previous)) = (
        task["user_id"].as_i64(),
        task["id"].as_str(),
        task["name"].as_str(),
        task["run_count"].as_i64(),
    ) else {
        return fail("database_integrity", "Scheduled run has no task witness");
    };
    if owner <= 0 || previous < 0 {
        return fail("database_integrity", "Scheduled run has an invalid task witness");
    }
    let Some(run_number) = previous.checked_add(1) else {
        return fail("database_integrity", "Scheduled run count overflows");
    };

    if let Some(legacy_run) = task.as_object().and_then(last_recorded_run) {
        session.execute(
            "INSERT INTO storage_scheduled_task_run_history(user_id, task_id, run_number, entry_json)
             VALUES (?, ?, ?, ?) ON CONFLICT(user_id, task_id, run_number) DO NOTHING",
            &params![owner, task_id, previous, dump_param(&legacy_run)?],
        )?;
    }
    session.execute(
        "INSERT INTO storage_scheduled_task_run_history(user_id, task_id, run_number, entry_json)
         VALUES (?, ?, ?, ?)",
        &params![
            owner,
            task_id,
            run_number,
            dump_param(&recorded_run(task_id, owner as u64, name, time, success, result))?,
        ],
    )?;
    Ok(())
}

pub(super) fn delete(session: &Session<'_>, owner: i64, task_id: &str) -> OpResult<()> {
    session.execute(
        "DELETE FROM storage_scheduled_task_run_history WHERE user_id=? AND task_id=?",
        &params![owner, task_id],
    )?;
    Ok(())
}
