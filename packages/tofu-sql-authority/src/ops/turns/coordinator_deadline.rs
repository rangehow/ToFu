//! Fenced scheduler reservations and atomic Coordinator deadline Turn delivery.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_board as board;
use tofu_contracts::coordinator_deadline::{self as deadline, Delivery, DueWitness, Job, Recovery, JOB_KIND};
use tofu_contracts::coordinator_report::ReportScope;
use tofu_contracts::utc::format_utc_iso8601;

use crate::error::{fail, Failure, OpResult, StorageError};
use crate::ops::project_dispatch::record_put;
use crate::ops::scheduler::{scheduler_create, scheduler_get, scheduler_update};
use crate::ops::worker_jobs::{claimed_job, complete_job, worker_job_defer, worker_job_enqueue_owned, worker_job_get};
use crate::payload::Payload;
use crate::session::Session;

use super::coordinator_report::{locked_record, scope_is_current};

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn invalid() -> StorageError {
    StorageError::new("database_conflict", "The Coordinator deadline differs from its owned board or schedule")
}

pub(crate) fn require_current_due_items(session: &Session<'_>, witness: &DueWitness) -> OpResult<bool> {
    let scope = &witness.scope;
    if !scope_is_current(session, scope)? {
        return Ok(false);
    }
    let key = board::head_key(scope, digest);
    let head = locked_record(session, board::namespace(), &key)?;
    let Some(version) = head["version"].as_u64() else { return Ok(false) };
    Ok(witness.matches_board(&head["value"], version, super::core::now_ms() as u64))
}

pub(crate) fn reserve(
    session: &Session<'_>,
    scope: &ReportScope,
    head: &Value,
    model: &str,
    now_ms: u64,
) -> OpResult<()> {
    reserve_at(session, scope, head, model, now_ms, 0)
}

fn reserve_at(
    session: &Session<'_>,
    scope: &ReportScope,
    head: &Value,
    model: &str,
    now_ms: u64,
    scheduled_at: u64,
) -> OpResult<()> {
    let Some(due_ms) = deadline::next(head).ok_or_else(invalid)? else { return Ok(()) };
    let job = Job::new(scope, due_ms, model).ok_or_else(invalid)?;
    let id = job.id(digest);
    let request = json!({"user_id":scope.owner,"task_id":id});
    let request = request.as_object().expect("scheduler get payload");
    let row = scheduler_get(session, request)?;
    if !row.is_null() {
        if !job.matches_scheduler(&row) {
            return Err(invalid().into());
        }
        let stored = worker_job_get(session, request)?;
        if stored["taskKind"] != JOB_KIND
            || stored["payload"]["scope"] != json!(scope)
            || stored["payload"]["minute_ms"] != job.minute_ms
        {
            return Err(invalid().into());
        }
        return Ok(());
    }
    let schedule_at = job.minute_ms.max(scheduled_at);
    let mut payload = job.scheduler_row(&id, now_ms);
    if schedule_at != job.minute_ms {
        payload["schedule"] = json!(job.schedule(schedule_at));
    }
    scheduler_create(session, payload.as_object().expect("deadline scheduler row"))?;
    let payload = json!({
        "user_id":scope.owner,"task_id":id,"task_kind":JOB_KIND,"idempotency_key":id,
        "available_at_ms":schedule_at.max(now_ms),"now_ms":now_ms,"payload":job,
    });
    worker_job_enqueue_owned(session, payload.as_object().expect("deadline Worker payload"))?;
    Ok(())
}

pub(crate) fn recover(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let request = Recovery::from_payload(payload)
        .ok_or_else(|| StorageError::protocol("Invalid retained Coordinator deadline"))?;
    let task_id = &request.task_id;
    let owner = i64::try_from(request.user_id).map_err(|_| invalid())?;
    session.lock_key("scheduler_task", task_id)?;
    let lookup = json!({"task_id":task_id, "user_id":owner});
    let row = scheduler_get(session, lookup.as_object().expect("retained schedule lookup"))?;
    let unchanged = || Ok(json!({"changed":false}));
    let Some((scope, scheduled_at)) = deadline::retained_schedule(&row, request.user_id, digest) else {
        return unchanged();
    };
    if !scope_is_current(session, &scope)? {
        return unchanged();
    }
    let key = board::head_key(&scope, digest);
    let head = locked_record(session, board::namespace(), &key)?["value"].clone();
    if head["scope"] != json!(scope) {
        return unchanged();
    }
    let Some(conversation) = session.fetch_one_for_update(
        "SELECT settings_json FROM storage_conversations WHERE id=? AND user_id=?",
        &crate::params![&scope.coordinator_id, owner],
    )?
    else {
        return unchanged();
    };
    let settings = crate::codec::load(conversation.get("settings_json"))?;
    let model = deadline::recovery_model(&settings, &request.default_model);
    let now_ms = super::core::now_ms() as u64;
    reserve_at(session, &scope, &head, model, now_ms, scheduled_at)?;
    let update = json!({
        "task_id":task_id, "user_id":owner, "enabled":0,
        "updated_at":format_utc_iso8601((now_ms / 1000) as i64),
    });
    scheduler_update(session, update.as_object().expect("retained deadline update"))
}

pub(crate) fn deliver(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let delivery = Delivery::from_payload(payload)
        .ok_or_else(|| StorageError::protocol("Invalid Coordinator deadline delivery"))?;
    let now_ms = super::core::now_ms();
    let owner = i64::try_from(delivery.user_id).map_err(|_| invalid())?;
    let task = &delivery.task_id;
    let claimed = claimed_job(session, task, owner, &json!(delivery.worker_claim))?;
    let job: Job = serde_json::from_value(claimed["payload"].clone())
        .map_err(|_| StorageError::protocol("Invalid stored deadline reservation"))?;
    let scope = &job.scope;
    if claimed["taskKind"] != JOB_KIND
        || !claimed["tenantId"].as_str().is_none_or(str::is_empty)
        || claimed["cancelRequestedAtMs"].as_i64().is_some_and(|at| at > 0)
        || !job.valid()
        || scope.owner != delivery.user_id
        || job.id(digest) != *task
        || job.minute_ms > now_ms as u64
    {
        return Err(invalid().into());
    }
    let request = json!({"user_id":owner,"task_id":task});
    let row = scheduler_get(session, request.as_object().expect("scheduler get payload"))?;
    if !row.is_null() && !job.matches_scheduler(&row) {
        return Err(invalid().into());
    }
    let current = scope_is_current(session, scope)? && (row["enabled"] == true || row["enabled"] == 1);
    let key = board::head_key(scope, digest);
    let record = if current { locked_record(session, board::namespace(), &key)? } else { Value::Null };
    let mut head = record["value"].clone();
    let pending =
        if head["scope"] == json!(scope) { deadline::pending(&head).ok_or_else(invalid)? } else { Vec::new() };
    let due: Vec<_> = pending.iter().copied().filter(|(_, at)| *at <= now_ms as u64).collect();
    let result = if due.is_empty() {
        json!({"outcome":"no_due_commitment"})
    } else {
        let conversation = &scope.coordinator_id;
        if super::lane_has_live_attempt(session, owner, conversation, "main")? {
            return defer(session, &delivery, &claimed, now_ms);
        }
        let (command, input) = deadline::notice(&head, &due, scope.owner, conversation, digest);
        let pair = json!({
            "user_id":owner,"conversation_id":conversation,"command_id":command,
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "dispatch_principal":job.principal(None),"input_actor":"virtual_user",
            "input_projection":input,"config":job.reply_config(),
            "require_lane_idle":true,"reject_if_human_queued":true,
            "conversation_defaults":{"allowCreate":false},
        });
        let delivered = match super::write::create_deadline_pair(
            session,
            pair.as_object().expect("deadline delivery Turn"),
            &job,
        ) {
            Ok(delivered) => delivered,
            Err(Failure::Storage(error)) if error.code == "turn_superseded_by_human" => {
                return defer(session, &delivery, &claimed, now_ms);
            }
            Err(error) => return Err(error),
        };
        let value = delivered.get("value").unwrap_or(&delivered);
        if value["aborted"] == true {
            return defer(session, &delivery, &claimed, now_ms);
        }
        if !deadline::matches_notice(&value["submittedTurn"], &input) {
            return fail("database_integrity", "Deadline delivery receipt did not describe its nonhuman notice");
        }
        let Some(turn) = value["turn"]["turnId"].as_str() else {
            return fail("database_integrity", "Deadline delivery did not create its scheduled Turn");
        };
        let Some(task) = value["attempt"]["taskId"].as_str().filter(|task| !task.is_empty()) else {
            return fail("database_integrity", "Deadline delivery did not dispatch its scheduled Attempt");
        };
        deadline::mark_started(&mut head, &due, now_ms as u64, &command);
        record_put(session, board::namespace(), &key, record["version"].as_i64().ok_or_else(invalid)?, &head)?;
        session.hint_conversation_change(owner, conversation);
        json!({"outcome":"started","turnId":turn,"taskId":task})
    };
    if head["scope"] == json!(scope) {
        reserve(session, scope, &head, &job.model, now_ms as u64)?;
    }
    if !row.is_null() {
        let now = format_utc_iso8601(now_ms / 1000);
        let update = json!({
            "user_id":owner,"task_id":task,
            "enabled":0,"last_run":now,"updated_at":now,"last_result":result["outcome"],"last_execution_task_id":result["taskId"].as_str().unwrap_or_default(),
        });
        scheduler_update(session, update.as_object().expect("scheduler result update"))?;
    }
    let completion = complete_job(
        session,
        json!({
            "user_id":owner,"task_id":task,"worker_id":delivery.worker_claim.worker_id,
            "fencing_token":delivery.worker_claim.fencing_token,"now_ms":now_ms,
            "terminal_status":"succeeded","result_ref":result["turnId"].as_str().unwrap_or_default(),
            "replay_cursor":claimed["replayCursor"],
        })
        .as_object()
        .expect("Worker completion payload"),
    )?;
    if completion["ok"] != true {
        return Err(invalid().into());
    }
    Ok(result)
}

fn defer(session: &Session<'_>, delivery: &Delivery, job: &Value, now_ms: i64) -> OpResult<Value> {
    let next = deadline::minute(now_ms as u64 + 1).ok_or_else(invalid)?;
    let payload = json!({
        "task_id":delivery.task_id,"user_id":delivery.user_id,"worker_id":delivery.worker_claim.worker_id,
        "fencing_token":delivery.worker_claim.fencing_token,"now_ms":now_ms,"available_at_ms":next,
        "observed_cancel_sequence":job["cancelSequence"],"observed_wake_sequence":job["wakeSequence"],
        "replay_cursor":job["replayCursor"],
    });
    let saved = worker_job_defer(session, payload.as_object().expect("deadline deferral"))?;
    if saved["ok"] != true {
        return Err(invalid().into());
    }
    Ok(json!({"outcome":"deferred","availableAtMs":next}))
}
