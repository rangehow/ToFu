//! Commit the Router notice and settle its exact Worker together.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report::ReportScope;
use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;
use tofu_contracts::router_report_notice::{
    self, Delivery, Reservation, SteerWitness, JOB_KIND,
};

use crate::error::{fail, OpResult, StorageError};
use crate::ops::worker_jobs::{claimed_job, complete_job, has_live_router_attempt_job, worker_job_enqueue_owned};
use crate::payload::Payload;
use crate::session::Session;

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn conversation_settings(session: &Session<'_>, owner: i64, conversation: &str) -> OpResult<Option<Value>> {
    let Some(row) = session.fetch_one(
        "SELECT settings_json FROM storage_conversations WHERE id=? AND user_id=?",
        &crate::params![conversation, owner],
    )?
    else {
        return Ok(None);
    };
    crate::codec::load(row.get("settings_json")).map(Some)
}

/// Resolve the owner's current Global Router binding authoritatively from
/// durable state, independent of any optional per-attempt config key.
fn resolve_router_destination(session: &Session<'_>, source: &ReportScope) -> OpResult<Option<ReportScope>> {
    let owner = source.owner;
    let Ok(owner_i64) = i64::try_from(owner) else {
        return fail("database_protocol_error", "Invalid Coordinator owner");
    };
    let prefix = format!("{owner}:");
    let upper = format!("{owner};");
    let rows = session.fetch_all(
        "SELECT record_key, value_json, version FROM storage_records \
         WHERE namespace = ? AND record_key >= ? AND record_key < ? ORDER BY record_key",
        &crate::params![COORDINATION_BINDING_NAMESPACE, prefix, upper],
    )?;
    let mut explicit = Vec::new();
    let mut shaped = Vec::new();
    for row in rows {
        let key = row.text("record_key");
        let version = u64::try_from(row.int("version")?).unwrap_or(0);
        let binding = crate::codec::load(row.get("value_json"))?;
        let project_path = binding.get("projectPath").and_then(Value::as_str).unwrap_or("");
        let conv_id = binding.get("conversationId").and_then(Value::as_str).unwrap_or("");
        let settings = if conv_id.is_empty() {
            None
        } else {
            conversation_settings(session, owner_i64, conv_id)?
        };
        if !router_report_notice::is_global_router_binding(&binding, settings.as_ref(), project_path, owner) {
            continue;
        }
        if project_path.is_empty()
            || conv_id.is_empty()
            || version == 0
            || key != format!("{owner}:{}", digest(project_path))
            || binding.get("user_id").and_then(Value::as_u64) != Some(owner)
        {
            return fail("database_integrity", "Project report relay Router binding is invalid");
        }
        if conv_id == source.coordinator_id || project_path == source.project_path {
            continue;
        }
        let destination = ReportScope {
            owner,
            project_path: project_path.to_owned(),
            coordinator_id: conv_id.to_owned(),
            binding_revision: version,
        };
        if binding
            .get("availability")
            .is_some_and(|availability| availability != "available")
            || !settings
                .as_ref()
                .is_some_and(|settings| destination.matches_conversation_settings(settings))
        {
            return fail("database_conflict", "Project report relay destination is unavailable");
        }
        let marked = binding
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|role| role.eq_ignore_ascii_case("global_router_l0"))
            || settings
                .as_ref()
                .is_some_and(router_report_notice::settings_mark_global_router);
        if marked {
            explicit.push(destination);
        } else {
            shaped.push(destination);
        }
    }
    let candidates = if !explicit.is_empty() { explicit } else { shaped };
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.into_iter().next()),
        _ => fail("database_conflict", "Project report relay destination is ambiguous"),
    }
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

pub(super) fn reserve(session: &Session<'_>, scope: &ReportScope, report_turn: &str, _config: &Value) -> OpResult<()> {
    let Some(destination) = resolve_router_destination(session, scope)? else {
        return Ok(());
    };
    let Some(reservation) = Reservation::from_destination(scope, report_turn, destination) else {
        return fail("database_integrity", "Project report relay reservation is invalid");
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
