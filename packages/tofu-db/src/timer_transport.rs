//! The paid timer's one-time provider entry and durable provider observation.

use std::io;

use serde_json::{json, Value};
use tofu_contracts::timer_management::{
    evaluation_job_id, evaluation_refusal, ModelTransportAction, ModelTransportRequest,
    PaidTimerRecovery, MODEL_TRANSPORT_NAMESPACE,
};

use crate::{
    authority::{AuthorityDatabase, AuthorityTransaction},
    worker_job::{self, CompleteRequest},
};

use super::{conflict, invalid_data, invalid_input, owner_key, read_document, ModelPollAuthority};

pub(super) fn recover(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &ModelTransportRequest,
) -> io::Result<Option<Vec<u8>>> {
    let payer = request
        .evaluation
        .payer
        .as_ref()
        .ok_or_else(|| invalid_input("Timer payer is missing"))?;
    let (_, previous) = read_observation(database, tx, request, payer)?;
    Ok(Some(serde_json::to_vec(&match previous {
        Some(receipt) => json!({"outcome":"observed","observation":receipt["observation"]}),
        None => json!({"outcome":"no_observation"}),
    })?))
}

fn read_observation(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &ModelTransportRequest,
    payer: &tofu_contracts::timer_management::ModelCheckPayer,
) -> io::Result<(crate::entity::EntityKey, Option<Value>)> {
    let key = owner_key(
        tx,
        MODEL_TRANSPORT_NAMESPACE,
        request.observation_key(payer).as_bytes(),
    )?;
    let observation: Option<Value> = database
        .entity_get(tx, &key)?
        .map(|raw| serde_json::from_slice(&raw))
        .transpose()?;
    if observation
        .as_ref()
        .is_some_and(|receipt| !request.observation_matches(payer, receipt))
    {
        return Err(conflict(
            "Timer model observation belongs to a different Worker claim",
        ));
    }
    Ok((key, observation))
}

pub(super) fn execute(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    request: &ModelTransportRequest,
    at_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    execute_transport(
        database,
        tx,
        timer_id,
        request,
        at_ms,
        ModelPollAuthority::Live,
    )
}

pub(super) fn recover_paid_check(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    recovery: &PaidTimerRecovery,
    at_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    let encode = |value: Value| Ok(Some(serde_json::to_vec(&value)?));
    let owner = tx.owner_user_id();
    let Some(timer) = read_document(database, tx, timer_id)?.map(Value::Object) else {
        return encode(json!({"outcome":"missing"}));
    };
    if timer["status"] == "active" {
        if let Some(outcome) = evaluation_refusal(&timer, recovery.poll_count) {
            return encode(json!({"outcome":outcome,"poll_count":timer["poll_count"]}));
        }
    } else if timer["status"] != "cancelled" || timer["poll_count"] != recovery.poll_count {
        return encode(json!({"outcome":"inactive"}));
    }
    if !recovery.valid()
        || !crate::tenant_user::account_is_active_owner(database, tx, &recovery.wallet, owner)?
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Timer recovery requires the active payer",
        ));
    }
    let key = owner_key(
        tx,
        MODEL_TRANSPORT_NAMESPACE,
        recovery.observation_key(owner, timer_id).as_bytes(),
    )?;
    let Some(bytes) = database.entity_get(tx, &key)? else {
        return encode(json!({"outcome":"no_observation"}));
    };
    let receipt = serde_json::from_slice(&bytes)?;
    let request = recovery
        .publication(owner, timer_id, &receipt)
        .ok_or_else(|| {
            conflict("Timer model observation is owned by a different payer or Worker")
        })?;
    execute_transport(
        database,
        tx,
        timer_id,
        &request,
        at_ms,
        ModelPollAuthority::Recovered,
    )
}

fn execute_transport(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    request: &ModelTransportRequest,
    at_ms: u64,
    authority: ModelPollAuthority,
) -> io::Result<Option<Vec<u8>>> {
    let owner = tx.owner_user_id();
    let evaluation = &request.evaluation;
    let payer = evaluation
        .payer
        .as_ref()
        .filter(|_| request.valid(owner, timer_id))
        .ok_or_else(|| invalid_input("Invalid timer model transport request"))?;
    let (observation_key, observation) = read_observation(database, tx, request, payer)?;
    let claim = &evaluation.worker_claim;
    if matches!(
        request.action,
        ModelTransportAction::SettleObservation | ModelTransportAction::PublishObservation
    ) {
        let publish = request.action == ModelTransportAction::PublishObservation;
        let result = match observation {
            None => json!({"outcome":"pending_usage"}),
            Some(receipt) => {
                let hold = crate::billing::timer_model_transport_hold(database, tx, payer, claim)?;
                let invoice = payer
                    .observed_quote(&hold, &receipt["observation"])
                    .and_then(|quote| payer.invoice(owner, hold.held_micro, Some(quote)))
                    .ok_or_else(|| conflict("Timer observation has no exact admitted price"))?;
                crate::billing::settle_model_check(database, tx, payer, &invoice, at_ms / 1000)?;
                if publish {
                    publish_observation(
                        database,
                        tx,
                        timer_id,
                        evaluation,
                        &receipt["observation"],
                        at_ms,
                        authority,
                    )?
                } else {
                    json!({"outcome":"settled","cost_micro":invoice["cost_micro"]})
                }
            }
        };
        return Ok(Some(serde_json::to_vec(&result)?));
    }
    let timer = read_document(database, tx, timer_id)?
        .map(Value::Object)
        .ok_or_else(|| conflict("Timer model transport target is missing"))?;
    let observing = request.action == ModelTransportAction::Observe;
    let cancelled_lease = request.action == ModelTransportAction::CancelUnstarted
        || (observing && timer["status"] == "cancelled");
    let valid_status = if cancelled_lease {
        timer["status"] == "cancelled" && timer["poll_count"] == evaluation.poll_count
    } else {
        evaluation_refusal(&timer, evaluation.poll_count).is_none()
    };
    if !valid_status {
        return Err(conflict("Timer model transport frontier changed"));
    }
    if worker_job::timer_model_transport_cursor(
        database,
        tx,
        timer_id,
        evaluation,
        cancelled_lease,
    )? != claim.fencing_token
    {
        return Err(conflict("Worker did not admit this paid model evaluation"));
    }
    let hold = crate::billing::timer_model_transport_hold(database, tx, payer, claim)?;
    let key = owner_key(tx, MODEL_TRANSPORT_NAMESPACE, payer.request_id.as_bytes())?;
    let previous: Option<Value> = database
        .entity_get(tx, &key)?
        .map(|raw| serde_json::from_slice(&raw))
        .transpose()?;
    let entered = request.record(payer, "entered");
    if previous.as_ref().is_some_and(|record| record != &entered) {
        return Err(conflict("Timer transport was already closed"));
    }
    let outcome = if observing {
        if previous.is_none() || !hold.gated {
            return Err(conflict("Timer model transport was never entered"));
        }
        let record = request.observation_record(payer);
        match observation {
            Some(existing) if existing != record => {
                return Err(conflict("Timer model observation was already recorded"));
            }
            Some(_) => {}
            None => database.entity_put(tx, observation_key, serde_json::to_vec(&record)?)?,
        }
        "observed"
    } else if cancelled_lease {
        let outcome = if observation.is_some() {
            "usage_recorded"
        } else if previous.is_some() || !hold.gated {
            "pending_usage"
        } else {
            let invoice = payer
                .invoice(owner, hold.held_micro, None)
                .ok_or_else(|| invalid_data("Cannot encode unstarted timer invoice"))?;
            crate::billing::settle_model_check(database, tx, payer, &invoice, at_ms / 1000)?;
            "cancelled_unstarted"
        };
        let task_id = evaluation_job_id(owner, timer_id, evaluation.poll_count);
        let result = worker_job::complete_job(
            database,
            tx,
            CompleteRequest {
                task_id: &task_id,
                worker_id: &claim.worker_id,
                fence: claim.fencing_token,
                now_ms: at_ms,
                terminal_status: "cancelled",
                result_ref: "",
                replay_cursor: claim.fencing_token,
                error: json!({}),
            },
        )?;
        if serde_json::from_slice::<Value>(&result)?["ok"] != true {
            return Err(invalid_data(
                "Timer cancellation lost its model Worker fence",
            ));
        }
        database.entity_put(
            tx,
            key,
            serde_json::to_vec(&request.record(payer, outcome))?,
        )?;
        outcome
    } else if !hold.gated {
        return Err(conflict("Timer payment predates the provider entry gate"));
    } else if previous.is_some() {
        "already_entered"
    } else {
        database.entity_put(tx, key, serde_json::to_vec(&entered)?)?;
        "entered"
    };
    Ok(Some(serde_json::to_vec(&json!({"outcome":outcome}))?))
}

fn publish_observation(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    evaluation: &tofu_contracts::timer_management::EvaluationAdmission,
    observation: &Value,
    at_ms: u64,
    authority: ModelPollAuthority,
) -> io::Result<Value> {
    let timer = read_document(database, tx, timer_id)?
        .map(Value::Object)
        .ok_or_else(|| conflict("Timer model publication target is missing"))?;
    if timer["status"] != "active" {
        if timer["status"] == "cancelled" && matches!(authority, ModelPollAuthority::Recovered) {
            worker_job::retire_recovered_timer(database, tx, timer_id, evaluation, None, at_ms)?;
        }
        return Ok(json!({"outcome":"inactive"}));
    }
    let now = tofu_contracts::utc::format_timestamp_millis(at_ms);
    let Some(fields) =
        tofu_contracts::timer_management::paid_model_poll(observation, timer_id, evaluation, now)
    else {
        return Ok(json!({"outcome":"invalid_reply"}));
    };
    let fields_object = fields
        .as_object()
        .ok_or_else(|| invalid_input("Invalid paid timer poll"))?;
    let poll = crate::semantic_executor::timer_poll_document(fields_object)
        .map_err(|_| invalid_input("Invalid paid timer poll"))?;
    super::execute(
        database,
        tx,
        &super::Request::PollCommit {
            timer_id: timer_id.to_owned(),
            poll,
            evaluation: Some(evaluation.clone()),
            settled_model: Some(authority),
            updated_at_ms: at_ms,
        },
    )?;
    Ok(
        json!({"outcome":fields["decision"],"reason":fields["reason"],"poll_count":evaluation.poll_count + 1}),
    )
}
