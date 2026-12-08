//! Admit and settle the built-in Daily Optimizer occurrence for the selected owner.

use super::{optimizer_enabled, run, NativeRoutes};
use serde_json::{json, Value};
use tofu_contracts::optimizer_run::BUILTIN_FIELD;
use tofu_scheduler::manager::{
    builtin_task_spec, daily_optimizer_local_timestamp, DAILY_OPTIMIZER_COMMAND,
    DAILY_OPTIMIZER_KEY,
};

pub async fn run_scheduled_optimizer(
    routes: &NativeRoutes,
    owner: u64,
    local_date: &str,
) -> Result<(), String> {
    if !optimizer_enabled(routes) {
        return Ok(());
    }
    let executor = routes
        .task_execution()
        .cloned()
        .ok_or("optimizer_execution_unavailable")?;
    let now = daily_optimizer_local_timestamp(local_date).ok_or("optimizer_schedule_invalid")?;
    let scope = run::scheduled_scope(owner, local_date).ok_or("optimizer_schedule_invalid")?;
    let mut definition =
        builtin_task_spec(DAILY_OPTIMIZER_KEY).expect("the Daily Optimizer built-in is registered");
    definition["task_id"] = json!(format!("daily-optimizer-{owner}"));
    definition["user_id"] = json!(owner);
    definition["created_at"] = json!(&now);
    definition["updated_at"] = json!(&now);
    definition[BUILTIN_FIELD] = json!(true);
    let ensured = routes
        .command(
            "scheduler.task.ensure",
            definition.as_object().unwrap().clone(),
            Some(format!("daily-optimizer.ensure:{owner}:{local_date}")),
        )
        .await
        .map_err(|error| error.code)?;
    let task_id = ensured["task"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("optimizer_schedule_integrity")?;
    let selector = json!({"task_id":task_id, "user_id":owner});
    let task = routes
        .query("scheduler.task.get", selector.as_object().unwrap().clone())
        .await
        .map_err(|error| error.code)?;
    if task["user_id"] != owner
        || task["system_key"] != DAILY_OPTIMIZER_KEY
        || task["command"] != DAILY_OPTIMIZER_COMMAND
    {
        return Err("optimizer_schedule_integrity".into());
    }
    if (task["enabled"] != true && task["enabled"] != 1)
        || task["last_run"]
            .as_str()
            .is_some_and(|last| last >= now.as_str())
    {
        return Ok(());
    }
    let result = match run::prepare_scheduled(routes, scope).await {
        Ok(request) => run::finish(routes.route_store().clone(), executor, request).await,
        Err(error) => Err(error),
    };
    let outcome = match result {
        Ok(receipt) => {
            let reviews = receipt["summary"]["pending_review"]
                .as_array()
                .ok_or("optimizer_schedule_integrity")?
                .len();
            (true, format!("Proposals ready for review: {reviews}"))
        }
        Err(run::Failure::ModelUnavailable) => (false, "optimizer_free_model_unavailable".into()),
        Err(run::Failure::InvalidResult) => (false, "optimizer_proposal_invalid".into()),
        Err(run::Failure::Execution(error))
            if error.status.is_client_error() || error.code == "optimizer_proposal_invalid" =>
        {
            (false, error.code)
        }
        Err(run::Failure::Execution(error)) => return Err(error.code),
        Err(run::Failure::Storage(error)) => return Err(error.code),
        Err(run::Failure::Evidence) => return Err("optimizer_evidence_integrity".into()),
        Err(run::Failure::Worker) => return Err("optimizer_execution_unavailable".into()),
    };
    let payload = json!({
        "task_id":task_id, "user_id":owner, "now":now, "success":outcome.0, "result":outcome.1,
        (BUILTIN_FIELD):true
    });
    let saved = routes
        .command(
            "scheduler.task.record_result",
            payload.as_object().unwrap().clone(),
            Some(format!("daily-optimizer.result:{owner}:{local_date}")),
        )
        .await
        .map_err(|error| error.code)?;
    if saved["changed"] != Value::Bool(true) && saved["already_recorded"] != Value::Bool(true) {
        return Err("optimizer_schedule_integrity".into());
    }
    Ok(())
}
