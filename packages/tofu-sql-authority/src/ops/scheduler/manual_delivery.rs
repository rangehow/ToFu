//! SQL authority transaction for an owner-triggered scheduled agent.

use super::*;

pub(super) fn deliver(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.keys().any(|key| !matches!(key.as_str(), "task_id" | "user_id" | "manual_delivery")) {
        return fail("database_protocol_error", "Unexpected scheduled delivery field");
    }
    let Some(delivery) = payload["manual_delivery"].as_object().filter(|value| value.len() == 6) else {
        return fail("database_protocol_error", "Invalid scheduled delivery");
    };
    let target = required_text(delivery, "target", 512)?;
    let command = required_text(delivery, "command_id", 128)?;
    let now = required_text(delivery, "now", 64)?;
    let (Some(tools), Some(config), Some(revision)) = (
        delivery.get("tools_config"),
        delivery.get("config").filter(|value| value.is_object()),
        delivery.get("expected_revision").and_then(Value::as_u64),
    ) else {
        return fail("database_protocol_error", "Invalid scheduled delivery settings");
    };
    let task_id = task_id(payload)?;
    let owner = owner(payload)?;
    session.lock_key("scheduler_task", &task_id);
    let task = scheduler_get(session, payload)?;
    if task.is_null() {
        return Ok(json!({"outcome":"missing"}));
    }
    if task["task_type"] != "agent" {
        return Ok(json!({"outcome":"not_agent"}));
    }
    if task["target_conv_id"] != target || task["tools_config"] != *tools {
        return Ok(json!({"outcome":"changed"}));
    }
    let operations = super::super::registry();
    if let Some(previous) = task["last_execution_task_id"].as_str().filter(|id| !id.is_empty()) {
        let worker = json!({"task_id":previous,"user_id":owner});
        let job =
            (operations["worker_job.get"].handler)(session, worker.as_object().expect("worker lookup is an object"))?;
        if matches!(job["status"].as_str(), Some("queued" | "suspended" | "running")) {
            return Ok(json!({"outcome":"busy"}));
        }
        if job.is_null() {
            let replay = json!({"key":previous,"user_id":owner});
            let prior = (operations["task_results.replay_get"].handler)(
                session,
                replay.as_object().expect("task lookup is an object"),
            )?;
            if prior["status"] == "running" {
                return Ok(json!({"outcome":"busy"}));
            }
        }
    }
    if session
        .fetch_one("SELECT id FROM storage_conversations WHERE id=? AND user_id=?", &params![&target, owner])?
        .is_none()
    {
        return Ok(json!({"outcome":"target_missing"}));
    }
    if config["planMode"] == true {
        return Ok(json!({"outcome":"busy"}));
    }
    if config["model"].as_str().is_none_or(str::is_empty) {
        return Ok(json!({"outcome":"model_missing"}));
    }
    let Some(instruction) = task["command"].as_str().filter(|text| !text.trim().is_empty()) else {
        return Ok(json!({"outcome":"invalid_task"}));
    };
    let name = task["name"].as_str().unwrap_or("");
    let content = format!("⏰ **[Proactive Agent — Manual Trigger]** \"{name}\"\n\n{instruction}");
    let request = json!({
        "user_id":owner,"conversation_id":target,"command_id":command,
        "dispatch_mode":"conversation_executor","dispatch_worker":true,
        "kind":"proactive_reply","require_lane_idle":true,
        "input_projection":{"content":content, "timestamp":now, "_proactive":true, "_proactiveTaskId":task_id, "initiator":"proactive"},
        "config":config,"expected_conversation_revision":revision
    });
    let operation = "turn.create_pair";
    let spec = &operations[operation];
    let request = request.as_object().expect("owned Turn request is an object");
    let result = match (spec.handler)(session, request) {
        Ok(result) => result,
        Err(crate::error::Failure::Storage(error))
            if matches!(error.code.as_str(), "turn_in_progress" | "turn_lane_advanced") =>
        {
            return Ok(json!({"outcome":"busy"}));
        }
        Err(error) => return Err(error),
    };
    let execution = result["attempt"]["taskId"].clone();
    if execution.as_str().is_none_or(str::is_empty) {
        return fail("database_integrity", "Scheduled Turn has no bound worker");
    }
    let Some(count) = task["execution_count"].as_i64().unwrap_or(0).checked_add(1) else {
        return fail("database_integrity", "Scheduled execution count overflow");
    };
    let updates = json!({
        "task_id":task_id,"user_id":owner,"updated_at":now,
        "last_execution_at":now,"last_execution_status":"running",
        "last_execution_task_id":execution,"execution_count":count
    });
    if scheduler_update(session, updates.as_object().expect("scheduler update is an object"))?["changed"] != true {
        return fail("database_conflict", "Scheduled task changed during delivery");
    }
    let mut publication = spec.after.expect("Turn operations publish")(session, operation, request, result)?;
    let response = json!({"outcome":"started","execution_task_id":execution});
    if publication["_storageCommitContract"].is_string() {
        publication["value"] = response;
        Ok(publication)
    } else {
        Ok(response)
    }
}
