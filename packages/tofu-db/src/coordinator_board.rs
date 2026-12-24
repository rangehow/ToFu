//! Commit a verified Coordinator board and its history in one native transaction.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::coordinator_board::{self as contract, Write};
use tofu_contracts::coordinator_report::ReportScope;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::semantic_executor::conflict_fence;
use crate::versioned_document::{self, PutRequest};
use crate::worker_job::PublicationClaim;

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

pub(super) fn get(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    key: &str,
) -> io::Result<(Value, u64)> {
    let entity =
        versioned_document::record_key(tx.tenant_id(), tx.owner_user_id(), namespace, key)?;
    match versioned_document::get_value_with_version(database, tx, &entity, namespace, key)? {
        Some((bytes, version)) => Ok((serde_json::from_slice(&bytes)?, version)),
        None => Ok((Value::Null, 0)),
    }
}

pub(super) fn put(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    key: String,
    version: u64,
    value: &Value,
    updated_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let entity =
        versioned_document::record_key(tx.tenant_id(), tx.owner_user_id(), namespace, &key)?;
    versioned_document::put(
        database,
        tx,
        PutRequest {
            key: entity,
            namespace: namespace.to_owned(),
            logical_key: key,
            value_json: serde_json::to_vec(value)?,
            expected_version: Some(version),
            updated_at_ms,
        },
    )
}

fn index(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    scope: &ReportScope,
    head: &Value,
    now: u64,
) -> io::Result<()> {
    let prefix = contract::history_prefix(scope, digest);
    let namespace = contract::history_namespace();
    for entry in
        contract::history_delta(head, scope).ok_or_else(|| conflict_fence(contract::CONFLICT))?
    {
        let entry_key = entry["key"].as_str().ok_or_else(|| {
            crate::entity::invalid_data("coordinator board history entry missing string key")
        })?;
        let key = format!("{prefix}{entry_key}");
        let (stored, version) = get(database, tx, namespace, &key)?;
        if !contract::already_indexed(&stored, entry).map_err(conflict_fence)? {
            put(database, tx, namespace, key, version, entry, now)?;
        }
    }
    Ok(())
}

pub(crate) fn commit(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    write: &Write,
    now: u64,
) -> io::Result<Vec<u8>> {
    let scope = &write.scope;
    let proof = PublicationClaim::parse(Some(&json!(write.worker_claim)))?;
    crate::worker_job::require_conversation_publication_claim(
        database,
        tx,
        &write.attempt_id,
        &write.task_id,
        proof.as_ref(),
        false,
        false,
    )?;
    let config = crate::turn::current_main_attempt_config(
        database,
        tx,
        &scope.coordinator_id,
        &write.turn_id,
        &write.attempt_id,
        &write.task_id,
        Some("conversation_executor"),
    )?
    .filter(|config| write.authorized_attempt(config))
    .ok_or_else(|| conflict_fence(contract::CONFLICT))?;
    crate::coordinator_report_publication::require_scope(database, tx, scope)?;
    let namespace = contract::namespace();
    let key = contract::head_key(scope, digest);
    let (previous, version) = get(database, tx, namespace, &key)?;
    if let Some(prior_scope) = write
        .prior_scope(&previous, version)
        .map_err(conflict_fence)?
    {
        index(database, tx, &prior_scope, &previous, now)?;
    }
    index(database, tx, scope, &write.head, now)?;
    let receipt = put(database, tx, namespace, key, version, &write.head, now)?;
    crate::coordinator_deadline::reserve(
        database,
        tx,
        scope,
        &write.head,
        config["model"].as_str().unwrap_or_default(),
        now,
    )?;
    tx.note_conversation_watch_hint(scope.coordinator_id.clone());
    Ok(receipt)
}
