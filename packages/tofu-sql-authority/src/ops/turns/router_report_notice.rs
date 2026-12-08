//! Commit the Router notice and settle its exact Worker together.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report::ReportScope;
use tofu_contracts::router_report_notice::{Delivery, Reservation, SteerWitness, JOB_KIND};

use crate::error::{fail, OpResult, StorageError};
use crate::ops::worker_jobs::{claimed_job, complete_job, has_live_router_attempt_job, worker_job_enqueue_owned};
use crate::payload::Payload;
use crate::session::Session;

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn steer_running_router(
    session: &Session<'_>,
    owner: i64,
    reservation: &Reservation,
    command: &str,
    text: &str,
) -> OpResult<Option<Value>> {
    let conversation = &reservation.destination.coordinator_id;
    let open = session.fetch_all(
        &format!(
            "SELECT t.turn_id, a.attempt_id, a.task_id FROM storage_conversation_turns AS t \
             JOIN storage_generation_attempts AS a ON a.attempt_id=t.current_attempt_id \
             WHERE t.conversation_id=? AND t.user_id=? AND t.lane_id='main' \
             AND a.status IN ('pending','running') AND a.queue_state='' AND NOT {} LIMIT 2",
            super::core::FINISHED_ATTEMPT_SQL,
        ),
        &crate::params![
            conversation,
            owner,
            super::core::WORKER_TERMINAL_STATES[0],
            super::core::WORKER_TERMINAL_STATES[1],
            super::core::WORKER_TERMINAL_STATES[2],
        ],
    )?;
    let [open] = open.as_slice() else { return Ok(None) };
    let turn = open.text("turn_id");
    let attempt = open.text("attempt_id");
    let task = open.text("task_id");
    if task != format!("conversation-attempt:{attempt}") {
        return Ok(None);
    }
    let Some((config, _, mode)) = super::current_main_attempt(session, owner, conversation, &turn, &attempt, &task)?
    else {
        return Ok(None);
    };
    if mode != "conversation_executor"
        || !reservation.matches_running_router(&config)
        || !has_live_router_attempt_job(session, owner, &task, conversation, &turn, &attempt)?
    {
        return Ok(None);
    }
    let payload = json!({
        "user_id":owner,"conversation_id":conversation,"attempt_id":attempt,
        "command_id":command,"text":text,
    });
    let payload = payload.as_object().expect("Router report steer payload");
    let witness = SteerWitness::for_text(&reservation.source, text, digest);
    let result = super::write::turn_steer_commit_with_report(session, payload, witness.as_ref())?;
    super::capture(session, "turn.steer.commit", payload, result).map(Some)
}

pub(super) fn reserve(session: &Session<'_>, scope: &ReportScope, report_turn: &str, config: &Value) -> OpResult<()> {
    let Some(reservation) = Reservation::from_attempt(scope, report_turn, config) else {
        return Ok(());
    };
    let task = reservation.task_id(digest);
    let now_ms = super::core::now_ms();
    worker_job_enqueue_owned(
        session,
        json!({
            "user_id":scope.owner,"task_id":task,"task_kind":JOB_KIND,
            "idempotency_key":task,"now_ms":now_ms,"payload":reservation,
        })
        .as_object()
        .expect("Router report job payload"),
    )?;
    Ok(())
}

pub(super) fn deliver(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let request: Delivery = serde_json::from_value(Value::Object(payload.clone()))
        .map_err(|_| StorageError::protocol("Invalid Router report delivery"))?;
    let Ok(owner) = i64::try_from(request.user_id) else {
        return fail("database_protocol_error", "Invalid Router report owner");
    };
    if !request.valid() {
        return fail("database_protocol_error", "Invalid Router report delivery");
    }
    let job = claimed_job(session, &request.task_id, owner, &json!(request.worker_claim))?;
    let reservation: Reservation = serde_json::from_value(job["payload"].clone())
        .map_err(|_| StorageError::protocol("Invalid stored Router report reservation"))?;
    if job["taskKind"] != JOB_KIND
        || !job["tenantId"].as_str().is_none_or(str::is_empty)
        || !reservation.valid(request.user_id)
        || reservation.task_id(digest) != request.task_id
    {
        return fail("database_conflict", "Worker claim cannot relay this Router report");
    }
    if let Some(quiet_until) = request.quiet_until_ms {
        let now_ms = super::core::now_ms();
        let Ok(quiet_until) = i64::try_from(quiet_until) else {
            return fail("database_protocol_error", "Invalid Router quiet end");
        };
        let quiet_until = quiet_until.max(now_ms);
        let deferred = crate::ops::worker_jobs::defer_router_report(
            session,
            json!({
                "user_id":owner,"task_id":request.task_id,"worker_id":request.worker_claim.worker_id,
                "fencing_token":request.worker_claim.fencing_token,"now_ms":now_ms,"available_at_ms":quiet_until,
                "observed_cancel_sequence":job["cancelSequence"],"observed_wake_sequence":job["wakeSequence"],
                "replay_cursor":job["replayCursor"],
            })
            .as_object()
            .expect("Router quiet-hours deferral"),
        )?;
        if deferred["ok"] != true {
            return fail("database_conflict", "Worker claim cannot defer this Router report");
        }
        return Ok(json!({"outcome":"held","availableAtMs":quiet_until}));
    }
    let mut notice = None;
    let result = if super::coordinator_report::scope_is_current(session, &reservation.destination)? {
        let source = super::read::turn_get(session, json!({
            "user_id":owner,"conversation_id":reservation.source.coordinator_id,"turn_id":reservation.report_turn_id,
        }).as_object().expect("Router report source query"))?;
        if source.is_null() {
            json!({"outcome":"source_missing"})
        } else {
            let Some(projection) = reservation.notice_projection(&source) else {
                return fail("database_integrity", "Stored report does not match the Router reservation");
            };
            let mut appended = super::append_settled_with_change(session, json!({
                "user_id":owner, "conversation_id":reservation.destination.coordinator_id, "command_id":request.task_id,
                "turn_id":request.task_id, "actor":"human", "kind":"router_report_notice", "projection":projection,
            }).as_object().expect("Router notice append payload"))?;
            let text = projection["content"]
                .as_str()
                .ok_or_else(|| StorageError::protocol("Router notice content is missing"))?;
            if let Some(mut steered) = steer_running_router(session, owner, &reservation, &request.task_id, text)? {
                let events = appended["events"]
                    .as_array_mut()
                    .ok_or_else(|| StorageError::protocol("Router notice produced no sync event"))?;
                let next = steered["events"]
                    .as_array_mut()
                    .ok_or_else(|| StorageError::protocol("Router steer produced no sync event"))?;
                events.append(next);
            }
            notice = Some(appended);
            json!({"outcome":"delivered","turnId":request.task_id})
        }
    } else {
        json!({"outcome":"destination_changed"})
    };
    let completion = complete_job(
        session,
        json!({
            "user_id":owner,"task_id":request.task_id,"worker_id":request.worker_claim.worker_id,
            "fencing_token":request.worker_claim.fencing_token, "now_ms":super::core::now_ms(),
            "terminal_status":"succeeded","result_ref":result["turnId"].as_str().unwrap_or(""),
        })
        .as_object()
        .expect("Router notice completion payload"),
    )?;
    if completion["ok"] != true {
        return fail("database_conflict", "Worker claim cannot relay this Router report");
    }
    if let Some(mut committed) = notice {
        committed["value"] = result;
        Ok(committed)
    } else {
        Ok(result)
    }
}
