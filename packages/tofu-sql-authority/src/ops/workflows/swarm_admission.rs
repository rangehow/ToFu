//! `operations_pkg/_swarm_admission.py`: linearize a live Swarm handoff with
//! durable Turn Stop, exact teardown, and Continue rebind.

use serde_json::{json, Map, Value};

use super::swarm::SWARM_SESSION_STATUS_RUNNING;
use super::swarm_teardown::{
    lifecycle_row, lock_run, matches_header, normalize_project_path, parent_identity, parse_identity, session_header,
    session_identity, update_lifecycle, SwarmIdentity,
};
use super::{json_text, protocol};
use crate::codec::{self, py_eq};
use crate::error::{fail, OpResult};
use crate::json::truthy;
use crate::params;
use crate::payload::{integer, required_text, Payload};
use crate::session::Session;

const RESTART_REASONS: [&str; 6] =
    ["server_restart", "server_shutdown", "process_restart", "process_killed", "manual_restart", "boot_recovery"];

fn caller_parent(payload: &Payload) -> OpResult<Map<String, Value>> {
    let mut map = Map::new();
    map.insert("turn_id".into(), Value::String(required_text(payload, "turn_id", 128)?));
    map.insert("attempt_id".into(), Value::String(required_text(payload, "attempt_id", 128)?));
    map.insert("task_id".into(), Value::String(required_text(payload, "caller_task_id", 4096)?));
    Ok(map)
}

fn continue_authority(
    session: &Session<'_>,
    identity: &SwarmIdentity,
    parent: &Map<String, Value>,
    allow_completed: bool,
) -> OpResult<Value> {
    let owner = identity.owner_id;
    let conv = identity.conversation_id.as_str();
    let turn = parent["turn_id"].as_str().unwrap_or("");
    let attempt = parent["attempt_id"].as_str().unwrap_or("");
    let task = parent["task_id"].as_str().unwrap_or("");
    session.lock_key("conversation", &format!("{owner}:{conv}"));
    session.lock_key("turn_conversation", &format!("{owner}:{conv}"));
    session.lock_key("turn_attempt", turn);
    session.lock_key("attempt_events", attempt);
    session.lock_key("worker_job", task);
    let row = session.fetch_one(
        "SELECT t.status AS turn_status, a.status, a.operation, a.config_json, t.ordinal \
         FROM storage_conversation_turns t JOIN storage_generation_attempts a \
         ON a.attempt_id=t.current_attempt_id AND a.conversation_id=t.conversation_id \
         AND a.turn_id=t.turn_id JOIN storage_conversations c \
         ON c.id=t.conversation_id AND c.user_id=t.user_id \
         WHERE t.user_id=? AND t.conversation_id=? AND t.turn_id=? AND t.lane_id='main' \
         AND a.attempt_id=? AND a.task_id=?",
        &params![owner, conv, turn, attempt, task],
    )?;
    let allowed: &[&str] = if allow_completed { &["pending", "running", "completed"] } else { &["pending", "running"] };
    let Some(row) = row else {
        return fail("database_conflict", "Swarm Continue is not the current accepted attempt");
    };
    let turn_status = row.text("turn_status");
    let attempt_status = row.text("status");
    let operation = row.text("operation");
    if !allowed.contains(&turn_status.as_str())
        || !allowed.contains(&attempt_status.as_str())
        || !matches!(operation.as_str(), "continue" | "checkpoint_resume")
    {
        return fail("database_conflict", "Swarm Continue is not the current accepted attempt");
    }
    let job = session.fetch_one(
        "SELECT tenant_id, cancel_requested_at_ms, status FROM storage_worker_jobs WHERE user_id=? AND task_id=?",
        &params![owner, task],
    )?;
    if (task.starts_with("conversation-attempt:") && job.is_none())
        || job.as_ref().is_some_and(|j| {
            j.text("tenant_id") != identity.tenant_id
                || j.get("cancel_requested_at_ms").truthy()
                || matches!(j.text("status").as_str(), "completed" | "failed" | "cancelled")
        })
    {
        return fail("database_conflict", "Swarm Continue worker job is cancelled or unavailable");
    }
    let config = codec::load(row.get("config_json"))?;
    let empty = Map::new();
    let config_map = config.as_object().unwrap_or(&empty);
    let tenant_matches = config_map
        .get("_turnPrincipalTenantId")
        .map_or(identity.tenant_id.is_empty(), |v| py_eq(v, &Value::String(identity.tenant_id.clone())));
    let proj_raw = config_map
        .get("canonicalProjectPath")
        .filter(|v| truthy(v))
        .or_else(|| config_map.get("projectPath").filter(|v| truthy(v)))
        .map(crate::json::python_str)
        .unwrap_or_default();
    if !tenant_matches || normalize_project_path(&proj_raw) != identity.project_path {
        return fail("database_conflict", "Swarm Continue scope changed");
    }
    if attempt_status != "completed"
        && session
            .fetch_one(
                "SELECT 1 AS present FROM storage_conversation_turns \
                 WHERE user_id=? AND conversation_id=? AND lane_id='main' AND ordinal>? LIMIT 1",
                &params![owner, conv, row.int("ordinal")?],
            )?
            .is_some()
    {
        return fail("database_conflict", "Swarm Continue Turn is not the current main head");
    }
    Ok(config_map.get("_resumeSource").cloned().unwrap_or(Value::Null))
}

/// `_swarm_admission.py::admit`.
pub(super) fn admit(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let identity = parse_identity(payload)?;
    let caller = required_text(payload, "caller_task_id", 4096)?;
    let stage = payload.get("stage").and_then(Value::as_str);
    let continuing = payload.get("continue_binding") == Some(&Value::Bool(true));
    let Some(stage) = stage.filter(|s| matches!(*s, "restore" | "enqueue" | "worker_start")) else {
        return protocol("Invalid Swarm admission stage");
    };
    if stage == "restore" && !continuing {
        return protocol("Invalid Swarm admission stage");
    }
    let mut turn_id = payload.get("turn_id").cloned().unwrap_or(Value::Null);
    let mut attempt_id = payload.get("attempt_id").cloned().unwrap_or(Value::Null);
    let owner = identity.owner_id;
    let conv = identity.conversation_id.as_str();
    let mut parent: Option<Map<String, Value>> = None;
    if continuing {
        let p = caller_parent(payload)?;
        continue_authority(session, &identity, &p, stage == "worker_start")?;
        parent = Some(p);
    } else if !turn_id.is_null() || !attempt_id.is_null() || caller.starts_with("conversation-attempt:") {
        let t = required_text(payload, "turn_id", 128)?;
        let a = required_text(payload, "attempt_id", 128)?;
        session.lock_key("turn_conversation", &format!("{owner}:{conv}"));
        session.lock_key("attempt_events", &a);
        let row = session.fetch_one(
            "SELECT t.status AS turn_status, a.status AS attempt_status \
             FROM storage_conversation_turns t JOIN storage_generation_attempts a \
             ON a.attempt_id=t.current_attempt_id AND a.turn_id=t.turn_id \
             AND a.conversation_id=t.conversation_id \
             WHERE t.user_id=? AND t.conversation_id=? AND t.turn_id=? \
             AND a.attempt_id=? AND a.task_id=?",
            &params![owner, conv, t.as_str(), a.as_str(), caller.as_str()],
        )?;
        let allowed: &[&str] =
            if stage == "worker_start" { &["pending", "running", "completed"] } else { &["pending", "running"] };
        if row.as_ref().is_none_or(|r| {
            !allowed.contains(&r.text("turn_status").as_str()) || !allowed.contains(&r.text("attempt_status").as_str())
        }) {
            return fail("database_conflict", "Swarm caller is not the current accepted attempt");
        }
        turn_id = Value::String(t);
        attempt_id = Value::String(a);
    }

    let header = session_header(session, &identity.swarm_key)?;
    lock_run(session, &identity.run_id);
    let receipt = lifecycle_row(session, &identity.run_id, Some(owner))?;
    let Some(mut receipt) = receipt else {
        return fail("database_conflict", "Swarm run is not current and runnable");
    };
    if !matches_header(header.as_ref(), &identity)?
        || header.as_ref().and_then(|h| h.get("status").as_str()) != Some(SWARM_SESSION_STATUS_RUNNING)
        || !py_eq(receipt.get("identity").unwrap_or(&Value::Null), &identity.to_value())
        || !receipt.get("disposition").unwrap_or(&Value::Null).is_null()
    {
        return fail("database_conflict", "Swarm run is not current and runnable");
    }
    let epoch = integer(payload, "checkpoint_writer_epoch", Some(0), Some(0), None)?;
    let receipt_epoch = receipt.get("checkpoint_writer_epoch").cloned().unwrap_or(Value::from(0));
    if !py_eq(&Value::from(epoch), &receipt_epoch) {
        return fail("database_conflict", "Swarm handoff writer epoch changed");
    }
    let has_continue_parent = receipt.get("continue_parent").is_some_and(truthy);
    if has_continue_parent && (!truthy(&turn_id) || !truthy(&attempt_id)) {
        return fail("database_conflict", "Rebound Swarm run requires a current accepted caller");
    }
    if continuing {
        let p_val = Value::Object(parent.clone().expect("continuing parent"));
        let hdr = header.as_ref().expect("matched header");
        let hdr_parent = Value::Object(parent_identity(&codec::load(hdr.get("config_json"))?)?);
        if !py_eq(receipt.get("continue_parent").unwrap_or(&Value::Null), &p_val) || !py_eq(&hdr_parent, &p_val) {
            return fail("database_conflict", "Swarm Continue binding is no longer current");
        }
    }
    if receipt.get("activation_failed").is_some_and(truthy) {
        return fail("database_conflict", "Swarm Continue activation already failed");
    }
    if continuing && stage == "restore" {
        if receipt.get("restore_claimed").is_some_and(truthy) {
            return fail("database_conflict", "Swarm checkpoint restore was already admitted");
        }
        receipt.insert("restore_claimed".into(), Value::Bool(true));
        update_lifecycle(session, &receipt)?;
    } else if continuing && !receipt.get("restore_claimed").is_some_and(truthy) {
        return fail("database_conflict", "Swarm checkpoint restore has not been admitted");
    }
    if has_continue_parent && stage == "worker_start" && !receipt.get("worker_admitted").is_some_and(truthy) {
        receipt.insert("worker_admitted".into(), Value::Bool(true));
        update_lifecycle(session, &receipt)?;
    }
    Ok(json!({"admitted": true}))
}

/// `_swarm_admission.py::rebind_continue`.
pub(super) fn rebind_continue(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let identity = parse_identity(payload)?;
    let parent = caller_parent(payload)?;
    let parent_val = Value::Object(parent.clone());
    let source = continue_authority(session, &identity, &parent, false)?;
    let header = session_header(session, &identity.swarm_key)?;
    lock_run(session, &identity.run_id);
    let receipt = lifecycle_row(session, &identity.run_id, Some(identity.owner_id))?;
    let (Some(header), Some(mut receipt)) = (header, receipt) else {
        return fail("database_conflict", "Swarm Continue requires an undisposed exact run");
    };
    let header_specs = codec::load(header.get("specs_json"))?;
    if !matches_header(Some(&header), &identity)?
        || !py_eq(receipt.get("identity").unwrap_or(&Value::Null), &identity.to_value())
        || !receipt.get("disposition").unwrap_or(&Value::Null).is_null()
        || !py_eq(receipt.get("roster").unwrap_or(&Value::Null), &header_specs)
    {
        return fail("database_conflict", "Swarm Continue requires an undisposed exact run");
    }
    let config = codec::load(header.get("config_json"))?;
    let native_req = config.get("native_execution_required");
    if native_req.is_some_and(|v| !v.is_null() && *v != Value::Bool(false)) {
        return fail("database_conflict", "Native actor recovery is unsupported by SQL Swarm Continue");
    }
    let bound = parent_identity(&config)?;
    let bound_val = Value::Object(bound.clone());
    let replacement = payload.get("config");
    let expected_revision = integer(payload, "expected_updated_at", None, Some(0), None)?;
    let failed = payload.get("activation_failed") == Some(&Value::Bool(true));
    if failed && py_eq(receipt.get("activation_failed").unwrap_or(&Value::Null), &parent_val) {
        return Ok(json!({"failed_activation_recorded": true}));
    }
    if py_eq(&bound_val, &parent_val) && py_eq(receipt.get("continue_parent").unwrap_or(&Value::Null), &parent_val) {
        if failed
            && payload.get("unbound_only") != Some(&Value::Bool(true))
            && !receipt.get("worker_admitted").is_some_and(truthy)
        {
            receipt.insert("activation_failed".into(), parent_val);
            update_lifecycle(session, &receipt)?;
            return Ok(json!({"failed_activation_recorded": true}));
        }
        let header_updated = header.int("updated_at")?;
        if failed
            || py_eq(receipt.get("activation_failed").unwrap_or(&Value::Null), &parent_val)
            || receipt.get("worker_admitted").is_some_and(truthy)
            || !replacement.is_some_and(|r| py_eq(r, &config))
            || header_updated != expected_revision
            || header.get("status").as_str() != Some(SWARM_SESSION_STATUS_RUNNING)
        {
            return fail("database_conflict", "Swarm Continue binding is no longer runnable");
        }
        let epoch = receipt.get("checkpoint_writer_epoch").cloned().unwrap_or(Value::Null);
        return Ok(json!({"rebound": true, "checkpoint_writer_epoch": epoch}));
    }
    let predecessor_binding_val = match receipt.get("activation_failed") {
        Some(v) if truthy(v) => v.clone(),
        _ => bound_val.clone(),
    };
    let expected_bound_parent =
        receipt.get("continue_parent").or_else(|| receipt.get("parent")).unwrap_or(&Value::Null);
    let header_updated = header.int("updated_at")?;
    let pred_attempt = predecessor_binding_val.get("attempt_id").unwrap_or(&Value::Null);
    let pred_task = predecessor_binding_val.get("task_id").unwrap_or(&Value::Null);
    let pred_turn = predecessor_binding_val.get("turn_id").unwrap_or(&Value::Null);
    let Some(source_map) = source.as_object() else {
        return fail("database_conflict", "Swarm Continue predecessor or frozen revision changed");
    };
    if !py_eq(&bound_val, expected_bound_parent)
        || !py_eq(&parent["turn_id"], bound.get("turn_id").unwrap_or(&Value::Null))
        || py_eq(&parent["attempt_id"], bound.get("attempt_id").unwrap_or(&Value::Null))
        || !py_eq(source_map.get("attemptId").unwrap_or(&Value::Null), pred_attempt)
        || !py_eq(source_map.get("taskId").unwrap_or(&Value::Null), pred_task)
        || (!failed && header_updated != expected_revision)
    {
        return fail("database_conflict", "Swarm Continue predecessor or frozen revision changed");
    }
    let predecessor = session.fetch_one(
        "SELECT status FROM storage_generation_attempts WHERE attempt_id=? \
         AND conversation_id=? AND turn_id=? AND task_id=?",
        &params![
            pred_attempt.as_str().unwrap_or(""),
            identity.conversation_id.as_str(),
            pred_turn.as_str().unwrap_or(""),
            pred_task.as_str().unwrap_or(""),
        ],
    )?;
    let status = source_map.get("status").and_then(Value::as_str);
    let cause = source_map.get("cause").and_then(Value::as_str);
    let unentered = py_eq(receipt.get("activation_failed").unwrap_or(&Value::Null), &predecessor_binding_val)
        || (py_eq(receipt.get("continue_parent").unwrap_or(&Value::Null), &predecessor_binding_val)
            && receipt.get("worker_admitted") == Some(&Value::Bool(false)));
    let resumable = predecessor.as_ref().is_some_and(|p| p.get("status").as_str() == status)
        && ((!receipt.get("activation_failed").is_some_and(truthy)
            && status == Some("interrupted")
            && cause.is_some_and(|c| RESTART_REASONS.contains(&c))
            && header.get("status").as_str() == Some(SWARM_SESSION_STATUS_RUNNING))
            || (matches!(status, Some("interrupted" | "cancelled")) && cause == Some("user_abort"))
            || (status == Some("failed") && cause.is_some_and(|c| !c.is_empty()) && unentered));
    if !resumable {
        return fail("database_conflict", "Swarm Continue predecessor is not resumable");
    }
    if failed {
        receipt.insert("activation_failed".into(), parent_val);
        update_lifecycle(session, &receipt)?;
        return Ok(json!({"failed_activation_recorded": true}));
    }
    let Some(rep @ Value::Object(rep_map)) = replacement else {
        return fail("database_conflict", "Swarm Continue replacement config changed scope");
    };
    let rep_parent_ok = py_eq(&Value::Object(parent_identity(rep)?), &parent_val);
    let rep_id_ok = py_eq(
        &session_identity(&identity.swarm_key, &identity.run_id, &identity.conversation_id, rep)?.to_value(),
        &identity.to_value(),
    );
    let rep_native_ok = rep_map.get("native_execution_required").is_none_or(|v| *v == Value::Bool(false));
    if !rep_parent_ok || !rep_id_ok || !rep_native_ok {
        return fail("database_conflict", "Swarm Continue replacement config changed scope");
    }
    let current_epoch = receipt.get("checkpoint_writer_epoch").and_then(Value::as_i64).unwrap_or(0);
    let epoch = current_epoch + 1;
    receipt.insert("continue_parent".into(), parent_val);
    receipt.insert("checkpoint_writer_epoch".into(), Value::from(epoch));
    receipt.insert("continue_source".into(), predecessor_binding_val);
    receipt.insert("continue_source_failed".into(), Value::Bool(status == Some("failed")));
    receipt.insert("activation_failed".into(), Value::Null);
    receipt.insert("restore_claimed".into(), Value::Bool(false));
    receipt.insert("worker_admitted".into(), Value::Bool(false));
    update_lifecycle(session, &receipt)?;
    session.execute(
        "UPDATE swarm_sessions SET config_json=?, status=?, updated_at=? WHERE swarm_key=?",
        &params![json_text(rep)?, SWARM_SESSION_STATUS_RUNNING, header_updated + 1, identity.swarm_key.as_str()],
    )?;
    Ok(json!({"rebound": true, "checkpoint_writer_epoch": epoch}))
}
