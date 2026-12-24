//! Commit a responsibility's debit and child grant with the fenced automation
//! dispatch intent. Turn creation and provider execution keep their own fences.

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::automation_run::{conflict, digest, integrity, invalid, put, read, text};
use crate::generated_project_dispatch_storage::{DOCUMENTS, HEADS};
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
use crate::{entity::EntityKey, versioned_document};
use serde_json::{json, Value};
use std::io;
use tofu_contracts::project_dispatch::{
    COORDINATION_BINDING_NAMESPACE, LEGACY_NAMESPACE, RESPONSIBILITIES_NAMESPACE, STORAGE_FORMAT,
};
use tofu_contracts::project_dispatch_cutover::append_document;
use tofu_contracts::project_responsibility::{
    assignment_head, mark_inactive, matches_binding, scope_change_count, scope_is_stopped,
    Allocation, Occurrence, Settlement,
};

pub(crate) fn settle(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    current: &Value,
    run: &Value,
    tenant: &str,
) -> io::Result<()> {
    let owner = tx.owner_user_id();
    let Some(settlement) = Settlement::transition(current, run, owner, tenant).map_err(invalid)?
    else {
        return Ok(());
    };
    let occurrence = &settlement.occurrence;
    let key = format!("{owner}:{}", digest(occurrence.project.as_bytes()));
    let envelope = read(db, tx, RESPONSIBILITIES_NAMESPACE, &key)?
        .ok_or_else(|| conflict("Responsibility grant is missing"))?;
    let mut record = envelope["value"].clone();
    let index = occurrence
        .record_index(&record, run, owner, tenant)
        .ok_or_else(|| conflict("Responsibility grant differs from its automation"))?;
    let view = &mut record["responsibilities"][index]["view"];
    if settlement.status != "unknown" {
        let entries = view["occurrences"]
            .as_array()
            .ok_or_else(|| integrity("Responsibility ledger is malformed"))?;
        let child = entries
            .iter()
            .find(|entry| entry["occurrenceId"] == occurrence.id)
            .and_then(|entry| entry["assignmentId"].as_str());
        if let Some(child) = child {
            let doc = crate::turn::project_birth::assignment_document(db, tx, &key, child)?
                .ok_or_else(|| conflict("Responsibility child is missing"))?;
            let attempt: Value = match doc.record()["execution"]["attemptId"].as_str() {
                Some(id) => crate::turn::attempt_get(db, tx, id)?
                    .as_deref()
                    .map(serde_json::from_slice)
                    .transpose()
                    .map_err(|_| integrity("Responsibility child Attempt is malformed"))?
                    .unwrap_or(Value::Null),
                None => Value::Null,
            };
            if !settlement.confirms(doc.record(), &attempt) {
                return Err(conflict("Responsibility child settlement changed"));
            }
        } else if settlement.status != "cancelled" {
            return Err(conflict("Responsibility child is missing"));
        }
    }
    if settlement.write(view).map_err(integrity)? {
        let now = db.worker_lease_now_ms()?;
        let version = envelope["version"]
            .as_u64()
            .ok_or_else(|| integrity("Responsibility version is missing"))?;
        put(
            db,
            tx,
            RESPONSIBILITIES_NAMESPACE,
            &key,
            &record,
            version,
            now,
        )?;
    }
    Ok(())
}

pub(crate) fn reserve(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    current_run: &Value,
    run: &Value,
    tenant: &str,
) -> io::Result<()> {
    if current_run["steps"]["responsibility"]["status"] == "dispatching" {
        return Ok(());
    }
    let owner = tx.owner_user_id();
    let Some(occurrence) = Occurrence::dispatch(run, owner, tenant).map_err(invalid)? else {
        return Ok(());
    };
    let project = occurrence.project;
    let key = format!("{owner}:{}", digest(project.as_bytes()));
    let record = read(db, tx, RESPONSIBILITIES_NAMESPACE, &key)?
        .ok_or_else(|| conflict("Responsibility grant is missing"))?;
    let mut value = record["value"].clone();
    let index = occurrence
        .record_index(&value, run, owner, tenant)
        .ok_or_else(|| conflict("Responsibility grant differs from its automation"))?;
    let version = record["version"]
        .as_u64()
        .ok_or_else(|| integrity("Responsibility version is missing"))?;
    let row = &value["responsibilities"][index];
    let head = read(db, tx, HEADS, &key)?;
    if head
        .as_ref()
        .is_none_or(|head| head["value"]["state"].get("format").is_none())
        && read(db, tx, LEGACY_NAMESPACE, &key)?.is_some()
    {
        return Err(conflict(
            "Responsibility requires the project dispatch cutover",
        ));
    }
    let (head_version, mut state) = assignment_head(head.as_ref(), owner, project)
        .ok_or_else(|| conflict("Project dispatch head is not ready"))?;
    let count = scope_change_count(&state)
        .ok_or_else(|| integrity("Invalid project scope change count"))?;
    let stopped = if count == 0 {
        false
    } else {
        let prefix =
            versioned_document::record_composite_key(DOCUMENTS, &format!("{key}:scope_changes:"))?;
        let (start, end) =
            EntityKey::prefix_range(tx.tenant_id(), owner, RECORD_DOCUMENT_NAMESPACE, &prefix)?;
        let documents: Value = serde_json::from_slice(&versioned_document::list(
            db,
            tx,
            &start,
            &end,
            DOCUMENTS,
            count + 1,
        )?)
        .map_err(|_| integrity("Project scope change documents are malformed"))?;
        scope_is_stopped(row, &documents, count)
            .ok_or_else(|| integrity("Project scope change evidence differs from its head"))?
    };
    let now = db.worker_lease_now_ms()?;
    let deadline = run["deadlineAt"]
        .as_f64()
        .ok_or_else(|| invalid("Responsibility run deadline is missing"))?;
    let allocation = occurrence
        .allocate(
            value.clone(),
            index,
            stopped,
            now as f64 / 1000.0,
            deadline,
            digest,
        )
        .map_err(integrity)?;
    let next = match allocation {
        Allocation::Unchanged => return Ok(()),
        Allocation::Inactive(record) => record,
        Allocation::Grant { record, assignment } => {
            if let Some(inactive) = unavailable(db, tx, row, owner, project, &key)? {
                mark_inactive(&mut value, index, inactive).map_err(integrity)?;
                value
            } else {
                let changes = append_document(&mut state, "assignments", &assignment, |id| {
                    digest(id.as_bytes())
                })
                .ok_or_else(|| {
                    integrity("Cannot place the responsibility grant in project history")
                })?;
                let head = json!({"format":STORAGE_FORMAT,"owner":owner,"projectPath":project,"state":state});
                put(db, tx, HEADS, &key, &head, head_version, now)?;
                for change in changes {
                    let collection = change["collection"].as_str().ok_or_else(|| {
                        integrity("Project history change is missing its collection")
                    })?;
                    let change_id = change["id"]
                        .as_str()
                        .ok_or_else(|| integrity("Project history change is missing its id"))?;
                    let logical_key = format!("{key}:{collection}:{change_id}");
                    put(db, tx, DOCUMENTS, &logical_key, &change["value"], 0, now)?;
                }
                record
            }
        }
    };
    put(
        db,
        tx,
        RESPONSIBILITIES_NAMESPACE,
        &key,
        &next,
        version,
        now,
    )?;
    Ok(())
}

fn unavailable(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    row: &Value,
    owner: u64,
    project: &str,
    key: &str,
) -> io::Result<Option<&'static str>> {
    let binding = read(db, tx, COORDINATION_BINDING_NAMESPACE, key)?.unwrap_or(Value::Null);
    if !matches_binding(row, &binding, owner, project) {
        return Ok(Some("paused"));
    }
    let assignment = &row["view"]["request"]["assignment"];
    let coordinator = text(assignment, "coordinatorId", 256)?;
    let recipient = text(assignment, "recipientId", 256)?;
    let created = row["createdAt"]
        .as_f64()
        .ok_or_else(|| integrity("Responsibility grant clock is missing"))?;
    let (valid, stopped) = crate::turn::project_birth::participant_evidence(
        db,
        tx,
        [coordinator, recipient],
        project,
        created,
    )?;
    if stopped || !valid {
        return Ok(Some(if stopped { "cancelled" } else { "paused" }));
    }
    let source = &assignment["authorizationSource"];
    let turn = crate::turn::get_with_projection(
        db,
        tx,
        coordinator,
        text(source, "turnId", 256)?,
        false,
        None,
    )?;
    let turn: Value = turn
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| integrity("Responsibility source Turn is malformed"))?
        .unwrap_or(Value::Null);
    Ok(
        (turn["actor"] != "human" || turn["projectionRevision"] != source["projectionRevision"])
            .then_some("paused"),
    )
}
