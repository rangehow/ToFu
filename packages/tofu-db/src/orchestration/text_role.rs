//! Atomic admission for one persisted orchestration role. The run, headless
//! checkpoint, initial replay and worker queue entry use the caller's transaction.

use super::{invalid_input, text, MAX_ORCHESTRATION_RUN_ID_CHARACTERS};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::{indexed_stream, task_result, worker_job};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::orchestration_role_chain::{self as chain, Cursor};

pub(super) const FIELD: &str = "native_text_role";
pub(crate) const CONTRACT: &str = "tofu.orchestration-text-role-job/v1";
pub(crate) const TASK_KIND: &str = "orchestration-text-role";
const TASK_PREFIX: &str = "orchestration-role:";
const TERMINAL_EVENTS: [&str; 2] = ["step_complete", "flow_complete"];

pub(crate) fn is_task_id(task_id: &str) -> bool {
    task_id.starts_with(TASK_PREFIX) || task_id.starts_with(chain::TASK_PREFIX)
}

pub(crate) fn run_id(task_id: &str) -> Option<&str> {
    chain::task_identity(task_id)
        .map(|(run_id, _)| run_id)
        .or_else(|| {
            task_id
                .strip_prefix(TASK_PREFIX)
                .filter(|id| !id.is_empty())
        })
}

pub(crate) fn matches_job(task_id: &str, job_kind: &str, payload: &Value) -> bool {
    if run_id(task_id) != payload["runId"].as_str() || payload["runId"].as_str().is_none() {
        return false;
    }
    match chain::task_identity(task_id) {
        Some((_, index)) => {
            chain::is_role_chain_job_kind(job_kind)
                && payload["contract"] == chain::JOB_CONTRACT
                && payload["stepIndex"] == index
        }
        None => job_kind == TASK_KIND && payload["contract"] == CONTRACT,
    }
}

pub(super) fn has_resident_role(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    state: &super::RunState,
    require_open_job: bool,
) -> io::Result<bool> {
    if !run.tenant_label.is_empty() {
        return Ok(false);
    }
    let task_id = state.role_chain.as_ref().map_or_else(
        || format!("{TASK_PREFIX}{}", run.id),
        |cursor| chain::task_id(&run.id, cursor.index),
    );
    let Some(job) = worker_job::get(database, tx, &task_id, run.owner)? else {
        return Ok(false);
    };
    let job: Value = serde_json::from_slice(&job)?;
    if !matches_job(
        &task_id,
        job["taskKind"].as_str().unwrap_or_default(),
        &job["payload"],
    ) || state
        .role_chain
        .as_ref()
        .is_some_and(|cursor| job["taskKind"] != cursor.job_kind())
        || (require_open_job && !matches!(job["status"].as_str(), Some("queued" | "running")))
    {
        return Ok(false);
    }
    let binding = task_result::orchestration_role_metadata(database, tx, &task_id, run.owner)?;
    Ok(binding.is_some_and(|(_, metadata)| {
        metadata["orchestrationTextRole"]["runId"] == run.id
            && metadata["orchestrationTextRole"]["nodeId"] == job["payload"]["nodeId"]
    }))
}

pub(super) struct Plan<'a> {
    pub(super) definition: &'a Map<String, Value>,
    pub(super) events: &'a [Value],
    pub(super) cursor: Option<Cursor>,
    invocation: Invocation<'a>,
}

struct Invocation<'a> {
    model: &'a str,
    node_id: &'a str,
    messages: &'a [Value],
}

pub(super) fn plan<'a>(value: &'a Value, tenant: &str) -> io::Result<Plan<'a>> {
    let Some(fields) = value.as_object().filter(|fields| {
        fields.len() == 6 && matches!(fields.get("version").and_then(Value::as_u64), Some(1..=5))
    }) else {
        return Err(invalid_input("invalid orchestration text role plan"));
    };
    if !tenant.is_empty() {
        return Err(invalid_input(
            "orchestration text role requires an owner-only grant",
        ));
    }
    let definition = fields
        .get("definition")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_input("orchestration text role definition is missing"))?;
    let events = fields
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| {
            events.iter().map(|event| event["type"].as_str()).eq([
                Some("execution_journal_start"),
                Some("execution_journal_ready"),
            ])
        })
        .ok_or_else(|| invalid_input("orchestration text role requires its journal opening"))?;
    let nodes = definition
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_input("orchestration text role nodes are missing"))?;
    let cursor = match fields["version"].as_u64() {
        Some(2) => Some(
            Cursor::new(definition).ok_or_else(|| invalid_input("invalid linear role chain"))?,
        ),
        Some(3) => Some(
            Cursor::first_edge(definition)
                .ok_or_else(|| invalid_input("invalid first-edge role chain"))?,
        ),
        Some(4) => Some(
            Cursor::with_checklist(definition)
                .ok_or_else(|| invalid_input("invalid checklist role chain"))?,
        ),
        Some(5) => Some(
            Cursor::first_edge_with_checklist(definition)
                .ok_or_else(|| invalid_input("invalid first-edge checklist role chain"))?,
        ),
        _ => None,
    };
    let mut roles = nodes.iter().filter(|node| node["type"] == "role");
    let expected = cursor.as_ref().and_then(Cursor::node_id).or_else(|| {
        let role = roles.next()?;
        roles
            .next()
            .is_none()
            .then(|| role["id"].as_str())
            .flatten()
    });
    let invocation = require_invocation(
        fields,
        nodes,
        expected,
        cursor.as_ref().is_some_and(Cursor::uses_checklist),
    )?;
    Ok(Plan {
        definition,
        events,
        cursor,
        invocation,
    })
}

fn require_invocation<'a>(
    fields: &'a Map<String, Value>,
    nodes: &[Value],
    expected_node: Option<&str>,
    checklist: bool,
) -> io::Result<Invocation<'a>> {
    let node_id = text(fields, "node_id", MAX_ORCHESTRATION_RUN_ID_CHARACTERS)?;
    let model = text(fields, "model", 256)?;
    let messages = fields
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| {
            messages
                .iter()
                .map(|message| message["role"].as_str())
                .eq([Some("system"), Some("user")])
                && messages.iter().all(|message| {
                    message
                        .as_object()
                        .is_some_and(|message| message.len() == 2)
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| !content.trim().is_empty())
                })
        })
        .ok_or_else(|| {
            invalid_input("orchestration text role requires a plain-text child invocation")
        })?;
    if expected_node != Some(node_id)
        || !nodes.iter().any(|node| {
            node["id"] == node_id && chain::authorized_role_model(node, checklist) == Some(model)
        })
    {
        return Err(invalid_input(
            "orchestration text role differs from the saved definition",
        ));
    }
    Ok(Invocation {
        model,
        node_id,
        messages,
    })
}

pub(super) fn stage(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run_id: &str,
    now: u64,
    plan: &Plan<'_>,
) -> io::Result<Value> {
    stage_invocation(
        database,
        tx,
        run_id,
        now,
        &plan.invocation,
        plan.cursor.as_ref(),
    )
}

fn stage_invocation(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run_id: &str,
    now: u64,
    plan: &Invocation<'_>,
    cursor: Option<&Cursor>,
) -> io::Result<Value> {
    let owner = tx.owner_user_id();
    let (task_id, kind, contract) = cursor.map_or_else(
        || (format!("{TASK_PREFIX}{run_id}"), TASK_KIND, CONTRACT),
        |cursor| {
            (
                chain::task_id(run_id, cursor.index),
                cursor.job_kind(),
                chain::JOB_CONTRACT,
            )
        },
    );
    let checkpoint = json!({
        "task_id":task_id,"user_id":owner,"conv_id":"",
        "status":"running","created_at":now,"completed_at":0,
        "messages_snapshot":plan.messages,
        "metadata":{"model":plan.model,"orchestrationTextRole":{
            "runId":run_id,"nodeId":plan.node_id,
        }},
    });
    let checkpoint_bytes = serde_json::to_vec(&checkpoint)?;
    let receipt = task_result::create_orchestration_role_checkpoint(
        database,
        tx,
        &task_id,
        checkpoint_bytes,
        now,
    )?;
    let receipt: Value = serde_json::from_slice(&receipt)?;
    if receipt["owned"] != true || receipt["version"] != 1 || receipt["key"] != task_id {
        return Err(invalid_input(
            "orchestration role checkpoint admission was not acknowledged",
        ));
    }
    let start = json!({"type":"start","taskId":task_id,"seq":1,"model":plan.model});
    let appended = indexed_stream::append(
        database,
        tx,
        &indexed_stream::AppendRequest {
            task_id: task_id.clone(),
            application_sequence: 1,
            event_type: "start".into(),
            payload_json: serde_json::to_vec(&start)?,
            created_at_ms: i64::try_from(now)
                .map_err(|_| invalid_input("invalid orchestration run clock"))?,
        },
    )?;
    let appended: Value = serde_json::from_slice(&appended)?;
    if appended["inserted"] != true {
        return Err(invalid_input(
            "orchestration role start replay was not acknowledged",
        ));
    }
    let mut payload = json!({
        "contract":contract,"runId":run_id,"nodeId":plan.node_id,"checkpointVersion":receipt["version"],
    });
    if let Some(cursor) = cursor {
        payload["stepIndex"] = json!(cursor.index);
    }
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&payload)?));
    let job = worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: task_id.clone(),
            user_id: owner,
            tenant_id: String::new(),
            task_kind: kind.into(),
            payload,
            idempotency_key: task_id.clone(),
            request_digest: digest,
            priority: 100,
            available_at_ms: now,
            now_ms: now,
        },
    )?;
    let job: Value = serde_json::from_slice(&job)?;
    if job["created"] != true || job["job"]["taskId"] != task_id || job["job"]["status"] != "queued"
    {
        return Err(invalid_input(
            "orchestration role queue admission was not acknowledged",
        ));
    }
    Ok(json!({
        "created":true,"native_text_role":true,"runId":run_id,"taskId":task_id,
        "checkpointVersion":receipt["version"],
    }))
}

/// Persist the one model invocation's entry before the worker may use its
/// provider. A replacement worker can observe the entry and settle it without
/// submitting a second request.
pub(super) fn enter(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    mut state: super::RunState,
    entry: &Value,
    now_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    use super::{append_event, bounded_response, write_run_state};

    let entry = entry
        .as_object()
        .filter(|entry| entry.len() == 3)
        .ok_or_else(|| invalid_input("invalid orchestration role entry"))?;
    let task_id = text(entry, "task_id", 256)?;
    if !matches_active_task(run, &state, task_id) || !run.tenant_label.is_empty() {
        return Err(invalid_input(
            "orchestration role entry belongs to another run",
        ));
    }
    let claim = worker_job::PublicationClaim::parse(entry.get("worker_claim"))?;
    let metadata = worker_job::require_orchestration_role_claim(
        database,
        tx,
        task_id,
        claim.as_ref(),
        worker_job::RolePublication::Progress,
    )?;
    let is_later_step = state
        .role_chain
        .as_ref()
        .is_some_and(|cursor| cursor.index > 0);
    let expected: &[&str] = if is_later_step {
        &["step_start"]
    } else {
        &["flow_start", "step_start"]
    };
    let events = entry
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| {
            events
                .iter()
                .map(|event| event["type"].as_str())
                .eq(expected.iter().copied().map(Some))
        })
        .ok_or_else(|| invalid_input("orchestration role entry requires its graph events"))?;
    if events[expected.len() - 1]["node_id"] != metadata["orchestrationTextRole"]["nodeId"] {
        return Err(invalid_input("orchestration role entry node differs"));
    }

    let expected_status = if is_later_step { "running" } else { "pending" };
    if state.status != expected_status
        || state
            .role_chain
            .as_ref()
            .is_some_and(|cursor| cursor.entered)
    {
        return bounded_response(&json!({
            "entered":false,"runId":run.id,"taskId":task_id,"status":state.status,
        }));
    }
    let prefix = state
        .role_chain
        .as_ref()
        .filter(|cursor| cursor.index == 0)
        .into_iter()
        .flat_map(|cursor| cursor.branch_events(0))
        .collect::<Vec<_>>();
    let (step_event, opening) = events.split_last().expect("entry requires a step");
    for event in opening
        .iter()
        .cloned()
        .chain(prefix)
        .chain([step_event.clone()])
    {
        let sequence = state.next_event_sequence;
        append_event(database, tx, run, &mut state, sequence, event, now_ms)?;
    }
    state.status = "running".into();
    state.updated_at = now_ms;
    if let Some(cursor) = &mut state.role_chain {
        cursor.entered = true;
    }
    write_run_state(database, tx, run, expected_status, &state, now_ms)?;
    bounded_response(&json!({
        "entered":true,"runId":run.id,"taskId":task_id,"status":state.status,
    }))
}

fn matches_active_task(run: &super::RunCore, state: &super::RunState, task_id: &str) -> bool {
    match &state.role_chain {
        Some(cursor) => chain::task_identity(task_id) == Some((run.id.as_str(), cursor.index)),
        None => chain::task_identity(task_id).is_none() && run_id(task_id) == Some(run.id.as_str()),
    }
}

pub(super) fn stop_chain(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    state: &super::RunState,
    now: u64,
) -> io::Result<Option<Vec<u8>>> {
    let cursor = state
        .role_chain
        .as_ref()
        .filter(|_| run.tenant_label.is_empty())
        .ok_or_else(|| invalid_input("orchestration role chain was not admitted"))?;
    if super::is_terminal(&state.status) {
        return super::bounded_response(&json!({
            "accepted":false,"alreadyTerminal":true,"taskStatus":state.status,
        }));
    }
    worker_job::request_cancel(
        database,
        tx,
        &chain::task_id(&run.id, cursor.index),
        run.owner,
        now,
        "orchestration_stopped",
    )
}

/// An accepted live task frame and its graph projection commit together.
/// A replayed task sequence acknowledges the original projection.
pub(super) fn progress(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    mut state: super::RunState,
    progress: &Value,
    now_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    use super::{append_event, bounded_response, integer, write_run_state};

    let progress = progress
        .as_object()
        .filter(|fields| fields.len() == 3)
        .ok_or_else(|| invalid_input("invalid orchestration role progress"))?;
    let task_id = text(progress, "task_id", 256)?;
    if !matches_active_task(run, &state, task_id)
        || !run.tenant_label.is_empty()
        || state.status != "running"
        || state
            .role_chain
            .as_ref()
            .is_some_and(|cursor| !cursor.entered)
    {
        return Err(invalid_input(
            "orchestration role progress belongs to another running role",
        ));
    }
    let claim = worker_job::PublicationClaim::parse(progress.get("worker_claim"))?;
    let metadata = worker_job::require_orchestration_role_claim(
        database,
        tx,
        task_id,
        claim.as_ref(),
        worker_job::RolePublication::Replay,
    )?;
    let node_id = &metadata["orchestrationTextRole"]["nodeId"];
    let rows = progress
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| !events.is_empty())
        .ok_or_else(|| invalid_input("orchestration role progress requires task events"))?;
    let now =
        i64::try_from(now_ms).map_err(|_| invalid_input("invalid orchestration run clock"))?;
    let bounds: Value =
        serde_json::from_slice(&indexed_stream::bounds(database, tx, task_id, false, None)?)?;
    let mut frontier = bounds["next_cursor"]
        .as_u64()
        .filter(|next| *next >= 2)
        .ok_or_else(|| invalid_input("orchestration role progress requires a start event"))?;
    let mut results = Vec::with_capacity(rows.len());
    let previous_sequence = state.next_event_sequence;
    for frame in rows {
        let frame = frame
            .as_object()
            .filter(|frame| frame.len() == 3)
            .ok_or_else(|| invalid_input("invalid orchestration role progress frame"))?;
        let sequence = integer(frame, "sequence", None)?;
        let event = frame
            .get("event")
            .filter(|event| event.is_object())
            .ok_or_else(|| invalid_input("invalid orchestration role replay event"))?;
        let kind = event["type"]
            .as_str()
            .filter(|kind| {
                !kind.is_empty()
                    && kind.len() <= 128
                    && !matches!(*kind, "start" | "done" | "error" | "aborted")
            })
            .ok_or_else(|| invalid_input("invalid orchestration role progress event type"))?;
        let projections = frame
            .get("projected")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_input("missing orchestration role progress projection"))?;
        if event["taskId"] != task_id
            || event["seq"] != sequence
            || sequence < 2
            || !valid_projection(
                event,
                kind,
                node_id,
                projections,
                state
                    .role_chain
                    .as_ref()
                    .is_some_and(Cursor::uses_checklist),
            )
        {
            return Err(invalid_input(
                "orchestration role progress differs from its task event",
            ));
        }
        let bytes = indexed_stream::append(
            database,
            tx,
            &indexed_stream::AppendRequest {
                task_id: task_id.to_owned(),
                application_sequence: sequence,
                event_type: kind.to_owned(),
                payload_json: serde_json::to_vec(event)?,
                created_at_ms: now,
            },
        )?;
        let result: Value = serde_json::from_slice(&bytes)?;
        if result["inserted"] == true {
            if sequence != frontier {
                return Err(invalid_input(
                    "orchestration role progress skipped its task cursor",
                ));
            }
            frontier = frontier
                .checked_add(1)
                .ok_or_else(|| invalid_input("orchestration role progress cursor overflow"))?;

            let remaining_steps = state.role_chain.as_ref().map_or(0, Cursor::remaining_steps);
            let remaining_picks = state
                .role_chain
                .as_ref()
                .map_or(0, Cursor::remaining_branch_count);
            let reserved = TERMINAL_EVENTS.len() + 2 * remaining_steps + remaining_picks;
            let final_sequence = state
                .next_event_sequence
                .checked_add((projections.len() + reserved) as u64);
            if final_sequence.is_none_or(|end| end > super::MAX_ORCHESTRATION_EVENTS_PER_RUN as u64)
            {
                return Err(crate::resource_exhaustion::domain_bound(
                    "orchestration role progress would displace its terminal events",
                ));
            }
            for projection in projections {
                let graph_sequence = state.next_event_sequence;
                append_event(
                    database,
                    tx,
                    run,
                    &mut state,
                    graph_sequence,
                    projection.clone(),
                    now_ms,
                )?;
            }
        }
        results.push(result);
    }
    if state.next_event_sequence != previous_sequence {
        state.updated_at = now_ms;
        write_run_state(database, tx, run, "running", &state, now_ms)?;
    }
    bounded_response(&json!({"results":results}))
}

fn valid_projection(
    event: &Value,
    kind: &str,
    node_id: &Value,
    projected: &[Value],
    checklist: bool,
) -> bool {
    if projected
        .iter()
        .any(|projection| projection["node_id"] != *node_id)
    {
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
            let projected_fields = projected.iter().map(|row| {
                let field = row["kind"].as_str()?;
                (row["type"] == "step_delta" && row["chunk"] == event[field]).then_some(field)
            });
            fields.map(Some).eq(projected_fields)
        }
        kind if checklist && chain::is_role_tool_projection(kind) => {
            matches!(projected, [row] if row["type"] == "step_tool_event" && row["event"] == *event)
        }
        _ => projected.is_empty(),
    }
}

/// Publish the Flow outcome only from this role's committed terminal checkpoint.
pub(super) fn finish(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    mut state: super::RunState,
    request: &super::Request,
    status: &str,
    finish: &Value,
) -> io::Result<Option<Vec<u8>>> {
    use super::{append_event, bounded_response, is_terminal, write_run_state};

    let finish = finish
        .as_object()
        .filter(|finish| {
            finish.len() == 4
                || (state.role_chain.is_some() && finish.len() == 5 && finish.contains_key("next"))
        })
        .ok_or_else(|| invalid_input("invalid orchestration role settlement"))?;
    let task_id = text(finish, "task_id", 256)?;
    if !matches_active_task(run, &state, task_id)
        || !run.tenant_label.is_empty()
        || !is_terminal(status)
    {
        return Err(invalid_input(
            "orchestration role settlement belongs to another run",
        ));
    }
    let claim = worker_job::PublicationClaim::parse(finish.get("worker_claim"))?;
    let metadata = worker_job::require_orchestration_role_claim(
        database,
        tx,
        task_id,
        claim.as_ref(),
        worker_job::RolePublication::SavedTerminal,
    )?;
    let checkpoint = task_result::replay_get(database, tx, task_id, run.owner, true, true)?
        .ok_or_else(|| invalid_input("orchestration role settlement requires a checkpoint"))?;
    let checkpoint: Value = serde_json::from_slice(&checkpoint)?;
    if checkpoint["version"].as_u64().is_none()
        || checkpoint.get("version") != finish.get("checkpoint_version")
    {
        return Err(invalid_input(
            "orchestration role terminal checkpoint changed",
        ));
    }
    if state.role_chain.is_some() {
        return finish_chain(
            database,
            tx,
            run,
            state,
            request,
            status,
            finish,
            task_id,
            claim.as_ref().expect("validated role claim"),
            &checkpoint,
        );
    }
    if checkpoint["status"] != status {
        return Err(invalid_input(
            "orchestration role terminal checkpoint changed",
        ));
    }
    let events = finish
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| {
            events
                .iter()
                .map(|event| event["type"].as_str())
                .eq(TERMINAL_EVENTS.map(Some))
        })
        .ok_or_else(|| invalid_input("orchestration role settlement requires its graph events"))?;
    if events[0]["node_id"] != metadata["orchestrationTextRole"]["nodeId"]
        || events[0]["output"] != checkpoint["content"]
        || events[1]["lifecycle_status"] != status
        || events[1]["ok"] != (status == "done")
    {
        return Err(invalid_input(
            "orchestration role settlement differs from its checkpoint",
        ));
    }
    if is_terminal(&state.status) {
        if state.status != status {
            return Err(invalid_input(
                "orchestration role already settled differently",
            ));
        }
        return bounded_response(
            &json!({"settled":true,"changed":false,"runId":run.id,"status":status}),
        );
    }
    if status == "done" && state.status != "running" {
        return Err(invalid_input(
            "successful orchestration role requires a committed entry",
        ));
    }
    let final_text = request
        .payload
        .get("final")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            invalid_input("orchestration role settlement requires a final projection")
        })?;
    for event in events {
        let sequence = state.next_event_sequence;
        append_event(
            database,
            tx,
            run,
            &mut state,
            sequence,
            event.clone(),
            request.now_ms,
        )?;
    }
    let old = std::mem::replace(&mut state.status, status.to_owned());
    state.final_text = final_text.to_owned();
    state.error = checkpoint["error"].clone();
    state.updated_at = request.now_ms;
    state.finished_at = request.now_ms;
    write_run_state(database, tx, run, &old, &state, request.now_ms)?;
    bounded_response(&json!({"settled":true,"changed":true,"runId":run.id,"status":status}))
}

#[allow(clippy::too_many_arguments)]
fn finish_chain(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    mut state: super::RunState,
    request: &super::Request,
    status: &str,
    finish: &Map<String, Value>,
    task_id: &str,
    claim: &worker_job::PublicationClaim,
    checkpoint: &Value,
) -> io::Result<Option<Vec<u8>>> {
    use super::{append_event, bounded_response, is_terminal, write_run_state};

    let cursor = state.role_chain.as_mut().expect("admitted role chain");
    let now = request.now_ms;
    let job = worker_job::get(database, tx, task_id, run.owner)?
        .ok_or_else(|| invalid_input("orchestration role chain job is missing"))?;
    let job: Value = serde_json::from_slice(&job)?;
    let cancelled = job["cancelRequestedAtMs"].as_u64().unwrap_or_default() > 0;
    if cancelled && status != "aborted" {
        return bounded_response(&json!({"settled":false,"cancelled":true}));
    }
    if is_terminal(&state.status)
        || (checkpoint["status"] != status && !(status == "aborted" && cancelled))
        || (status == "done" && !cursor.entered)
        || checkpoint["metadata"]["orchestrationTextRole"]["nodeId"].as_str() != cursor.node_id()
    {
        return Err(invalid_input(
            "orchestration role chain terminal checkpoint changed",
        ));
    }
    let next = if status == "done" && cursor.remaining_steps() > 0 {
        let fields = finish
            .get("next")
            .and_then(Value::as_object)
            .filter(|fields| fields.len() == 3)
            .ok_or_else(|| invalid_input("orchestration successor invocation is missing"))?;
        let nodes = run.definition["nodes"]
            .as_array()
            .ok_or_else(|| invalid_input("orchestration successor definition is missing"))?;
        Some(require_invocation(
            fields,
            nodes,
            cursor.next_node_id(),
            cursor.uses_checklist(),
        )?)
    } else {
        if finish.contains_key("next") {
            return Err(invalid_input(
                "terminal orchestration cannot stage a successor",
            ));
        }
        None
    };
    let expected: &[&str] = if next.is_some() {
        &["step_complete"]
    } else {
        &TERMINAL_EVENTS
    };
    let events = finish
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| {
            events
                .iter()
                .map(|event| event["type"].as_str())
                .eq(expected.iter().copied().map(Some))
        })
        .ok_or_else(|| {
            invalid_input("orchestration role chain settlement requires ordered events")
        })?;
    if events[0]["node_id"].as_str() != cursor.node_id()
        || events[0]["output"] != checkpoint["content"]
        || chain::step_completion_status(&checkpoint["status"]) != events[0]["status"].as_str()
        || (next.is_none()
            && (events[1]["lifecycle_status"] != status || events[1]["ok"] != (status == "done")))
    {
        return Err(invalid_input(
            "orchestration role chain graph settlement differs from its checkpoint",
        ));
    }
    let branch_events = if status == "done" {
        cursor.branch_events(cursor.index + 1).collect()
    } else {
        Vec::new()
    };
    let next_receipt = if let Some(next) = next {
        cursor
            .advance()
            .ok_or_else(|| invalid_input("orchestration successor cursor is missing"))?;
        Some(stage_invocation(
            database,
            tx,
            &run.id,
            now,
            &next,
            Some(cursor),
        )?)
    } else {
        state.final_text = request
            .payload
            .get("final")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_input("orchestration role chain final projection is missing"))?
            .to_owned();
        state.error = if cancelled && checkpoint["status"] != "aborted" {
            json!("The orchestration was stopped.")
        } else {
            checkpoint["error"].clone()
        };
        state.finished_at = now;
        None
    };
    let (step_event, tail) = events.split_first().expect("settlement requires a step");
    for event in [step_event.clone()]
        .into_iter()
        .chain(branch_events)
        .chain(tail.iter().cloned())
    {
        let sequence = state.next_event_sequence;
        append_event(database, tx, run, &mut state, sequence, event, now)?;
    }
    let old = state.status.clone();
    if next_receipt.is_none() {
        state.status = status.to_owned();
    }
    state.updated_at = now;
    write_run_state(database, tx, run, &old, &state, now)?;
    let job_status = match status {
        "done" => "succeeded",
        "aborted" => "cancelled",
        _ => "failed",
    };
    let receipt: Value = serde_json::from_slice(&worker_job::complete_job(
        database,
        tx,
        worker_job::CompleteRequest {
            task_id,
            worker_id: &claim.worker_id,
            fence: claim.fencing_token,
            now_ms: now,
            terminal_status: job_status,
            result_ref: task_id,
            replay_cursor: 0,
            error: if checkpoint["error"].is_null() {
                json!({})
            } else {
                json!({"detail":checkpoint["error"]})
            },
        },
    )?)?;
    if receipt["ok"] != true {
        return Err(invalid_input(
            "orchestration role chain worker completion did not commit",
        ));
    }
    bounded_response(&json!({
        "settled":true,"changed":true,"runId":run.id,"status":state.status,"nextTask":next_receipt,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::{execute, Request};
    use super::*;

    fn payload() -> Value {
        json!({
            "user_id":11,"run_id":"summary","tenant_id":"","input":"draft",
            "native_text_role":{
                "version":1,
                "definition":{"name":"Summary","nodes":[
                    {"id":"start","type":"control","kind":"start"},
                    {"id":"read","type":"role","role":"general",
                     "params":{"tools":[],"model_override":"gpt-4.1"}},
                    {"id":"stop","type":"control","kind":"stop"}
                ]},
                "node_id":"read","model":"gpt-4.1",
                "messages":[{"role":"system","content":"Role policy."},
                            {"role":"user","content":"Summarize the draft."}],
                "events":[{"type":"execution_journal_start"},{"type":"execution_journal_ready"}],
            },
        })
    }

    fn command(operation: &str, body: Value) -> Request {
        Request {
            operation: operation.to_owned(),
            payload: body.as_object().unwrap().clone(),
            now_ms: 100,
        }
    }

    #[test]
    fn failed_role_queue_admission_rolls_back_run_checkpoint_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        let id = "orchestration-role:summary";
        let mut seed = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        worker_job::enqueue(
            &db,
            &mut seed,
            worker_job::EnqueueRequest {
                task_id: id.into(),
                user_id: 11,
                tenant_id: String::new(),
                task_kind: "unrelated".into(),
                payload: json!({}),
                idempotency_key: "existing".into(),
                request_digest: "0".repeat(64),
                priority: 100,
                available_at_ms: 1,
                now_ms: 1,
            },
        )
        .unwrap();
        db.commit(seed).unwrap();

        let mut transaction = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let failure = execute(
            &db,
            &mut transaction,
            &command("orchestration.run.create", payload()),
        )
        .unwrap_err();
        assert!(failure
            .to_string()
            .contains("worker job task ID already exists"));
        drop(transaction);

        let mut view = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let missing = execute(
            &db,
            &mut view,
            &command(
                "orchestration.run.get",
                json!({"user_id":11,"run_id":"summary"}),
            ),
        )
        .unwrap();
        assert_eq!(missing, Some(b"null".to_vec()));
        assert!(task_result::replay_get(&db, &mut view, id, 11, true, true)
            .unwrap()
            .is_none());
        let stream = indexed_stream::list(
            &db,
            &mut view,
            &indexed_stream::ListRequest {
                task_id: id.into(),
                after_sequence: None,
                limit: 2,
                types: Vec::new(),
                type_prefixes: Vec::new(),
                payload_types: None,
                inspector_projection: false,
            },
        )
        .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&stream).unwrap(), json!([]));
        let prior = worker_job::get(&db, &mut view, id, 11).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&prior).unwrap()["taskKind"],
            "unrelated"
        );
    }

    #[test]
    fn prepared_role_admission_rejects_a_changed_model_tool_or_journal() {
        let valid = payload();
        assert!(plan(&valid[FIELD], "").is_ok());
        assert!(plan(&valid[FIELD], "tenant").is_err());
        for (field, value) in [
            ("model", json!("other-model")),
            ("node_id", json!("not-the-role")),
            (
                "messages",
                json!([{"role":"user","content":"summarize","tools":[]} ]),
            ),
            ("events", json!([{"type":"flow_complete"}])),
        ] {
            let mut candidate = valid[FIELD].clone();
            candidate[field] = value;
            assert!(plan(&candidate, "").is_err());
        }
        let mut candidate = valid[FIELD].clone();
        candidate["definition"]["nodes"][1]["params"]["tools"] = json!(["write_file"]);
        assert!(plan(&candidate, "").is_err());
        let mut candidate = valid[FIELD].clone();
        candidate.as_object_mut().unwrap().remove("definition");
        candidate["misnamed"] = json!({});
        assert!(plan(&candidate, "").is_err());
    }

    #[test]
    fn checklist_admission_checks_the_frozen_tool_grant() {
        let mut body = payload();
        body[FIELD]["version"] = json!(4);
        body[FIELD]["definition"]["edges"] = json!([
            {"from":"start","to":"read"},{"from":"read","to":"stop"},
        ]);
        body[FIELD]["definition"]["nodes"][1]["params"]["tools"] = json!(["todo_write"]);
        let accepted = plan(&body[FIELD], "").unwrap();
        assert_eq!(
            accepted.cursor.unwrap().job_kind(),
            chain::CHECKLIST_JOB_KIND
        );
        let mut legacy = body[FIELD].clone();
        legacy["version"] = json!(1);
        assert!(plan(&legacy, "").is_err());
        for tools in [
            json!([]),
            json!(["run_command"]),
            json!(["todo_write", "write_file"]),
            json!(["todo_write", "todo_write"]),
        ] {
            let mut candidate = body[FIELD].clone();
            candidate["definition"]["nodes"][1]["params"]["tools"] = tools;
            assert!(plan(&candidate, "").is_err());
        }
    }

    #[test]
    fn role_chain_handoff_survives_reopen_and_cancels_the_active_step() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut body = payload();
        body[FIELD]["version"] = json!(2);
        body[FIELD]["definition"]["nodes"].as_array_mut().unwrap().push(json!({
            "id":"polish","type":"role","role":"general","params":{"tools":[],"model_override":"gpt-4.1"}
        }));
        body[FIELD]["definition"]["edges"] = json!([
            {"from":"start","to":"read"},{"from":"read","to":"polish"},{"from":"polish","to":"stop"},
        ]);
        let first = chain::task_id("summary", 0);
        let second = chain::task_id("summary", 1);
        let issue = |db: &mut AuthorityDatabase, operation: &str, body: Value| -> Value {
            let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
            let raw = execute(db, &mut tx, &command(operation, body))
                .unwrap()
                .unwrap();
            if tx.has_business_mutation() {
                db.commit(tx).unwrap();
            }
            serde_json::from_slice(&raw).unwrap()
        };
        assert_eq!(
            issue(&mut db, "orchestration.run.create", body)["taskId"],
            first
        );
        let claim = |db: &mut AuthorityDatabase, holder: &str| -> Value {
            let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
            let reply =
                worker_job::claim_next(db, &mut tx, holder, 100, 60_000, &[chain::JOB_KIND.into()])
                    .unwrap()
                    .unwrap();
            db.commit(tx).unwrap();
            serde_json::from_slice(&reply).unwrap()
        };
        let job = claim(&mut db, "first-worker");
        assert_eq!(job["taskId"], first);
        let proof = json!({"worker_id":"first-worker","fencing_token":job["fencingToken"]});
        let step_entry = json!({
            "user_id":11,"run_id":"summary","status":"running",
            "native_text_role_entry":{"task_id":first,"worker_claim":proof,
                "events":[{"type":"flow_start"},{"type":"step_start","node_id":"read"}]}
        });
        assert_eq!(
            issue(
                &mut db,
                "orchestration.run.update_status",
                step_entry.clone()
            )["entered"],
            true
        );
        assert_eq!(
            issue(&mut db, "orchestration.run.update_status", step_entry)["entered"],
            false
        );
        let terminal =
            |db: &mut AuthorityDatabase, task: &str, proof: &Value, status: &str, content: &str| {
                let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
                let mut saved: Value = serde_json::from_slice(
                    &task_result::record_get(db, &mut tx, task, 11)
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                saved["value"]["status"] = json!(status);
                saved["value"]["content"] = json!(content);
                saved["value"]["completed_at"] = json!(100);
                let guard = task_result::CheckpointGuard {
                    tool_effect_intent: None,
                    require_parent: false,
                    cache_prefix_hwm: None,
                    last_turn_cache_read: None,
                    cache_baseline: None,
                };
                let claim = worker_job::PublicationClaim::parse(Some(proof)).unwrap();
                let raw = task_result::checkpoint(
                    db,
                    &mut tx,
                    task,
                    serde_json::to_vec(&saved["value"]).unwrap(),
                    1,
                    100,
                    Some(&guard),
                    claim.as_ref(),
                )
                .unwrap();
                db.commit(tx).unwrap();
                serde_json::from_slice::<Value>(&raw).unwrap()["version"].clone()
            };
        let version = terminal(&mut db, &first, &proof, "done", "Settled draft");
        let advance = json!({
            "user_id":11,"run_id":"summary","status":"done",
            "native_text_role_finish":{"task_id":first,"worker_claim":proof,"checkpoint_version":version,
                "events":[{"type":"step_complete","node_id":"read","output":"Settled draft","status":"completed"}],
                "next":{"node_id":"polish","model":"gpt-4.1","messages":[
                    {"role":"system","content":"Role policy."},{"role":"user","content":"Settled draft"},
                ]}},
        });
        let mut wrong = advance.clone();
        wrong["native_text_role_finish"]["next"]["model"] = json!("another-model");
        let mut failed = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        assert!(execute(
            &db,
            &mut failed,
            &command("orchestration.run.update_status", wrong)
        )
        .is_err());
        drop(failed);
        let mut interrupted = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        execute(
            &db,
            &mut interrupted,
            &command("orchestration.run.update_status", advance.clone()),
        )
        .unwrap()
        .unwrap();
        drop(interrupted);
        let mut view = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        assert!(worker_job::get(&db, &mut view, &second, 11)
            .unwrap()
            .is_none());
        assert!(task_result::record_get(&db, &mut view, &second, 11)
            .unwrap()
            .is_none());
        assert_eq!(
            serde_json::from_slice::<Value>(
                &worker_job::get(&db, &mut view, &first, 11)
                    .unwrap()
                    .unwrap()
            )
            .unwrap()["status"],
            "running"
        );
        drop(view);
        let receipt = issue(&mut db, "orchestration.run.update_status", advance);
        assert_eq!(receipt["nextTask"]["taskId"], second);
        assert_eq!(receipt["status"], "running");
        drop(db);
        let mut db = AuthorityDatabase::open(directory.path()).unwrap();
        let stop = issue(
            &mut db,
            "orchestration.run.update_status",
            json!({
                "user_id":11,"run_id":"summary","status":"running","native_text_role_stop":true,
            }),
        );
        assert_eq!(stop["job"]["taskId"], second);
        assert_eq!(stop["accepted"], true);
        let job = claim(&mut db, "replacement-worker");
        assert_eq!(job["taskId"], second);
        assert!(job["cancelRequestedAtMs"].as_u64().unwrap() > 0);
        let proof = json!({"worker_id":"replacement-worker","fencing_token":job["fencingToken"]});
        let version = terminal(&mut db, &second, &proof, "aborted", "");
        let receipt = issue(
            &mut db,
            "orchestration.run.update_status",
            json!({
                "user_id":11,"run_id":"summary","status":"aborted","final":"Settled draft",
                "native_text_role_finish":{"task_id":second,"worker_claim":proof,"checkpoint_version":version,
                    "events":[{"type":"step_complete","node_id":"polish","output":"","status":"cancelled"},
                        {"type":"flow_complete","lifecycle_status":"aborted","ok":false}]},
            }),
        );
        assert_eq!(receipt["status"], "aborted");
        let journal = issue(
            &mut db,
            "orchestration.event.page",
            json!({
                "user_id":11,"run_id":"summary","cursor":0,
            }),
        );
        let events = journal["events"].as_array().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "flow_start")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "step_start")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "flow_complete")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "step_complete")
                .count(),
            2
        );
    }
}
