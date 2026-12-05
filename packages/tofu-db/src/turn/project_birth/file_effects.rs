//! Project file worker effects through the same owned Turn and grant transaction.

use super::*;
use crate::worker_job::{require_conversation_publication_claim, PublicationClaim};
use tofu_contracts::project_file_grant::FileGrantEffect;

pub(crate) fn apply_file_grant_effect(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project: &str,
    effect: &FileGrantEffect,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let claim = PublicationClaim {
        worker_id: effect.worker_claim.worker_id.clone(),
        fencing_token: effect.worker_claim.fencing_token,
    };
    require_conversation_publication_claim(
        database,
        transaction,
        &effect.attempt_id,
        &effect.task_id,
        Some(&claim),
        effect.is_settlement(),
        false,
    )?;
    let turn = get_with_projection(
        database,
        transaction,
        &effect.conversation_id,
        &effect.turn_id,
        false,
        None,
    )?
    .ok_or_else(|| conflict("Project file effect Turn disappeared"))?;
    let attempt = attempt_get_with_config(database, transaction, &effect.attempt_id, true)?
        .ok_or_else(|| conflict("Project file effect Attempt disappeared"))?;
    let turn: Value = serde_json::from_slice(&turn).map_err(io::Error::other)?;
    let attempt: Value = serde_json::from_slice(&attempt).map_err(io::Error::other)?;
    let owner = transaction.owner_user_id();
    if !effect.matches_attempt(&attempt, &turn, owner, project) {
        return Err(conflict("Project file effect escaped its live Attempt"));
    }
    let key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let mut document = assignment_document(database, transaction, &key, &effect.assignment_id)?
        .ok_or_else(|| conflict("Project file effect assignment disappeared"))?;
    let row = document.record();
    if !effect.is_settlement() {
        let coordinator = row["request"]["coordinatorId"]
            .as_str()
            .ok_or_else(|| conflict("Project file Coordinator is missing"))?;
        let created = row["grant"]["createdAt"]
            .as_f64()
            .ok_or_else(|| conflict("Project file grant date is missing"))?;
        let (binding, version) = record(database, transaction, BINDINGS, &key)?
            .ok_or_else(|| conflict("Project file coordination binding disappeared"))?;
        if !tofu_contracts::project_dispatch::coordination_binding_matches(
            &binding,
            version,
            owner,
            project,
            coordinator,
            &row["grant"]["bindingRevision"],
        ) {
            return Err(conflict("Project file coordination binding changed"));
        }
        check_participants(
            database,
            transaction,
            [coordinator, &effect.conversation_id],
            project,
            created,
        )?;
        check_dependencies(database, transaction, row, &key, true)?;
        let source = &row["request"]["authorizationSource"];
        let source_id = source["turnId"]
            .as_str()
            .ok_or_else(|| conflict("Project file source Turn is missing"))?;
        let source_turn =
            get_with_projection(database, transaction, coordinator, source_id, false, None)?
                .ok_or_else(|| conflict("Project file source Turn disappeared"))?;
        let source_turn: Value = serde_json::from_slice(&source_turn).map_err(io::Error::other)?;
        if source_turn["actor"] != "human"
            || source_turn["projectionRevision"] != source["projectionRevision"]
        {
            return Err(conflict("Project file source Turn changed"));
        }
    }
    let update = effect
        .apply(row, &attempt["config"], now_ms as f64 / 1000.0, |bytes| {
            format!("{:x}", Sha256::digest(bytes))
        })
        .map_err(conflict)?;
    if row[update.field] != update.entries {
        document.record_mut()[update.field] = update.entries;
        put(
            database,
            transaction,
            format!("{key}:assignments:{}", document.storage_id),
            document.version,
            document.stored_value(),
            now_ms,
        )?;
    }
    encode_response(&json!({"ok":true,"receipt":update.receipt}))
}
