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

pub(crate) fn checkpoint_for_claim(
    session: &Session<'_>,
    task_id: &str,
    user_id: i64,
    proof: &Value,
    allow_cancelled: bool,
) -> OpResult<Value> {
    let Some(run_id) = task_id.strip_prefix(TASK_PREFIX).filter(|id| !id.is_empty()) else {
        return protocol("Invalid orchestration role task identity");
    };
    let job = crate::ops::worker_jobs::claimed_job(session, task_id, user_id, proof)?;
    if job["taskKind"] != TASK_KIND
        || job["tenantId"] != ""
        || job["payload"]["contract"] != CONTRACT
        || job["payload"]["runId"] != run_id
        || (!allow_cancelled && job["cancelSequence"].as_i64().unwrap_or_default() > 0)
    {
        return fail("database_conflict", "Worker claim cannot publish this orchestration role");
    }
    let query = json!({
        "key":task_id,"user_id":user_id,"include_metadata":true,"include_terminal_payload":true,
    });
    let checkpoint = records::task_results_replay_get(session, query.as_object().expect("role checkpoint query"))?;
    let metadata = &checkpoint["metadata"]["orchestrationTextRole"];
    if metadata["runId"] != run_id || metadata["nodeId"] != job["payload"]["nodeId"] {
        return fail("database_conflict", "The role checkpoint does not match the claimed job");
    }
    Ok(checkpoint)
}

fn publication<'a>(
    session: &Session<'_>,
    run_id: &str,
    owner: i64,
    tenant: &str,
    body: &'a Value,
    allow_cancelled: bool,
) -> OpResult<(&'a str, Value)> {
    let Some(task_id) = body["task_id"].as_str() else {
        return protocol("Missing orchestration role task identity");
    };
    if !tenant.is_empty() || task_id.strip_prefix(TASK_PREFIX) != Some(run_id) {
        return protocol("Orchestration role task does not belong to the run");
    }
    Ok((task_id, checkpoint_for_claim(session, task_id, owner, &body["worker_claim"], allow_cancelled)?))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn enter(
    session: &Session<'_>,
    run_id: &str,
    owner: i64,
    tenant: &str,
    current: &str,
    requested: &str,
    payload: &Payload,
    body: &Value,
    now: i64,
) -> OpResult<Value> {
    if requested != "running"
        || payload.contains_key("final")
        || payload.contains_key("error")
        || payload.contains_key("native_text_role_finish")
        || !body.as_object().is_some_and(|body| body.len() == 3)
    {
        return protocol("Invalid orchestration role entry transition");
    }
    let (task_id, checkpoint) = publication(session, run_id, owner, tenant, body, false)?;
    let Some(events) = body["events"].as_array().filter(|events| {
        events.iter().map(|event| event["type"].as_str()).eq([Some("flow_start"), Some("step_start")])
    }) else {
        return protocol("Orchestration role entry requires ordered graph events");
    };
    if checkpoint["status"] != "running"
        || events[1]["node_id"] != checkpoint["metadata"]["orchestrationTextRole"]["nodeId"]
    {
        return protocol("Orchestration role entry differs from its checkpoint");
    }
    let entered = current == "pending";
    if entered {
        append_graph_events(session, run_id, owner, events)?;
        let count = session.execute(
            "UPDATE orchestration_runs SET status='running', updated_at=? WHERE id=? AND user_id=? AND tenant_id='' AND status='pending'",
            &crate::params![now, run_id, owner],
        )?;
        if count != 1 {
            return fail("database_conflict", "Orchestration role did not enter");
        }
    }
    Ok(json!({"entered":entered,"runId":run_id,"taskId":task_id,"status":if entered { "running" } else { current }}))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish(
    session: &Session<'_>,
    run_id: &str,
    owner: i64,
    tenant: &str,
    current: &str,
    requested: &str,
    payload: &Payload,
    body: &Value,
    now: i64,
) -> OpResult<Value> {
    use super::is_terminal_status;

    let final_text = payload.get("final").and_then(Value::as_str);
    if !is_terminal_status(requested) || final_text.is_none() || !body.as_object().is_some_and(|body| body.len() == 4) {
        return protocol("Invalid orchestration role terminal transition");
    }
    let (_, checkpoint) = publication(session, run_id, owner, tenant, body, true)?;
    let Some(events) = body["events"].as_array().filter(|events| {
        events.iter().map(|event| event["type"].as_str()).eq([Some("step_complete"), Some("flow_complete")])
    }) else {
        return protocol("Orchestration role settlement requires ordered graph events");
    };
    if checkpoint["status"] != requested
        || body["checkpoint_version"].as_u64().is_none()
        || body["checkpoint_version"] != checkpoint["version"]
        || events[0]["node_id"] != checkpoint["metadata"]["orchestrationTextRole"]["nodeId"]
        || events[0]["output"] != checkpoint["content"]
        || events[1]["lifecycle_status"] != requested
        || events[1]["ok"] != (requested == "done")
    {
        return protocol("Orchestration role settlement differs from its checkpoint");
    }
    if is_terminal_status(current) {
        if current != requested {
            return fail("database_conflict", "Orchestration role already settled differently");
        }
        return Ok(json!({"settled":true,"changed":false,"runId":run_id,"status":requested}));
    }
    if requested == "done" && current != "running" {
        return protocol("Successful orchestration role requires a committed entry");
    }
    append_graph_events(session, run_id, owner, events)?;
    let count = session.execute(
        "UPDATE orchestration_runs SET status=?, final=?, error=?, updated_at=?, finished_at=? WHERE id=? AND user_id=? AND tenant_id='' AND status=?",
        &crate::params![requested, final_text.unwrap_or_default(), super::json_text(&checkpoint["error"])?, now, now, run_id, owner, current],
    )?;
    if count != 1 {
        return fail("database_conflict", "Orchestration role did not settle");
    }
    Ok(json!({"settled":true,"changed":true,"runId":run_id,"status":requested}))
}

fn append_graph_events(session: &Session<'_>, run_id: &str, owner: i64, events: &[Value]) -> OpResult<()> {
    let row = session.fetch_one(
        "SELECT COALESCE(MAX(seq),0) AS last_sequence FROM orchestration_run_events WHERE run_id=? AND user_id=? AND tenant_id=''",
        &crate::params![run_id, owner],
    )?.ok_or_else(|| crate::error::StorageError::protocol("Missing orchestration role journal"))?;
    let mut sequence = row.int("last_sequence")?;
    for event in events {
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| crate::error::StorageError::protocol("Orchestration replay cursor overflow"))?;
        let body = json!({"run_id":run_id,"user_id":owner,"sequence":sequence,"event":event});
        if !super::runs::append_event(session, body.as_object().expect("orchestration event"))? {
            return fail("database_conflict", "Orchestration role event was not accepted");
        }
    }
    Ok(())
}

pub(crate) fn owned_checkpoint(session: &Session<'_>, task_id: &str, owner: i64) -> OpResult<Value> {
    let query = json!({"key":task_id,"user_id":owner,"include_metadata":true,"include_terminal_payload":false});
    records::task_results_replay_get(session, query.as_object().expect("role result scope"))
}

pub(super) fn progress(session: &Session<'_>, run_id: &str, owner: i64, tenant: &str, body: &Value) -> OpResult<Value> {
    use crate::ops::core::events;
    use crate::payload::integer;

    if !body.as_object().is_some_and(|body| body.len() == 3) {
        return protocol("Invalid orchestration role progress");
    }
    let row = session.fetch_one_for_update(
        "SELECT status FROM orchestration_runs WHERE id=? AND user_id=? AND tenant_id=?",
        &crate::params![run_id, owner, tenant],
    )?;
    if !row.is_some_and(|row| row.text("status") == "running") {
        return fail("database_conflict", "Orchestration role is no longer running");
    }
    let (task_id, checkpoint) = publication(session, run_id, owner, tenant, body, true)?;
    if checkpoint["status"] != "running" {
        return fail("database_conflict", "Orchestration role no longer accepts progress");
    }
    let node_id = &checkpoint["metadata"]["orchestrationTextRole"]["nodeId"];
    let Some(rows) = body["events"].as_array().filter(|rows| !rows.is_empty()) else {
        return protocol("Orchestration role progress requires task events");
    };
    let read_scope = json!({"task_id":task_id,"user_id":owner});
    let bounds = events::event_bounds(session, read_scope.as_object().expect("role stream scope"))?;
    let mut frontier = bounds["next_cursor"]
        .as_i64()
        .filter(|cursor| *cursor >= 2)
        .ok_or_else(|| crate::error::StorageError::protocol("Orchestration task start is missing"))?;
    let mut frames = Vec::with_capacity(rows.len());
    let mut graph = Vec::new();
    for row in rows {
        let Some(fields) = row.as_object().filter(|fields| fields.len() == 3) else {
            return protocol("Invalid orchestration role progress frame");
        };
        let sequence = integer(fields, "sequence", None, Some(2), None)?;
        let event = &row["event"];
        let Some(kind) = event["type"]
            .as_str()
            .filter(|kind| !kind.is_empty() && !matches!(*kind, "start" | "done" | "error" | "aborted"))
        else {
            return protocol("Invalid orchestration role progress event");
        };
        let Some(projected) = row["projected"].as_array() else {
            return protocol("Missing orchestration role progress projection");
        };
        if event["taskId"] != task_id
            || event["seq"] != sequence
            || sequence > frontier
            || !valid_projection(event, kind, node_id, projected)
        {
            return protocol("Orchestration role progress differs from its task event");
        }
        let append = json!({"task_id":task_id,"user_id":owner,"sequence":sequence,"event":event});
        let written =
            events::append_orchestration_role_event(session, append.as_object().expect("role progress event"))?;
        if written["inserted"] == true {
            if sequence != frontier {
                return fail("database_conflict", "Orchestration role task cursor changed");
            }
            frontier = frontier
                .checked_add(1)
                .ok_or_else(|| crate::error::StorageError::protocol("Orchestration task cursor overflow"))?;
            graph.extend(projected.iter().cloned());
        }
        frames.push(written);
    }
    if !graph.is_empty() {
        append_graph_events(session, run_id, owner, &graph)?;
        session.execute(
            "UPDATE orchestration_runs SET updated_at=? WHERE id=? AND user_id=? AND tenant_id=''",
            &crate::params![super::now_ms(), run_id, owner],
        )?;
    }
    Ok(json!({"results":frames}))
}

fn valid_projection(event: &Value, kind: &str, node_id: &Value, projected: &[Value]) -> bool {
    if projected.iter().any(|projection| projection["node_id"] != *node_id) {
        return false;
    }
    match kind {
        "round_start" | "round_end" | "delta_reset" | "retry_reset" => {
            matches!(projected, [row] if row["type"] == "step_event" && row["event"] == *event)
        }
        "phase" => matches!(projected, [row] if row["type"] == "step_phase"
            && row["phase"].as_str() == Some(event["phase"].as_str().filter(|phase| !phase.is_empty()).unwrap_or("working"))
            && row["detail"] == event["detail"].as_str().unwrap_or_default()),
        "delta" => {
            let fields = ["thinking", "content"]
                .into_iter()
                .filter(|field| event[*field].as_str().is_some_and(|text| !text.is_empty()));
            let mirrored = projected.iter().map(|row| {
                let field = row["kind"].as_str()?;
                (row["type"] == "step_delta" && row["chunk"] == event[field]).then_some(field)
            });
            fields.map(Some).eq(mirrored)
        }
        _ => projected.is_empty(),
    }
}
