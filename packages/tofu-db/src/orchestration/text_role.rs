//! Atomic admission for one persisted orchestration role. The run, headless
//! checkpoint, initial replay and worker queue entry use the caller's transaction.

use super::{invalid_input, text, MAX_ORCHESTRATION_RUN_ID_CHARACTERS};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::{indexed_stream, task_result, worker_job};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io;

pub(super) const FIELD: &str = "native_text_role";
pub(crate) const CONTRACT: &str = "tofu.orchestration-text-role-job/v1";
pub(crate) const TASK_KIND: &str = "orchestration-text-role";
const TASK_PREFIX: &str = "orchestration-role:";
const TERMINAL_EVENTS: [&str; 2] = ["step_complete", "flow_complete"];

pub(crate) fn is_task_id(task_id: &str) -> bool {
    task_id.starts_with(TASK_PREFIX)
}

pub(crate) fn run_id(task_id: &str) -> Option<&str> {
    task_id
        .strip_prefix(TASK_PREFIX)
        .filter(|id| !id.is_empty())
}

pub(super) fn has_resident_role(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
    require_open_job: bool,
) -> io::Result<bool> {
    if !run.tenant_label.is_empty() {
        return Ok(false);
    }
    let task_id = format!("{TASK_PREFIX}{}", run.id);
    let Some(job) = worker_job::get(database, tx, &task_id, run.owner)? else {
        return Ok(false);
    };
    let job: Value = serde_json::from_slice(&job)?;
    if job["taskKind"] != TASK_KIND
        || job["payload"]["contract"] != CONTRACT
        || job["payload"]["runId"] != run.id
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
    model: &'a str,
    node_id: &'a str,
    messages: &'a [Value],
}

pub(super) fn plan<'a>(value: &'a Value, tenant: &str) -> io::Result<Plan<'a>> {
    let Some(fields) = value.as_object().filter(|fields| {
        fields.len() == 6 && fields.get("version").and_then(Value::as_u64) == Some(1)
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
    let mut roles = nodes.iter().filter(|node| node["type"] == "role");
    let exact_role = roles.next().is_some_and(|role| {
        role["id"] == node_id
            && role["params"]["model_override"].as_str().map(str::trim) == Some(model)
            && role["params"]["tools"]
                .as_array()
                .is_some_and(Vec::is_empty)
    });
    if !exact_role || roles.next().is_some() {
        return Err(invalid_input(
            "orchestration text role differs from the saved definition",
        ));
    }
    Ok(Plan {
        definition,
        events,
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
    let owner = tx.owner_user_id();
    let task_id = format!("{TASK_PREFIX}{run_id}");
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
    let payload = json!({
        "contract":CONTRACT,"runId":run_id,"nodeId":plan.node_id,"checkpointVersion":receipt["version"],
    });
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&payload)?));
    let job = worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: task_id.clone(),
            user_id: owner,
            tenant_id: String::new(),
            task_kind: TASK_KIND.into(),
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
    if run_id(task_id) != Some(run.id.as_str()) || !run.tenant_label.is_empty() {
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
    let events = entry
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| {
            events
                .iter()
                .map(|event| event["type"].as_str())
                .eq([Some("flow_start"), Some("step_start")])
        })
        .ok_or_else(|| invalid_input("orchestration role entry requires its graph events"))?;
    if events[1]["node_id"] != metadata["orchestrationTextRole"]["nodeId"] {
        return Err(invalid_input("orchestration role entry node differs"));
    }

    if state.status != "pending" {
        return bounded_response(&json!({
            "entered":false,"runId":run.id,"taskId":task_id,"status":state.status,
        }));
    }
    for event in events {
        let sequence = state.next_event_sequence;
        append_event(
            database,
            tx,
            run,
            &mut state,
            sequence,
            event.clone(),
            now_ms,
        )?;
    }
    state.status = "running".into();
    state.updated_at = now_ms;
    write_run_state(database, tx, run, "pending", &state, now_ms)?;
    bounded_response(&json!({
        "entered":true,"runId":run.id,"taskId":task_id,"status":state.status,
    }))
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
    if run_id(task_id) != Some(run.id.as_str())
        || !run.tenant_label.is_empty()
        || state.status != "running"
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
            || !valid_projection(event, kind, node_id, projections)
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

            let final_sequence = state
                .next_event_sequence
                .checked_add(projections.len() as u64 + TERMINAL_EVENTS.len() as u64);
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

fn valid_projection(event: &Value, kind: &str, node_id: &Value, projected: &[Value]) -> bool {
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
        .filter(|finish| finish.len() == 4)
        .ok_or_else(|| invalid_input("invalid orchestration role settlement"))?;
    let task_id = text(finish, "task_id", 256)?;
    if run_id(task_id) != Some(run.id.as_str())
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
    if checkpoint["status"] != status
        || checkpoint["version"].as_u64().is_none()
        || checkpoint.get("version") != finish.get("checkpoint_version")
    {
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
}
