//! Attempt binding, worker start, and related-turn announcements split out of `write.rs`.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::automation::{
    enqueue_task_started, execution_witness, start_context_is_valid, TaskStart, WORKER_EXECUTION_CONFIG_KEY,
};
use super::core::{attempt_public, now_ms, turn_event_append, turn_public, Obj};
use super::head::{advance_unchanged_revision, projection_map};
use super::patch::build_projection_patch;
use super::write::{dispatch_claims, fetch_attempt, fetch_turn, loaded_obj_or_empty};
use crate::codec::{dump_param, py_eq};
use crate::error::{fail, internal, OpResult};
use crate::json::{python_str, truthy};
use crate::ops::worker_jobs::{AfterCancel, Publication};
use crate::params;
use crate::payload::{get, integer, required_text, Payload};
use crate::session::{Session, SqlValue};

/// `_turn_related_announce`.
pub fn turn_related_announce(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let attempt_id = required_text(payload, "attempt_id", 128)?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let ids = get(payload, "turn_ids");
    let turn_ids: Vec<String> = match ids {
        _ if !truthy(ids) => vec![],
        Value::Array(items) => items.iter().filter(|item| truthy(item)).map(python_str).collect(),
        _ => return internal("turn_ids is not iterable"),
    };
    if turn_ids.is_empty() {
        return Ok(json!(false));
    }
    let Some(attempt) = fetch_attempt(session, &SqlValue::Text(attempt_id.clone()))? else { return Ok(json!(false)) };
    if !matches!(attempt.text("status").as_str(), "pending" | "running") {
        return Ok(json!(false));
    }
    let Some(root) = fetch_turn(session, attempt.get("turn_id"))? else { return Ok(json!(false)) };
    if root.int("user_id")? != user_id || root.get("current_attempt_id").as_str() != Some(attempt_id.as_str()) {
        return Ok(json!(false));
    }
    let mut related = Vec::new();
    let mut related_attempts = Vec::new();
    for turn_id in turn_ids {
        let row = session.fetch_one(
            "SELECT * FROM storage_conversation_turns WHERE turn_id=? AND conversation_id=?",
            &params![turn_id, attempt.get("conversation_id")],
        )?;
        let Some(row) = row else { continue };
        related.push(turn_public(session, &row)?);
        if row.get("current_attempt_id").truthy() {
            if let Some(child) = fetch_attempt(session, row.get("current_attempt_id"))? {
                related_attempts.push(attempt_public(&child)?);
            }
        }
    }
    if related.is_empty() {
        return Ok(json!(false));
    }
    let now = now_ms();
    let root_projection = Value::Object(projection_map(session, &root)?);
    let base = root.int("projection_revision")?;
    let bridge = build_projection_patch(&root_projection, &root_projection, base, base + 1);
    let revision = advance_unchanged_revision(session, &root, &root_projection, &bridge, now)?;
    let root_id = root.text("turn_id");
    let mut event = Obj::new();
    event.insert("projectionPatch".into(), bridge);
    event.insert(
        "turns".into(),
        Value::Array(
            related.into_iter().filter(|item| item.get("turnId") != Some(&Value::String(root_id.clone()))).collect(),
        ),
    );
    event.insert("attempts".into(), Value::Array(related_attempts));
    event.insert("updateKind".into(), json!("related_turns_created"));
    let conversation_id = attempt.text("conversation_id");
    let appended =
        turn_event_append(session, &attempt_id, &conversation_id, &root_id, revision, "projection_updated", event)?;
    session.execute(
        "UPDATE storage_conversations SET rev=rev+1, updated_at_ms=? WHERE id=? AND user_id=?",
        &params![now, conversation_id, root.get("user_id")],
    )?;
    Ok(json!({"changed": true, "_conversationSyncAttemptEvents": [appended["event"].clone()]}))
}

/// `_turn_attempt_bind`.
pub fn turn_attempt_bind(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let attempt_id = required_text(payload, "attempt_id", 128)?;
    let task_id = required_text(payload, "task_id", 256)?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let (legacy, claim, _) = dispatch_claims(payload, &attempt_id)?;
    let Some(attempt) = fetch_attempt(session, &SqlValue::Text(attempt_id.clone()))? else { return Ok(Value::Null) };
    let Some(turn) = fetch_turn(session, attempt.get("turn_id"))? else { return Ok(Value::Null) };
    if turn.int("user_id")? != user_id || turn.get("current_attempt_id").as_str() != Some(attempt_id.as_str()) {
        return Ok(Value::Null);
    }
    let status = attempt.text("status");
    if status != "pending" && status != "running" {
        return Ok(Value::Null);
    }
    let existing = attempt.text("task_id");
    if !existing.is_empty() && existing != legacy && existing != claim && existing != task_id {
        return fail("database_conflict", "Generation attempt is already bound to a task");
    }
    if existing == task_id {
        return attempt_public(&attempt);
    }
    let now = now_ms();
    session.execute(
        "UPDATE storage_generation_attempts SET task_id=? WHERE attempt_id=? AND status IN ('pending','running') AND task_id=?",
        &params![task_id, attempt_id.clone(), existing],
    )?;
    let base = turn.int("projection_revision")?;
    let revision = base + 1;
    if status == "pending" {
        let changed = session.execute(
            "UPDATE storage_conversation_turns SET projection_revision=?, updated_at=? WHERE turn_id=? AND current_attempt_id=? AND status='pending' AND projection_revision=?",
            &params![revision, now, turn.get("turn_id"), attempt_id.clone(), base],
        )?;
        if changed != 1 {
            return fail("database_conflict", "Pending turn changed during task binding");
        }
    }
    let Some(row) = fetch_attempt(session, &SqlValue::Text(attempt_id.clone()))? else {
        return fail("database_integrity", "Bound attempt is missing");
    };
    let mut result = attempt_public(&row)?;
    let mut events = Vec::new();
    if status == "pending" {
        let projection = Value::Object(projection_map(session, &turn)?);
        let mut event = Obj::new();
        event.insert("status".into(), json!("pending"));
        event.insert("dispatchState".into(), json!("queued"));
        event.insert("attempts".into(), Value::Array(vec![result.clone()]));
        event.insert("projectionPatch".into(), build_projection_patch(&projection, &projection, base, revision));
        let appended = turn_event_append(
            session,
            &attempt_id,
            &attempt.text("conversation_id"),
            &turn.text("turn_id"),
            revision,
            "status_changed",
            event,
        )?;
        session.execute(
            "UPDATE storage_conversations SET rev=rev+1, updated_at_ms=? WHERE id=? AND user_id=?",
            &params![now, turn.get("conversation_id"), turn.get("user_id")],
        )?;
        events.push(appended["event"].clone());
    }
    result["_conversationSyncAttemptEvents"] = Value::Array(events);
    Ok(result)
}

/// `_turn_attempt_start`.
pub fn turn_attempt_start(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let context = get(payload, "automation_context");
    let native_automation_event = match payload.get("native_automation_event") {
        None => false,
        Some(Value::Bool(true)) if context.is_null() => true,
        _ => return fail("database_protocol_error", "Invalid native task-start marker"),
    };
    if !context.is_null() && !start_context_is_valid(context) {
        return fail("database_protocol_error", "Invalid automation start context");
    }
    let attempt_id = required_text(payload, "attempt_id", 128)?;
    let task_id = required_text(payload, "task_id", 256)?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let Some(attempt) = fetch_attempt(session, &SqlValue::Text(attempt_id.clone()))? else { return Ok(Value::Null) };
    let Some(turn) = fetch_turn(session, attempt.get("turn_id"))? else { return Ok(Value::Null) };
    if turn.int("user_id")? != user_id
        || turn.get("current_attempt_id").as_str() != Some(attempt_id.as_str())
        || attempt.text("task_id") != task_id
    {
        return Ok(Value::Null);
    }
    Publication::Turn.check(
        session,
        &attempt_id,
        &task_id,
        user_id,
        get(payload, "worker_claim"),
        AfterCancel::Deny,
    )?;
    let witness = match payload.get("worker_process") {
        Some(process) => Some(execution_witness(process, get(payload, "worker_claim"))?),
        None => None,
    };
    let mut config = loaded_obj_or_empty(attempt.get("config_json"))?;
    if attempt.text("status") == "running" {
        if let Some(witness) = &witness {
            if !py_eq(config.get(WORKER_EXECUTION_CONFIG_KEY).unwrap_or(&Value::Null), witness) {
                return fail("database_conflict", "Worker entry identity cannot change after entry");
            }
        }
        return attempt_public(&attempt);
    }
    if attempt.text("status") != "pending" || turn.text("status") != "pending" {
        return Ok(Value::Null);
    }
    let now = now_ms();
    if !get(payload, "worker_claim").is_null()
        && pending_stop_matches(
            session,
            user_id,
            &attempt.text("conversation_id"),
            config.get("_dispatchRequestStartedAtMs"),
            now,
        )?
    {
        let cancellation = json!({
            "task_id": task_id, "user_id": user_id, "now_ms": now,
            "reason": "attempt_stopped_by_user",
        });
        let result = crate::ops::worker_jobs::worker_job_request_cancel(
            session,
            cancellation.as_object().expect("cancellation object"),
        )?;
        if result["accepted"] != true {
            return fail("database_conflict", "Pending Stop lost its worker job");
        }
        return Ok(json!({"entryRefused": "conversation_stop"}));
    }
    let reservation = if config.get(super::project_birth::CONSULTATION).is_some_and(Value::is_string) {
        if get(payload, "worker_claim").is_null() {
            return fail("database_conflict", "Project model entry requires its durable worker fence");
        }
        Some(super::project_birth::reserve_model(
            session,
            user_id,
            &attempt,
            &Value::Object(config.clone()),
            &task_id,
            now,
            get(payload, tofu_contracts::project_dispatch::SEGMENTED_GRANTS_WORKER) == &Value::Bool(true),
        )?)
    } else {
        None
    };
    if let Some(witness) = witness {
        config.insert(WORKER_EXECUTION_CONFIG_KEY.into(), witness);
    }
    let attempt_changed = session.execute(
        "UPDATE storage_generation_attempts SET status='running', started_at=COALESCE(started_at,?),config_json=? WHERE attempt_id=? AND task_id=? AND status='pending'",
        &params![now, dump_param(&Value::Object(config))?, attempt_id.clone(), task_id.clone()],
    )?;
    let base = turn.int("projection_revision")?;
    let revision = base + 1;
    let turn_changed = session.execute(
        "UPDATE storage_conversation_turns SET status='running', projection_revision=?, updated_at=? WHERE turn_id=? AND current_attempt_id=? AND status='pending' AND projection_revision=?",
        &params![revision, now, turn.get("turn_id"), attempt_id.clone(), base],
    )?;
    if attempt_changed != 1 || turn_changed != 1 {
        return fail("database_conflict", "Pending attempt changed during worker entry");
    }
    let Some(row) = fetch_attempt(session, &SqlValue::Text(attempt_id.clone()))? else {
        return fail("database_integrity", "Started attempt is missing");
    };
    let mut result = attempt_public(&row)?;
    let projection = Value::Object(projection_map(session, &turn)?);
    let mut event = Obj::new();
    event.insert("status".into(), json!("running"));
    event.insert("dispatchState".into(), json!("running"));
    event.insert("attempts".into(), Value::Array(vec![result.clone()]));
    event.insert("projectionPatch".into(), build_projection_patch(&projection, &projection, base, revision));
    let appended = turn_event_append(
        session,
        &attempt_id,
        &attempt.text("conversation_id"),
        &turn.text("turn_id"),
        revision,
        "status_changed",
        event,
    )?;
    session.execute(
        "UPDATE storage_conversations SET rev=rev+1, updated_at_ms=? WHERE id=? AND user_id=?",
        &params![now, turn.get("conversation_id"), turn.get("user_id")],
    )?;
    let derived = if native_automation_event
        && !get(payload, "worker_claim").is_null()
        && attempt.text("operation") == "generate"
        && reservation.is_none()
    {
        owned_human_task_start(session, user_id, &task_id, &turn)?
    } else {
        Value::Null
    };
    let context = if context.is_null() { &derived } else { context };
    if !context.is_null() {
        let start = TaskStart {
            attempt_id: &attempt_id,
            task_id: &task_id,
            conversation_id: &attempt.text("conversation_id"),
            turn_id: &turn.text("turn_id"),
            started_at_ms: row.int("started_at")?,
        };
        enqueue_task_started(session, user_id, context, &start, now)?;
    }
    if let Some(reservation) = reservation {
        result["projectModelReservation"] = reservation;
    }
    result["_conversationSyncAttemptEvents"] = json!([appended["event"].clone()]);
    Ok(result)
}

/// Obtain the event origin from the owned parent Turn and durable job grant.
fn owned_human_task_start(
    session: &Session<'_>,
    owner: i64,
    task: &str,
    turn: &crate::session::Row,
) -> OpResult<Value> {
    let Some(parent) = fetch_turn(session, turn.get("parent_turn_id"))? else {
        return Ok(Value::Null);
    };
    if parent.text("actor") != "human"
        || parent.int("user_id")? != owner
        || parent.text("conversation_id") != turn.text("conversation_id")
    {
        return Ok(Value::Null);
    }
    let request = Payload::from_iter([("task_id".into(), json!(task)), ("user_id".into(), json!(owner))]);
    let job = crate::ops::worker_jobs::worker_job_get(session, &request)?;
    let principal = &job["payload"]["principal"];
    let Some(tenant) = job["tenantId"].as_str() else {
        return Ok(Value::Null);
    };
    if principal["kind"] != "user"
        || principal["owner_user_id"] != owner
        || principal["tenant_id"].as_str().unwrap_or_default() != tenant
    {
        return Ok(Value::Null);
    }
    Ok(json!({"tenantId":tenant,"origin":"human","automationChain":[]}))
}

pub(super) fn pending_stop_matches(
    session: &Session<'_>,
    owner: i64,
    conversation: &str,
    request_started_ms: Option<&Value>,
    now_ms: i64,
) -> OpResult<bool> {
    // Keep the persisted format aligned with tofu-conversation-sync's broker_state.
    const NAMESPACE: &str = "conversation.pending_abort.v1";
    const TTL_SECONDS: f64 = 300.0;
    let Some(request_started_ms) = request_started_ms.and_then(Value::as_f64).filter(|started| *started > 0.0) else {
        return Ok(false);
    };
    let key = format!("{owner}:{:x}", Sha256::digest(conversation.as_bytes()));
    // Serialize with record.put even if the row has not been created yet.
    session.lock_key("record", &format!("{NAMESPACE}:{key}"))?;
    let row = crate::ops::core::records::record_get_value(session, NAMESPACE, &key)?;
    if row.is_null() {
        return Ok(false);
    }
    let value = &row["value"];
    let Some(stopped_at) =
        value["occurredAt"].as_f64().filter(|_| value["owner"] == owner && value["conversationId"] == conversation)
    else {
        return fail("database_integrity", "Conversation Stop fence is malformed");
    };
    Ok(stopped_at * 1000.0 >= request_started_ms && now_ms as f64 / 1000.0 - stopped_at <= TTL_SECONDS)
}

#[cfg(test)]
mod pending_stop_tests {
    use super::*;

    #[test]
    fn pending_stop_uses_the_owned_record_and_exact_request_order() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE storage_records(namespace TEXT, record_key TEXT, value_json TEXT, version INTEGER, updated_at_ms INTEGER)")
            .unwrap();
        let session = Session::new(&connection, "test", None, true);
        let namespace = "conversation.pending_abort.v1";
        let key = format!("7:{:x}", Sha256::digest("conv"));
        let value = json!({"owner": 7, "conversationId": "conv", "occurredAt": 10.00025});
        session
            .execute(
                "INSERT INTO storage_records VALUES (?, ?, ?, 1, 10000)",
                &params![namespace, &key, value.to_string()],
            )
            .unwrap();

        let fenced = |owner, conversation, started_ms: f64, now| {
            pending_stop_matches(&session, owner, conversation, Some(&json!(started_ms)), now)
        };
        assert!(fenced(7, "conv", 10000.0, 10001).unwrap());
        assert!(!fenced(7, "conv", 10000.75, 10001).unwrap());
        assert!(!fenced(7, "conv", 10000.0, 310001).unwrap());
        assert!(!fenced(8, "conv", 10000.0, 10001).unwrap());
        assert!(!fenced(7, "other", 10000.0, 10001).unwrap());
        session.execute("UPDATE storage_records SET value_json = '{}'", &[]).unwrap();
        assert!(fenced(7, "conv", 10000.0, 10001).is_err());
    }
}
