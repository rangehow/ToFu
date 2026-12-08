//! Commit a live Coordinator board and its history in one SQL transaction.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_board as contract;
use tofu_contracts::coordinator_report::ReportScope;

use crate::error::{fail, OpResult, StorageError};
use crate::ops::project_dispatch::record_put;
use crate::payload::Payload;
use crate::session::Session;

use super::coordinator_report::{locked_record, require_scope};

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn conflict(message: &'static str) -> StorageError {
    StorageError::new("database_conflict", message)
}

fn index(session: &Session<'_>, scope: &ReportScope, head: &Value) -> OpResult<()> {
    let prefix = contract::history_prefix(scope, digest);
    let namespace = contract::history_namespace();
    for entry in contract::history_delta(head, scope).ok_or_else(|| conflict(contract::CONFLICT))? {
        let key = format!("{prefix}{}", entry["key"].as_str().expect("validated history key"));
        let stored = locked_record(session, namespace, &key)?;
        if !contract::already_indexed(&stored["value"], entry).map_err(conflict)? {
            record_put(session, namespace, &key, stored["version"].as_i64().unwrap_or(0), entry)?;
        }
    }
    Ok(())
}

pub(crate) fn commit(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let write = contract::from_payload(payload, digest)
        .ok_or_else(|| StorageError::protocol("Invalid Coordinator board write"))?;
    let owner = i64::try_from(write.scope.owner).map_err(|_| StorageError::protocol("Invalid Coordinator owner"))?;
    let scope = &write.scope;
    super::require_owner_publication_claim(
        session,
        &write.attempt_id,
        &write.task_id,
        owner,
        &json!(write.worker_claim),
    )?;
    let attempt = super::current_main_attempt(
        session,
        owner,
        &scope.coordinator_id,
        &write.turn_id,
        &write.attempt_id,
        &write.task_id,
    )?;
    let Some((config, _, _)) =
        attempt.filter(|(config, _, mode)| mode == "conversation_executor" && write.authorized_attempt(config))
    else {
        return fail("database_conflict", contract::CONFLICT);
    };
    require_scope(session, scope)?;
    let namespace = contract::namespace();
    let key = contract::head_key(scope, digest);
    let previous = locked_record(session, namespace, &key)?;
    let version = previous["version"].as_i64().unwrap_or(0);
    if let Some(prior_scope) = write.prior_scope(&previous["value"], version as u64).map_err(conflict)? {
        index(session, &prior_scope, &previous["value"])?;
    }
    index(session, scope, &write.head)?;
    let receipt = record_put(session, namespace, &key, version, &write.head)?;
    super::coordinator_deadline::reserve(
        session,
        scope,
        &write.head,
        config["model"].as_str().unwrap_or_default(),
        super::core::now_ms() as u64,
    )?;
    session.hint_conversation_change(owner, &scope.coordinator_id);
    Ok(receipt)
}
