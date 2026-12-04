//! SQL storage admission for a prepared single text role. All durable writes
//! use the orchestration command's existing Session and operation receipt.

use serde_json::{json, Map, Value};

use super::{protocol, Payload};
use crate::error::{fail, OpResult};
use crate::ops::core::records;
use crate::ops::worker_jobs::{worker_job_enqueue_owned, worker_job_get};
use crate::payload::required_text;
use crate::session::Session;

pub(crate) const TASK_KIND: &str = "orchestration-text-role";
const TASK_PREFIX: &str = "orchestration-role:";
const CONTRACT: &str = "tofu.orchestration-text-role-job/v1";

pub(crate) fn is_task_id(id: &str) -> bool {
    id.starts_with(TASK_PREFIX)
}

pub(super) struct Prepared<'a> {
    pub(super) definition: &'a Map<String, Value>,
    pub(super) events: &'a [Value],
    model: String,
    node_id: String,
    messages: &'a [Value],
}

pub(super) fn prepare<'a>(value: &'a Value, tenant: &str) -> OpResult<Prepared<'a>> {
    let Some(fields) = value
        .as_object()
        .filter(|fields| fields.len() == 6 && fields.get("version").and_then(Value::as_u64) == Some(1))
    else {
        return protocol("Invalid orchestration text role plan");
    };
    if !tenant.is_empty() {
        return protocol("Orchestration text role requires an owner-only grant");
    }
    let Some(definition) = fields.get("definition").and_then(Value::as_object) else {
        return protocol("Orchestration text role definition is missing");
    };
    let node_id = required_text(fields, "node_id", 200)?;
    let model = required_text(fields, "model", 256)?;
    let Some(messages) = fields.get("messages").and_then(Value::as_array).filter(|messages| {
        messages.iter().map(|message| message["role"].as_str()).eq([Some("system"), Some("user")])
            && messages.iter().all(|message| {
                message.as_object().is_some_and(|message| message.len() == 2)
                    && message["content"].as_str().is_some_and(|content| !content.trim().is_empty())
            })
    }) else {
        return protocol("Orchestration text role requires a plain-text child invocation");
    };
    let Some(events) = fields.get("events").and_then(Value::as_array).filter(|events| {
        events
            .iter()
            .map(|event| event["type"].as_str())
            .eq([Some("execution_journal_start"), Some("execution_journal_ready")])
    }) else {
        return protocol("Orchestration text role requires its journal opening");
    };
    let Some(nodes) = definition.get("nodes").and_then(Value::as_array) else {
        return protocol("Orchestration text role nodes are missing");
    };
    let mut roles = nodes.iter().filter(|node| node["type"] == "role");
    if !roles.next().is_some_and(|role| {
        role["id"] == node_id
            && role["params"]["model_override"].as_str().map(str::trim) == Some(model.as_str())
            && role["params"]["tools"].as_array().is_some_and(Vec::is_empty)
    }) || roles.next().is_some()
    {
        return protocol("Orchestration text role differs from the saved definition");
    }
    Ok(Prepared { definition, events, model, node_id, messages })
}

pub(super) fn stage(
    session: &Session<'_>,
    run_id: &str,
    user_id: i64,
    now: i64,
    role: &Prepared<'_>,
) -> OpResult<Value> {
    let task_id = format!("{TASK_PREFIX}{run_id}");
    let checkpoint = json!({
        "key":task_id,"user_id":user_id,"expected_version":0,
        "guard_contract":"tofu.task-results.checkpoint.guard/v1",
        "value":{
            "task_id":task_id,"user_id":user_id,"conv_id":"",
            "status":"running","created_at":now,"completed_at":0,
            "messages_snapshot":role.messages,
            "metadata":{"model":role.model,"orchestrationTextRole":{"runId":run_id,"nodeId":role.node_id}},
        },
        "headless_event":{"type":"start","taskId":task_id,"seq":1,"model":role.model},
    });
    let saved =
        records::stage_orchestration_role_checkpoint(session, checkpoint.as_object().expect("role checkpoint"))?;
    if saved["key"] != task_id || saved["version"] != 1 || saved["owned"] != true {
        return fail("database_conflict", "The initial orchestration checkpoint did not commit");
    }
    let job = json!({
        "task_id": task_id,"user_id":user_id,"tenant_id":"","task_kind":TASK_KIND,
        "idempotency_key":task_id,"now_ms":now,
        "payload":{"contract":CONTRACT,"runId":run_id,"nodeId":role.node_id,"checkpointVersion":1},
    });
    let enqueued = worker_job_enqueue_owned(session, job.as_object().expect("role job"))?;
    if enqueued["created"] != true || enqueued["job"]["taskId"] != task_id || enqueued["job"]["status"] != "queued" {
        return fail("database_conflict", "The orchestration worker job did not commit");
    }
    Ok(json!({
        "created":true,"native_text_role":true,"runId":run_id,"taskId":task_id,"checkpointVersion":1,
    }))
}

pub(super) fn has_resident_role(
    session: &Session<'_>,
    run_id: &str,
    user_id: i64,
    tenant: &str,
    require_open_job: bool,
) -> OpResult<bool> {
    if !tenant.is_empty() {
        return Ok(false);
    }
    let task_id = format!("{TASK_PREFIX}{run_id}");
    let query = Payload::from_iter([("task_id".into(), json!(task_id)), ("user_id".into(), json!(user_id))]);
    let job = worker_job_get(session, &query)?;
    if job["taskKind"] != TASK_KIND
        || job["tenantId"] != ""
        || job["payload"]["contract"] != CONTRACT
        || job["payload"]["runId"] != run_id
        || (require_open_job && !matches!(job["status"].as_str(), Some("queued" | "running")))
    {
        return Ok(false);
    }
    let checkpoint_query = json!({
        "key":task_id,"user_id":user_id,"include_metadata":true,"include_terminal_payload":false,
    });
    let checkpoint =
        records::task_results_replay_get(session, checkpoint_query.as_object().expect("checkpoint query"))?;
    let identity = &checkpoint["metadata"]["orchestrationTextRole"];
    Ok(identity["runId"] == run_id && identity["nodeId"] == job["payload"]["nodeId"])
}
