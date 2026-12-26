//! One-time paid timer provider entry and durable provider observation.

use serde_json::{json, Value};
use tofu_contracts::timer_management::{
    evaluation_job_id, evaluation_refusal, ModelTransportAction, ModelTransportRequest, PaidTimerRecovery,
    MODEL_TRANSPORT_NAMESPACE,
};

use super::{
    columns, fail, params, timer_document, timer_id, timer_owner, ModelPollAuthority, OpResult, Payload, Session,
};
use crate::ops::{billing, core::records, worker_jobs};

fn parse(payload: &Payload, transport: &Value) -> OpResult<(i64, String, ModelTransportRequest)> {
    let owner = timer_owner(payload)?;
    let timer_id = timer_id(payload)?;
    let request = serde_json::from_value::<ModelTransportRequest>(transport.clone()).ok();
    let Some(request) = request.filter(|request| request.valid(owner as u64, &timer_id)) else {
        return fail("database_protocol_error", "Invalid timer model transport request");
    };
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "model_transport")) {
        return fail("database_protocol_error", "Conflicting timer transport fields");
    }
    Ok((owner, timer_id, request))
}

pub(super) fn recover(session: &Session<'_>, payload: &Payload, transport: &Value) -> OpResult<Value> {
    let (owner, _, request) = parse(payload, transport)?;
    if request.action != ModelTransportAction::RecoverObservation {
        return fail("database_protocol_error", "Expected timer model observation query");
    }
    let (_, observation) = read_observation(session, owner, &request)?;
    Ok(if observation.is_null() {
        json!({"outcome":"no_observation"})
    } else {
        json!({"outcome":"observed","observation":observation["value"]["observation"]})
    })
}

fn read_observation(session: &Session<'_>, owner: i64, request: &ModelTransportRequest) -> OpResult<(String, Value)> {
    let Some(payer) = request.evaluation.payer.as_ref() else {
        return fail("database_protocol_error", "Timer model transport requires a payer");
    };
    let key = format!("{owner}:{}", request.observation_key(payer));
    let read =
        Payload::from_iter([("namespace".into(), json!(MODEL_TRANSPORT_NAMESPACE)), ("key".into(), json!(&key))]);
    let observation = records::record_get_owned(session, &read)?;
    if !observation.is_null() && !request.observation_matches(payer, &observation["value"]) {
        return fail("database_conflict", "Timer model observation belongs to a different Worker claim");
    }
    Ok((key, observation))
}

pub(super) fn execute(session: &Session<'_>, payload: &Payload, transport: &Value) -> OpResult<Value> {
    let (owner, timer_id, request) = parse(payload, transport)?;
    if request.action == ModelTransportAction::RecoverObservation {
        return fail("database_protocol_error", "Timer model observation recovery requires a query");
    }
    execute_transport(session, owner, &timer_id, &request, ModelPollAuthority::Live)
}

pub(super) fn recover_paid_check(session: &Session<'_>, payload: &Payload, value: &Value) -> OpResult<Value> {
    let owner = timer_owner(payload)?;
    let timer_id = timer_id(payload)?;
    let recovery = serde_json::from_value::<PaidTimerRecovery>(value.clone()).ok();
    let Some(recovery) = recovery.filter(PaidTimerRecovery::valid) else {
        return fail("database_protocol_error", "Invalid paid timer recovery");
    };
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "paid_recover")) {
        return fail("database_protocol_error", "Conflicting paid timer recovery fields");
    }
    session.lock_key("timer", &timer_id)?;
    let row = session.fetch_one_for_update(
        &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
        &params![&timer_id, owner],
    )?;
    let Some(row) = row else {
        return Ok(json!({"outcome":"missing"}));
    };
    let timer = timer_document(&row)?;
    if timer["status"] == "active" {
        if let Some(outcome) = evaluation_refusal(&timer, recovery.poll_count) {
            return Ok(json!({"outcome":outcome,"poll_count":timer["poll_count"]}));
        }
    } else if timer["status"] != "cancelled" || timer["poll_count"] != recovery.poll_count {
        return Ok(json!({"outcome":"inactive"}));
    }
    crate::ops::identity::require_active_wallet_owner(session, &recovery.wallet, owner)?;
    let read = Payload::from_iter([
        ("namespace".into(), json!(MODEL_TRANSPORT_NAMESPACE)),
        ("key".into(), json!(format!("{owner}:{}", recovery.observation_key(owner as u64, &timer_id)))),
    ]);
    let record = records::record_get_owned(session, &read)?;
    if record.is_null() {
        return Ok(json!({"outcome":"no_observation"}));
    }
    let Some(request) = recovery.publication(owner as u64, &timer_id, &record["value"]) else {
        return fail("database_conflict", "Timer model observation is owned by a different payer or Worker");
    };
    execute_transport(session, owner, &timer_id, &request, ModelPollAuthority::Recovered)
}

fn execute_transport(
    session: &Session<'_>,
    owner: i64,
    timer_id: &str,
    request: &ModelTransportRequest,
    authority: ModelPollAuthority,
) -> OpResult<Value> {
    let evaluation = &request.evaluation;
    let Some(payer) = evaluation.payer.as_ref() else {
        return fail("database_protocol_error", "Timer model transport requires a payer");
    };
    session.lock_key("timer", timer_id)?;
    let (observation_key, observation) = read_observation(session, owner, request)?;
    let receipt = &observation["value"];
    let claim = &evaluation.worker_claim;
    if matches!(request.action, ModelTransportAction::SettleObservation | ModelTransportAction::PublishObservation) {
        if observation.is_null() {
            return Ok(json!({"outcome":"pending_usage"}));
        }
        let hold = billing::timer_model_transport_hold(session, payer, claim)?;
        let Some(invoice) = payer
            .observed_quote(&hold, &receipt["observation"])
            .and_then(|quote| payer.invoice(owner as u64, hold.held_micro, Some(quote)))
        else {
            return fail("database_conflict", "Timer observation has no exact admitted price");
        };
        billing::settle_model_check(session, payer, &invoice)?;
        if request.action == ModelTransportAction::PublishObservation {
            let row = session.fetch_one_for_update(
                "SELECT status FROM storage_timers WHERE id=? AND user_id=?",
                &params![timer_id, owner],
            )?;
            let Some(row) = row else {
                return fail("database_conflict", "Timer model publication target is missing");
            };
            if row.text("status") != "active" {
                if row.text("status") == "cancelled" && matches!(authority, ModelPollAuthority::Recovered) {
                    worker_jobs::retire_recovered_timer(session, owner, timer_id, evaluation, None)?;
                }
                return Ok(json!({"outcome":"inactive"}));
            }
            let now = tofu_contracts::utc::format_timestamp_millis(super::super::core::records::now_ms() as u64);
            let Some(mut fields) =
                tofu_contracts::timer_management::paid_model_poll(&receipt["observation"], timer_id, evaluation, now)
            else {
                return Ok(json!({"outcome":"invalid_reply"}));
            };
            fields["user_id"] = json!(owner);
            fields["evaluation"] = json!(evaluation);
            let Some(fields_obj) = fields.as_object() else {
                return fail("database_integrity", "Paid model poll payload must be an object");
            };
            super::timer_poll_commit_inner(session, fields_obj, Some(authority))?;
            return Ok(json!({
                "outcome":fields["decision"],"reason":fields["reason"],"poll_count":evaluation.poll_count + 1,
            }));
        }
        return Ok(json!({"outcome":"settled","cost_micro":invoice["cost_micro"]}));
    }
    let row = session.fetch_one_for_update(
        &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
        &params![timer_id, owner],
    )?;
    let Some(row) = row else {
        return fail("database_conflict", "Timer model transport target is missing");
    };
    let timer = timer_document(&row)?;
    let observing = request.action == ModelTransportAction::Observe;
    let cancelled_lease =
        request.action == ModelTransportAction::CancelUnstarted || (observing && timer["status"] == "cancelled");
    let valid_status = if cancelled_lease {
        timer["status"] == "cancelled" && timer["poll_count"] == evaluation.poll_count
    } else {
        evaluation_refusal(&timer, evaluation.poll_count).is_none()
    };
    if !valid_status {
        return fail("database_conflict", "Timer model transport frontier changed");
    }
    if worker_jobs::timer_model_transport_cursor(session, owner, timer_id, evaluation, cancelled_lease)?
        != claim.fencing_token
    {
        return fail("database_conflict", "Worker did not admit this paid model evaluation");
    }
    let hold = billing::timer_model_transport_hold(session, payer, claim)?;
    let key = format!("{owner}:{}", payer.request_id);
    let read =
        Payload::from_iter([("namespace".into(), json!(MODEL_TRANSPORT_NAMESPACE)), ("key".into(), json!(&key))]);
    let previous = records::record_get_owned(session, &read)?;
    let entered = request.record(payer, "entered");
    if !previous.is_null() && previous["value"] != entered {
        return fail("database_conflict", "Timer transport was already closed");
    }
    let write = |phase, version| {
        let record = Payload::from_iter([
            ("namespace".into(), json!(MODEL_TRANSPORT_NAMESPACE)),
            ("key".into(), json!(&key)),
            ("value".into(), request.record(payer, phase)),
            ("expected_version".into(), json!(version)),
        ]);
        records::record_put_owned(session, &record)
    };
    let outcome = if observing {
        if previous.is_null() || !hold.gated {
            return fail("database_conflict", "Timer model transport was never entered");
        }
        let record = request.observation_record(payer);
        if observation.is_null() {
            let write = Payload::from_iter([
                ("namespace".into(), json!(MODEL_TRANSPORT_NAMESPACE)),
                ("key".into(), json!(&observation_key)),
                ("value".into(), record),
                ("expected_version".into(), json!(0)),
            ]);
            records::record_put_owned(session, &write)?;
        } else if receipt != &record {
            return fail("database_conflict", "Timer model observation was already recorded");
        }
        "observed"
    } else if cancelled_lease {
        let outcome = if !observation.is_null() {
            "usage_recorded"
        } else if !previous.is_null() || !hold.gated {
            "pending_usage"
        } else {
            let Some(invoice) = payer.invoice(owner as u64, hold.held_micro, None) else {
                return fail("database_conflict", "Cannot encode unstarted timer invoice");
            };
            billing::settle_model_check(session, payer, &invoice)?;
            "cancelled_unstarted"
        };
        let finish = Payload::from_iter([
            ("task_id".into(), json!(evaluation_job_id(owner as u64, timer_id, evaluation.poll_count))),
            ("user_id".into(), json!(owner)),
            ("worker_id".into(), json!(&claim.worker_id)),
            ("fencing_token".into(), json!(claim.fencing_token)),
            ("terminal_status".into(), json!("cancelled")),
            ("now_ms".into(), json!(super::super::core::records::now_ms())),
            ("replay_cursor".into(), json!(claim.fencing_token)),
        ]);
        if worker_jobs::complete_job(session, &finish)?["ok"] != true {
            return fail("database_conflict", "Timer cancellation lost its model Worker fence");
        }
        write(outcome, previous["version"].as_u64().unwrap_or(0))?;
        outcome
    } else if !hold.gated {
        return fail("database_conflict", "Timer payment predates the provider entry gate");
    } else if !previous.is_null() {
        "already_entered"
    } else {
        write("entered", 0)?;
        "entered"
    };
    Ok(json!({"outcome":outcome}))
}
