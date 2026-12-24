//! SQL storage admission for a prepared single text role. All durable writes
//! use the orchestration command's existing Session and operation receipt.

use serde_json::{json, Map, Value};
use tofu_contracts::orchestration_role_chain::{self as chain, Cursor};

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
    id.starts_with(TASK_PREFIX) || id.starts_with(chain::TASK_PREFIX)
}

fn run_id_for_task(task_id: &str) -> Option<&str> {
    chain::task_identity(task_id)
        .map(|(run_id, _)| run_id)
        .or_else(|| task_id.strip_prefix(TASK_PREFIX).filter(|id| !id.is_empty()))
}

fn matches_job(task_id: &str, job: &Value) -> bool {
    let payload = &job["payload"];
    if run_id_for_task(task_id).is_none_or(|run_id| payload["runId"] != run_id) {
        return false;
    }
    match chain::task_identity(task_id) {
        Some((_, index)) => {
            job["taskKind"].as_str().is_some_and(chain::is_role_chain_job_kind)
                && payload["contract"] == chain::JOB_CONTRACT
                && payload["stepIndex"] == index
        }
        None => job["taskKind"] == TASK_KIND && payload["contract"] == CONTRACT,
    }
}

pub(super) struct Prepared<'a> {
    pub(super) definition: &'a Map<String, Value>,
    pub(super) events: &'a [Value],
    cursor: Option<Cursor>,
    invocation: Invocation<'a>,
}

struct Invocation<'a> {
    model: String,
    node_id: String,
    messages: &'a [Value],
}

pub(super) fn prepare<'a>(value: &'a Value, tenant: &str, sqlite: bool) -> OpResult<Prepared<'a>> {
    let Some(fields) = value.as_object().filter(|fields| {
        fields.len() == 6
            && match fields.get("version").and_then(Value::as_u64) {
                Some(1) => true,
                Some(2..=5) => sqlite,
                _ => false,
            }
    }) else {
        return protocol("Invalid orchestration text role plan");
    };
    if !tenant.is_empty() {
        return protocol("Orchestration text role requires an owner-only grant");
    }
    let Some(definition) = fields.get("definition").and_then(Value::as_object) else {
        return protocol("Orchestration text role definition is missing");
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
    let cursor = match fields["version"].as_u64() {
        Some(2) => Some(
            Cursor::new(definition).ok_or_else(|| crate::error::StorageError::protocol("Invalid linear role chain"))?,
        ),
        Some(3) => Some(
            Cursor::first_edge(definition)
                .ok_or_else(|| crate::error::StorageError::protocol("Invalid first-edge role chain"))?,
        ),
        Some(4) => Some(
            Cursor::with_checklist(definition)
                .ok_or_else(|| crate::error::StorageError::protocol("Invalid checklist role chain"))?,
        ),
        Some(5) => Some(
            Cursor::first_edge_with_checklist(definition)
                .ok_or_else(|| crate::error::StorageError::protocol("Invalid first-edge checklist role chain"))?,
        ),
        _ => None,
    };
    let mut roles = nodes.iter().filter(|node| node["type"] == "role");
    let expected = cursor.as_ref().and_then(Cursor::node_id).or_else(|| {
        let role = roles.next()?;
        roles.next().is_none().then(|| role["id"].as_str()).flatten()
    });
    let invocation = require_invocation(fields, nodes, expected, cursor.as_ref().is_some_and(Cursor::uses_checklist))?;
    Ok(Prepared { definition, events, cursor, invocation })
}

fn require_invocation<'a>(
    fields: &'a Payload,
    nodes: &[Value],
    expected: Option<&str>,
    checklist: bool,
) -> OpResult<Invocation<'a>> {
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
    if expected != Some(node_id.as_str())
        || !nodes
            .iter()
            .any(|node| node["id"] == node_id && chain::authorized_role_model(node, checklist) == Some(model.as_str()))
    {
        return protocol("Orchestration text role differs from the saved definition");
    }
    Ok(Invocation { model, node_id, messages })
}

pub(super) fn stage(
    session: &Session<'_>,
    run_id: &str,
    user_id: i64,
    now: i64,
    role: &Prepared<'_>,
) -> OpResult<Value> {
    if let Some(cursor) = &role.cursor {
        write_cursor(session, run_id, user_id, cursor)?;
    }
    stage_invocation(session, run_id, user_id, now, &role.invocation, role.cursor.as_ref())
}

fn stage_invocation(
    session: &Session<'_>,
    run_id: &str,
    user_id: i64,
    now: i64,
    role: &Invocation<'_>,
    cursor: Option<&Cursor>,
) -> OpResult<Value> {
    let (task_id, kind, contract) = cursor.map_or_else(
        || (format!("{TASK_PREFIX}{run_id}"), TASK_KIND, CONTRACT),
        |cursor| (chain::task_id(run_id, cursor.index), cursor.job_kind(), chain::JOB_CONTRACT),
    );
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
    let mut job = json!({
        "task_id": task_id,"user_id":user_id,"tenant_id":"","task_kind":kind,
        "idempotency_key":task_id,"now_ms":now,
        "payload":{"contract":contract,"runId":run_id,"nodeId":role.node_id,"checkpointVersion":1},
    });
    if let Some(cursor) = cursor {
        job["payload"]["stepIndex"] = json!(cursor.index);
    }
    let enqueued = worker_job_enqueue_owned(session, job.as_object().expect("role job"))?;
    if enqueued["created"] != true || enqueued["job"]["taskId"] != task_id || enqueued["job"]["status"] != "queued" {
        return fail("database_conflict", "The orchestration worker job did not commit");
    }
    Ok(json!({
        "created":true,"native_text_role":true,"runId":run_id,"taskId":task_id,"checkpointVersion":1,
    }))
}

pub(super) fn read_cursor(session: &Session<'_>, run_id: &str, owner: i64) -> OpResult<Option<Cursor>> {
    if session.backend != "sqlite" {
        return Ok(None);
    }
    let row = session.fetch_one(
        "SELECT resident_role_cursor FROM orchestration_runs WHERE id=? AND user_id=? AND tenant_id=''",
        &crate::params![run_id, owner],
    )?;
    let Some(encoded) = row.map(|row| row.text("resident_role_cursor")).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let cursor = serde_json::from_str(&encoded)
        .map_err(|_| crate::error::StorageError::protocol("Invalid resident orchestration role cursor"))?;
    Ok(Some(cursor))
}

fn write_cursor(session: &Session<'_>, run_id: &str, owner: i64, cursor: &Cursor) -> OpResult<()> {
    let encoded = serde_json::to_string(cursor)
        .map_err(|_| crate::error::StorageError::protocol("Could not encode the resident role cursor"))?;
    let count = session.execute(
        "UPDATE orchestration_runs SET resident_role_cursor=? WHERE id=? AND user_id=? AND tenant_id=''",
        &crate::params![encoded, run_id, owner],
    )?;
    if count != 1 {
        return fail("database_conflict", "The orchestration role cursor did not commit");
    }
    Ok(())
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
    let cursor = read_cursor(session, run_id, user_id)?;
    let task_id =
        cursor.as_ref().map_or_else(|| format!("{TASK_PREFIX}{run_id}"), |cursor| chain::task_id(run_id, cursor.index));
    let query = Payload::from_iter([("task_id".into(), json!(task_id)), ("user_id".into(), json!(user_id))]);
    let job = worker_job_get(session, &query)?;
    if !matches_job(&task_id, &job)
        || cursor.as_ref().is_some_and(|cursor| job["taskKind"] != cursor.job_kind())
        || job["tenantId"] != ""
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
    let Some(run_id) = run_id_for_task(task_id) else {
        return protocol("Invalid orchestration role task identity");
    };
    let job = crate::ops::worker_jobs::claimed_job(session, task_id, user_id, proof)?;
    if !matches_job(task_id, &job)
        || job["tenantId"] != ""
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
    if !tenant.is_empty() || run_id_for_task(task_id) != Some(run_id) {
        return protocol("Orchestration role task does not belong to the run");
    }
    let cursor = read_cursor(session, run_id, owner)?;
    if chain::task_identity(task_id).map(|(_, index)| index) != cursor.as_ref().map(|cursor| cursor.index) {
        return protocol("Orchestration role task is not the active step");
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
    let mut cursor = read_cursor(session, run_id, owner)?;
    let later = cursor.as_ref().is_some_and(|cursor| cursor.index > 0);
    let expected: &[&str] = if later { &["step_start"] } else { &["flow_start", "step_start"] };
    let Some(events) = body["events"]
        .as_array()
        .filter(|events| events.iter().map(|event| event["type"].as_str()).eq(expected.iter().copied().map(Some)))
    else {
        return protocol("Orchestration role entry requires ordered graph events");
    };
    if checkpoint["status"] != "running"
        || events[expected.len() - 1]["node_id"] != checkpoint["metadata"]["orchestrationTextRole"]["nodeId"]
    {
        return protocol("Orchestration role entry differs from its checkpoint");
    }
    let expected_status = if later { "running" } else { "pending" };
    let entered = current == expected_status && !cursor.as_ref().is_some_and(|cursor| cursor.entered);
    if entered {
        let prefix =
            cursor.as_ref().filter(|cursor| cursor.index == 0).into_iter().flat_map(|cursor| cursor.branch_events(0));
        let (step_event, opening) = events.split_last().expect("entry requires a step");
        let ordered: Vec<_> = opening.iter().cloned().chain(prefix).chain([step_event.clone()]).collect();
        append_graph_events(session, run_id, owner, &ordered)?;
        let count = session.execute(
            "UPDATE orchestration_runs SET status='running', updated_at=? WHERE id=? AND user_id=? AND tenant_id='' AND status=?",
            &crate::params![now, run_id, owner, expected_status],
        )?;
        if count != 1 {
            return fail("database_conflict", "Orchestration role did not enter");
        }
        if let Some(cursor) = &mut cursor {
            cursor.entered = true;
            write_cursor(session, run_id, owner, cursor)?;
        }
    }
    Ok(json!({"entered":entered,"runId":run_id,"taskId":task_id,"status":if entered { "running" } else { current }}))
}

pub(super) fn stop_chain(
    session: &Session<'_>,
    run_id: &str,
    owner: i64,
    tenant: &str,
    status: &str,
    now: i64,
) -> OpResult<Value> {
    if !tenant.is_empty() {
        return protocol("Orchestration role chain requires an owner-only grant");
    }
    let Some(cursor) = read_cursor(session, run_id, owner)? else {
        return protocol("Orchestration role chain was not admitted");
    };
    if super::is_terminal_status(status) {
        return Ok(json!({"accepted":false,"alreadyTerminal":true,"taskStatus":status}));
    }
    let payload = json!({
        "task_id":chain::task_id(run_id, cursor.index),"user_id":owner,
        "now_ms":now,"reason":"orchestration_stopped",
    });
    crate::ops::worker_jobs::worker_job_request_cancel(session, payload.as_object().expect("chain stop"))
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
    let cursor = read_cursor(session, run_id, owner)?;
    if !is_terminal_status(requested)
        || final_text.is_none()
        || !body
            .as_object()
            .is_some_and(|body| body.len() == 4 || (cursor.is_some() && body.len() == 5 && body.contains_key("next")))
    {
        return protocol("Invalid orchestration role terminal transition");
    }
    let (task_id, checkpoint) = publication(session, run_id, owner, tenant, body, true)?;
    if let Some(cursor) = cursor {
        return finish_chain(
            session,
            run_id,
            owner,
            current,
            requested,
            final_text.unwrap_or_default(),
            body,
            now,
            task_id,
            &checkpoint,
            cursor,
        );
    }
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

#[allow(clippy::too_many_arguments)]
fn finish_chain(
    session: &Session<'_>,
    run_id: &str,
    owner: i64,
    current: &str,
    requested: &str,
    final_text: &str,
    body: &Value,
    now: i64,
    task_id: &str,
    checkpoint: &Value,
    mut cursor: Cursor,
) -> OpResult<Value> {
    let job = crate::ops::worker_jobs::claimed_job(session, task_id, owner, &body["worker_claim"])?;
    let cancelled = job["cancelSequence"].as_i64().unwrap_or_default() > 0;
    if cancelled && requested != "aborted" {
        return Ok(json!({"settled":false,"cancelled":true}));
    }
    if super::is_terminal_status(current)
        || (checkpoint["status"] != requested && !(requested == "aborted" && cancelled))
        || (requested == "done" && !cursor.entered)
        || body["checkpoint_version"].as_u64().is_none()
        || body["checkpoint_version"] != checkpoint["version"]
        || checkpoint["metadata"]["orchestrationTextRole"]["nodeId"].as_str() != cursor.node_id()
    {
        return protocol("Orchestration role chain terminal checkpoint changed");
    }
    let handoff = requested == "done" && cursor.remaining_steps() > 0;
    let expected: &[&str] = if handoff { &["step_complete"] } else { &["step_complete", "flow_complete"] };
    let Some(events) = body["events"]
        .as_array()
        .filter(|events| events.iter().map(|event| event["type"].as_str()).eq(expected.iter().copied().map(Some)))
    else {
        return protocol("Orchestration role chain settlement requires ordered events");
    };
    if events[0]["node_id"].as_str() != cursor.node_id()
        || events[0]["output"] != checkpoint["content"]
        || chain::step_completion_status(&checkpoint["status"]) != events[0]["status"].as_str()
        || (!handoff && (events[1]["lifecycle_status"] != requested || events[1]["ok"] != (requested == "done")))
    {
        return protocol("Orchestration role chain settlement differs from its checkpoint");
    }
    let branches = if requested == "done" {
        cursor.branch_events(cursor.index + 1).collect::<Vec<_>>()
    } else {
        Default::default()
    };
    let mut next = Value::Null;
    if handoff {
        let Some(fields) = body["next"].as_object().filter(|fields| fields.len() == 3) else {
            return protocol("Orchestration successor invocation is missing");
        };
        let row = session
            .fetch_one(
                "SELECT definition FROM orchestration_runs WHERE id=? AND user_id=? AND tenant_id=''",
                &crate::params![run_id, owner],
            )?
            .ok_or_else(|| crate::error::StorageError::protocol("Missing orchestration definition"))?;
        let definition = crate::codec::load(row.get("definition"))?;
        let Some(nodes) = definition["nodes"].as_array() else {
            return protocol("Orchestration successor definition is missing");
        };
        let invocation = require_invocation(fields, nodes, cursor.next_node_id(), cursor.uses_checklist())?;
        cursor.advance().ok_or_else(|| crate::error::StorageError::protocol("Missing successor cursor"))?;
        next = stage_invocation(session, run_id, owner, now, &invocation, Some(&cursor))?;
        write_cursor(session, run_id, owner, &cursor)?;
    } else if body.get("next").is_some() {
        return protocol("Terminal orchestration cannot stage a successor");
    }
    let (step_event, tail) = events.split_first().expect("settlement requires a step");
    let ordered: Vec<_> = [step_event.clone()].into_iter().chain(branches).chain(tail.iter().cloned()).collect();
    append_graph_events(session, run_id, owner, &ordered)?;
    let status = if handoff { current } else { requested };
    let changed = if handoff {
        session.execute(
            "UPDATE orchestration_runs SET updated_at=? WHERE id=? AND user_id=? AND tenant_id='' AND status=?",
            &crate::params![now, run_id, owner, current],
        )?
    } else {
        let error = if cancelled && checkpoint["status"] != "aborted" {
            json!("The orchestration was stopped.")
        } else {
            checkpoint["error"].clone()
        };
        session.execute(
            "UPDATE orchestration_runs SET status=?, final=?, error=?, updated_at=?, finished_at=? WHERE id=? AND user_id=? AND tenant_id='' AND status=?",
            &crate::params![status, final_text, super::json_text(&error)?, now, now, run_id, owner, current],
        )?
    };
    if changed != 1 {
        return fail("database_conflict", "Orchestration role chain did not settle");
    }
    let terminal = match requested {
        "done" => "succeeded",
        "aborted" => "cancelled",
        _ => "failed",
    };
    let completion = json!({
        "task_id":task_id,"user_id":owner,"now_ms":now,"result_ref":task_id,"terminal_status":terminal,
        "worker_id":body["worker_claim"]["worker_id"],"fencing_token":body["worker_claim"]["fencing_token"],
        "error":if checkpoint["error"].is_null() {json!({})} else {json!({"detail":checkpoint["error"]})},
    });
    let receipt =
        crate::ops::worker_jobs::complete_job(session, completion.as_object().expect("role chain completion"))?;
    if receipt["ok"] != true {
        return fail("database_conflict", "Orchestration role chain worker completion did not commit");
    }
    Ok(json!({"settled":true,"changed":true,"runId":run_id,"status":status,"nextTask":next}))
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
    let cursor = read_cursor(session, run_id, owner)?;
    if checkpoint["status"] != "running" || cursor.as_ref().is_some_and(|cursor| !cursor.entered) {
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
            || !valid_projection(event, kind, node_id, projected, cursor.as_ref().is_some_and(Cursor::uses_checklist))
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

fn valid_projection(event: &Value, kind: &str, node_id: &Value, projected: &[Value], checklist: bool) -> bool {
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
        kind if checklist && chain::is_role_tool_projection(kind) => {
            matches!(projected, [row] if row["type"] == "step_tool_event" && row["event"] == *event)
        }
        _ => projected.is_empty(),
    }
}
