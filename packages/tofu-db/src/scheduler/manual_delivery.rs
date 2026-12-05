//! Commit one manual scheduled-agent Turn and its execution receipt together.

use super::*;

#[derive(Clone, Debug)]
pub struct Delivery {
    pub target: String,
    pub tools: Value,
    pub config: Map<String, Value>,
    pub command: String,
    pub now: String,
    pub conversation_revision: u64,
}

pub(super) fn deliver(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    task_id: &str,
    delivery: &Delivery,
    at_ms: u64,
) -> io::Result<Value> {
    let Some(mut task) = read_document(database, tx, task_id)? else {
        return Ok(json!({"outcome":"missing"}));
    };
    if task["task_type"] != "agent" {
        return Ok(json!({"outcome":"not_agent"}));
    }
    if task["target_conv_id"] != delivery.target || task["tools_config"] != delivery.tools {
        return Ok(json!({"outcome":"changed"}));
    }
    if let Some(previous) = task["last_execution_task_id"]
        .as_str()
        .filter(|id| !id.is_empty())
    {
        let owner = tx.owner_user_id();
        if let Some(raw) = crate::worker_job::get(database, tx, previous, owner)? {
            let job: Value = serde_json::from_slice(&raw)
                .map_err(|_| invalid_data("scheduler worker state is malformed"))?;
            if matches!(
                job["status"].as_str(),
                Some("queued" | "suspended" | "running")
            ) {
                return Ok(json!({"outcome":"busy"}));
            }
        } else if let Some(raw) =
            crate::task_result::replay_get(database, tx, previous, owner, false, false)?
        {
            let previous: Value = serde_json::from_slice(&raw)
                .map_err(|_| invalid_data("scheduler task state is malformed"))?;
            if previous["status"] == "running" {
                return Ok(json!({"outcome":"busy"}));
            }
        }
    }
    let conversation = &delivery.target;
    if !crate::conversation_header::active_exists(database, tx, conversation)? {
        return Ok(json!({"outcome":"target_missing"}));
    }
    if delivery
        .config
        .get("planMode")
        .is_some_and(|plan| plan == true)
        || crate::turn::lane_has_live_attempt(database, tx, conversation, "main")?
    {
        return Ok(json!({"outcome":"busy"}));
    }
    if delivery
        .config
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Ok(json!({"outcome":"model_missing"}));
    }
    let Some(instruction) = task["command"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
    else {
        return Ok(json!({"outcome":"invalid_task"}));
    };
    let name = task["name"].as_str().unwrap_or("");
    let content = format!("⏰ **[Proactive Agent — Manual Trigger]** \"{name}\"\n\n{instruction}");
    let command = &delivery.command;
    let id = || uuid::Uuid::new_v4().to_string();
    let pair = crate::turn::CreatePairRequest {
        automation_agent: None,
        require_new_conversation: false,
        project_birth: None,
        dispatch_worker: true,
        dispatch_principal: None,
        conversation_id: conversation.clone(),
        command_id: command.clone(),
        dispatch_mode: "conversation_executor".into(),
        lane_id: "main".into(),
        input_actor: "human".into(),
        output_actor: "assistant".into(),
        input_projection: Map::from_iter([
            ("content".into(), json!(content)),
            ("timestamp".into(), json!(delivery.now)),
            ("_proactive".into(), json!(true)),
            ("_proactiveTaskId".into(), json!(task_id)),
            ("initiator".into(), json!("proactive")),
        ]),
        input_presentation_id: format!("{command}:input"),
        output_presentation_id: format!("{command}:output"),
        input_kind: "input".into(),
        output_kind: "proactive_reply".into(),
        run_id: String::new(),
        config: delivery.config.clone(),
        parent_turn_id: None,
        require_lane_idle: true,
        require_parent_is_lane_tail: false,
        require_parent_not_stopped: false,
        expected_parent_projection_revision: None,
        expected_conversation_revision: Some(delivery.conversation_revision),
        reject_if_human_queued: false,
        input_turn_id: id(),
        output_turn_id: id(),
        input_attempt_id: None,
        output_attempt_id: id(),
        queue_binding: None,
        created_at_ms: at_ms,
        committed_at_ms: at_ms,
        defaults: crate::conversation_header::TurnDefaults {
            allow_create: false,
            title: String::new(),
            settings_json: b"{}".to_vec(),
            created_at_ms: at_ms,
        },
    };
    let result: Value = serde_json::from_slice(&crate::turn::create_pair(database, tx, &pair)?)
        .map_err(|_| invalid_data("scheduled Turn receipt is malformed"))?;
    if result["aborted"] == true {
        return Ok(json!({"outcome":"busy"}));
    }
    let execution = result["attempt"]["taskId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid_data("scheduled Turn has no bound worker"))?;
    let count = task["execution_count"]
        .as_i64()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| invalid_data("scheduled execution count overflow"))?;
    delete_indexes(database, tx, &task)?;
    task.insert("updated_at".into(), json!(delivery.now));
    task.insert("last_execution_at".into(), json!(delivery.now));
    task.insert("last_execution_task_id".into(), json!(execution));
    task.insert("last_execution_status".into(), json!("running"));
    task.insert("execution_count".into(), json!(count));
    put_document(database, tx, task_id, &task, at_ms, None)?;
    write_indexes(database, tx, &task)?;
    Ok(json!({"outcome":"started","execution_task_id":execution}))
}
