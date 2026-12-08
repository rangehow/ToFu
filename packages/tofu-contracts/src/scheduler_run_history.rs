//! Recent runs projected by the owner-scoped scheduler history route.

use serde_json::{json, Map, Value};

/// Optional storage query argument for the history projection of a task.
pub const HISTORY_LIMIT: &str = "history_limit";
pub const DEFAULT_HISTORY_LIMIT: i64 = 20;

/// The retired scheduler exposed at most 100 entries from its execution log.
/// This is a response bound. Durable history is retained with its task.
pub const MAX_HISTORY_LIMIT: i64 = 100;

/// The existing HTTP execution-log shape for a completed scheduler run.
pub fn recorded_run(
    task_id: &str,
    user_id: u64,
    task_name: &str,
    time: &str,
    success: bool,
    result: &str,
) -> Value {
    json!({
        "task_id": task_id,
        "user_id": user_id,
        "task_name": task_name,
        "time": time,
        "success": success,
        "result": result.chars().take(2000).collect::<String>(),
    })
}

/// Recover the single completed run left on task rows from earlier versions.
pub fn last_recorded_run(task: &Map<String, Value>) -> Option<Value> {
    if task.get("run_count")?.as_i64()? <= 0 {
        return None;
    }
    let time = task.get("last_run")?.as_str()?.trim();
    if time.is_empty() {
        return None;
    }
    let success = match task.get("last_status")?.as_str()? {
        "ok" => true,
        "failed" => false,
        _ => return None,
    };
    Some(recorded_run(
        task.get("id")?.as_str()?,
        task.get("user_id")?.as_u64()?,
        task.get("name").and_then(Value::as_str).unwrap_or_default(),
        time,
        success,
        task.get("last_result")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    ))
}

/// The current agent attempt on a task row, including its exact execution ID.
pub fn last_agent_attempt(task: &Map<String, Value>) -> Option<Value> {
    if task.get("execution_count")?.as_i64()? <= 0 {
        return None;
    }
    let time = task.get("last_execution_at")?.as_str()?;
    let execution_id = task.get("last_execution_task_id")?.as_str()?;
    if time.trim().is_empty() || execution_id.trim().is_empty() {
        return None;
    }
    let status = task.get("last_execution_status")?.as_str()?;
    let mut entry = json!({
        "task_id": task.get("id")?.as_str()?,
        "user_id": task.get("user_id")?.as_u64()?,
        "task_name": task.get("name").and_then(Value::as_str).unwrap_or_default(),
        "time": time,
        "execution_task_id": execution_id,
        "status": status,
    });
    match status {
        "ok" => entry["success"] = json!(true),
        "error" => entry["success"] = json!(false),
        "running" => {}
        _ => return None,
    }
    Some(entry)
}
