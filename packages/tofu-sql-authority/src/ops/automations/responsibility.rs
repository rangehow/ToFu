//! SQL transaction for the debit and scoped child grant of an automation run.

use super::{py::wall_ms, record_get, record_put_owned};
use crate::error::{fail, OpResult, StorageError};
use crate::ops::project_dispatch::{self, DOCUMENTS, HEADS};
use crate::session::Session;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::project_dispatch::{
    COORDINATION_BINDING_NAMESPACE, LEGACY_NAMESPACE, RESPONSIBILITIES_NAMESPACE, STORAGE_FORMAT,
};
use tofu_contracts::project_dispatch_cutover::append_document;
use tofu_contracts::project_responsibility::{
    assignment_head, mark_inactive, matches_binding, scope_change_count, scope_is_stopped, Allocation, Occurrence,
    Settlement,
};

pub(super) fn settle(session: &Session<'_>, current: &Value, run: &Value, owner: i64, tenant: &str) -> OpResult<()> {
    let Some(settlement) = Settlement::transition(current, run, owner as u64, tenant).map_err(conflict)? else {
        return Ok(());
    };
    let occurrence = &settlement.occurrence;
    let key = format!("{owner}:{}", digest(occurrence.project.as_bytes()));
    let envelope = record_get(session, RESPONSIBILITIES_NAMESPACE, &key)?
        .map(Value::Object)
        .ok_or_else(|| conflict("Responsibility grant is missing"))?;
    let mut record = envelope["value"].clone();
    let index = occurrence
        .record_index(&record, run, owner as u64, tenant)
        .ok_or_else(|| conflict("Responsibility grant differs from its automation"))?;
    let view = &mut record["responsibilities"][index]["view"];
    if settlement.status != "unknown" {
        let entries = view["occurrences"].as_array().ok_or_else(|| integrity("Responsibility ledger is malformed"))?;
        let child = entries
            .iter()
            .find(|entry| entry["occurrenceId"] == occurrence.id)
            .and_then(|entry| entry["assignmentId"].as_str());
        if let Some(child) = child {
            let doc = crate::ops::turns::project_birth::assignment_document(session, &key, child)?
                .ok_or_else(|| conflict("Responsibility child is missing"))?;
            let attempt = match doc.record()["execution"]["attemptId"].as_str() {
                Some(id) => {
                    let query = json!({"user_id": owner, "attempt_id": id});
                    let query_map = query.as_object().ok_or_else(|| integrity("Invalid attempt query"))?;
                    crate::ops::turns::read::attempt_get(session, query_map)?
                }
                None => Value::Null,
            };
            if !settlement.confirms(doc.record(), &attempt) {
                return Err(conflict("Responsibility child settlement changed").into());
            }
        } else if settlement.status != "cancelled" {
            return Err(conflict("Responsibility child is missing").into());
        }
    }
    if settlement.write(view).map_err(integrity)? {
        let version = envelope["version"].as_i64().ok_or_else(|| integrity("Responsibility version is missing"))?;
        record_put_owned(session, RESPONSIBILITIES_NAMESPACE, &key, &record, version)?;
    }
    Ok(())
}

fn conflict(message: &str) -> StorageError {
    StorageError::new("database_conflict", message)
}

fn integrity(message: &str) -> StorageError {
    StorageError::new("database_integrity", message)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn reserve(
    session: &Session<'_>,
    current_run: &Value,
    run: &Value,
    owner: i64,
    tenant: &str,
) -> OpResult<()> {
    if current_run["steps"]["responsibility"]["status"] == "dispatching" {
        return Ok(());
    }
    let Some(occurrence) = Occurrence::dispatch(run, owner as u64, tenant).map_err(conflict)? else {
        return Ok(());
    };
    let project = occurrence.project;
    let key = format!("{owner}:{}", digest(project.as_bytes()));
    let record = record_get(session, RESPONSIBILITIES_NAMESPACE, &key)?
        .map(Value::Object)
        .ok_or_else(|| conflict("Responsibility grant is missing"))?;
    let mut value = record["value"].clone();
    let index = occurrence
        .record_index(&value, run, owner as u64, tenant)
        .ok_or_else(|| conflict("Responsibility grant differs from its automation"))?;
    let version = record["version"].as_i64().ok_or_else(|| integrity("Responsibility version is missing"))?;
    let row = &value["responsibilities"][index];
    let head = project_dispatch::record_get(session, HEADS, &key)?;
    if head["value"]["state"].get("format").is_none() && record_get(session, LEGACY_NAMESPACE, &key)?.is_some() {
        return Err(conflict("Responsibility requires the project dispatch cutover").into());
    }
    let (head_version, mut state) = assignment_head((!head.is_null()).then_some(&head), owner as u64, project)
        .ok_or_else(|| conflict("Project dispatch head is not ready"))?;
    let count = scope_change_count(&state).ok_or_else(|| integrity("Invalid project scope change count"))?;
    let stopped = if count == 0 {
        false
    } else {
        let documents = project_dispatch::record_list(
            session,
            DOCUMENTS,
            &format!("{key}:scope_changes:"),
            "",
            count as i64 + 1,
            true,
            false,
        )?;
        scope_is_stopped(row, &documents, count)
            .ok_or_else(|| integrity("Project scope change evidence differs from its head"))?
    };
    let now = wall_ms() as f64 / 1000.0;
    let deadline = run["deadlineAt"].as_f64().ok_or_else(|| integrity("Responsibility run deadline is missing"))?;
    let allocation = occurrence.allocate(value.clone(), index, stopped, now, deadline, digest).map_err(integrity)?;
    let next = match allocation {
        Allocation::Unchanged => return Ok(()),
        Allocation::Inactive(record) => record,
        Allocation::Grant { record, assignment } => {
            if let Some(inactive) = unavailable(session, row, owner, project, &key)? {
                mark_inactive(&mut value, index, inactive).map_err(integrity)?;
                value
            } else {
                let changes = append_document(&mut state, "assignments", &assignment, |id| digest(id.as_bytes()))
                    .ok_or_else(|| integrity("Cannot place the responsibility grant in project history"))?;
                let head = json!({"format":STORAGE_FORMAT,"owner":owner,"projectPath":project,"state":state});
                project_dispatch::record_put(session, HEADS, &key, head_version as i64, &head)?;
                for change in changes {
                    let collection = change["collection"]
                        .as_str()
                        .ok_or_else(|| integrity("Responsibility change collection is missing"))?;
                    let change_id = change["id"]
                        .as_str()
                        .ok_or_else(|| integrity("Responsibility change id is missing"))?;
                    let logical_key = format!("{key}:{collection}:{change_id}");
                    project_dispatch::record_put(session, DOCUMENTS, &logical_key, 0, &change["value"])?;
                }
                record
            }
        }
    };
    record_put_owned(session, RESPONSIBILITIES_NAMESPACE, &key, &next, version)?;
    Ok(())
}

fn unavailable(
    session: &Session<'_>,
    row: &Value,
    owner: i64,
    project: &str,
    key: &str,
) -> OpResult<Option<&'static str>> {
    session.lock_key("record", &format!("{COORDINATION_BINDING_NAMESPACE}:{key}"));
    let binding = record_get(session, COORDINATION_BINDING_NAMESPACE, key)?.map(Value::Object).unwrap_or(Value::Null);
    if !matches_binding(row, &binding, owner as u64, project) {
        return Ok(Some("paused"));
    }
    let assignment = &row["view"]["request"]["assignment"];
    let Some(coordinator) = assignment["coordinatorId"].as_str() else {
        return fail("database_integrity", "Responsibility coordinator is missing");
    };
    let Some(recipient) = assignment["recipientId"].as_str() else {
        return fail("database_integrity", "Responsibility recipient is missing");
    };
    let created = row["createdAt"].as_f64().ok_or_else(|| integrity("Responsibility grant clock is missing"))?;
    let (valid, stopped) = crate::ops::turns::project_birth::participant_evidence(
        session,
        owner,
        project,
        [coordinator, recipient],
        created,
    )?;
    if stopped || !valid {
        return Ok(Some(if stopped { "cancelled" } else { "paused" }));
    }
    let source = &assignment["authorizationSource"];
    let turn_id = source["turnId"].as_str().ok_or_else(|| integrity("Responsibility source Turn is missing"))?;
    let turn = session.fetch_one_for_update(
        "SELECT actor, projection_revision FROM storage_conversation_turns WHERE conversation_id=? AND user_id=? AND turn_id=?",
        &crate::params![coordinator, owner, turn_id],
    )?;
    let valid = turn.is_some_and(|turn| {
        turn.text("actor") == "human" && turn.int("projection_revision").ok() == source["projectionRevision"].as_i64()
    });
    Ok((!valid).then_some("paused"))
}
