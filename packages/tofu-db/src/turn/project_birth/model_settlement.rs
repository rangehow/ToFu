//! Settle an exact model intent and its live worker fence in one transaction.

use super::*;
use tofu_contracts::project_model_settlement::ModelSettlement;

pub(crate) fn settle_model_request(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project: &str,
    settlement: &ModelSettlement,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    use crate::worker_job::{require_conversation_publication_claim, PublicationClaim};
    let claim = PublicationClaim {
        worker_id: settlement.worker_claim.worker_id.clone(),
        fencing_token: settlement.worker_claim.fencing_token,
    };
    require_conversation_publication_claim(
        database,
        transaction,
        &settlement.attempt_id,
        &settlement.task_id,
        Some(&claim),
        true,
        false,
    )?;
    let turn = get_with_projection(
        database,
        transaction,
        &settlement.conversation_id,
        &settlement.turn_id,
        false,
        None,
    )?
    .ok_or_else(|| conflict("Project settlement Turn disappeared"))?;
    let attempt = attempt_get_with_config(database, transaction, &settlement.attempt_id, true)?
        .ok_or_else(|| conflict("Project settlement Attempt disappeared"))?;
    let turn = serde_json::from_slice(&turn).map_err(io::Error::other)?;
    let attempt = serde_json::from_slice(&attempt).map_err(io::Error::other)?;
    let owner = transaction.owner_user_id();
    if !settlement.matches_attempt(&attempt, &turn, owner, project) {
        return Err(conflict("Project settlement escaped its live Attempt"));
    }
    let key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let mut document = assignment_document(database, transaction, &key, &settlement.assignment_id)?
        .ok_or_else(|| conflict("Project settlement assignment disappeared"))?;
    if let Some(settled) = settlement
        .settle(document.record(), owner, project)
        .map_err(conflict)?
    {
        document.record_mut()["modelAttempts"] = settled;
        put(
            database,
            transaction,
            format!("{key}:assignments:{}", document.storage_id),
            document.version,
            document.stored_value(),
            now_ms,
        )?;
    }
    encode_response(&json!({"ok":true}))
}
