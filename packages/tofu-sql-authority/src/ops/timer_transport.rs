//! One-time paid timer provider entry and exact wallet cancellation.

use serde_json::{json, Value};
use tofu_contracts::timer_management::{
    evaluation_job_id, evaluation_refusal, ModelTransportAction, ModelTransportRequest, MODEL_TRANSPORT_NAMESPACE,
};

use super::{columns, fail, params, timer_document, timer_id, timer_owner, OpResult, Payload, Session};
use crate::ops::{billing, core::records, worker_jobs};

pub(super) fn execute(session: &Session<'_>, payload: &Payload, transport: &Value) -> OpResult<Value> {
    let owner = timer_owner(payload)?;
    let timer_id = timer_id(payload)?;
    let request = serde_json::from_value::<ModelTransportRequest>(transport.clone()).ok();
    let Some(request) = request.filter(|request| request.valid(owner as u64, &timer_id)) else {
        return fail("database_protocol_error", "Invalid timer model transport request");
    };
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "model_transport")) {
        return fail("database_protocol_error", "Conflicting timer transport fields");
    }
    let evaluation = &request.evaluation;
    let payer = evaluation.payer.as_ref().unwrap();
    session.lock_key("timer", &timer_id);
    let row = session.fetch_one_for_update(
        &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
        &params![&timer_id, owner],
    )?;
    let Some(row) = row else {
        return fail("database_conflict", "Timer model transport target is missing");
    };
    let timer = timer_document(&row)?;
    let cancelling = request.action == ModelTransportAction::CancelUnstarted;
    let valid_status = if cancelling {
        timer["status"] == "cancelled" && timer["poll_count"] == evaluation.poll_count
    } else {
        evaluation_refusal(&timer, evaluation.poll_count).is_none()
    };
    if !valid_status {
        return fail("database_conflict", "Timer model transport frontier changed");
    }
    let claim = &evaluation.worker_claim;
    if worker_jobs::timer_model_transport_cursor(session, owner, &timer_id, evaluation, cancelling)?
        != claim.fencing_token
    {
        return fail("database_conflict", "Worker did not admit this paid model evaluation");
    }
    let (held, gated) = billing::timer_model_transport_hold(session, payer, claim)?;
    let key = format!("{owner}:{}", payer.request_id);
    let read = json!({"namespace":MODEL_TRANSPORT_NAMESPACE,"key":key});
    let previous = records::record_get_owned(session, read.as_object().unwrap())?;
    let entered = request.record(payer, "entered");
    if !previous.is_null() && previous["value"] != entered {
        return fail("database_conflict", "Timer transport was already closed");
    }
    let write = |phase, version| {
        let record = json!({
            "namespace":MODEL_TRANSPORT_NAMESPACE,"key":key,
            "value":request.record(payer, phase),"expected_version":version,
        });
        records::record_put_owned(session, record.as_object().unwrap())
    };
    let outcome = if cancelling {
        let outcome = if !previous.is_null() || !gated {
            "pending_usage"
        } else {
            billing::settle_unstarted_model_check(session, owner, payer, held)?;
            "cancelled_unstarted"
        };
        let finish = json!({
            "task_id":evaluation_job_id(owner as u64, &timer_id, evaluation.poll_count),"user_id":owner,
            "worker_id":claim.worker_id,"fencing_token":claim.fencing_token,"terminal_status":"cancelled",
            "now_ms":super::super::core::records::now_ms(),"replay_cursor":claim.fencing_token,
        });
        if worker_jobs::complete_job(session, finish.as_object().unwrap())?["ok"] != true {
            return fail("database_conflict", "Timer cancellation lost its model Worker fence");
        }
        write(outcome, previous["version"].as_u64().unwrap_or(0))?;
        outcome
    } else if !gated {
        return fail("database_conflict", "Timer payment predates the provider entry gate");
    } else if !previous.is_null() {
        "already_entered"
    } else {
        write("entered", 0)?;
        "entered"
    };
    Ok(json!({"outcome":outcome}))
}
