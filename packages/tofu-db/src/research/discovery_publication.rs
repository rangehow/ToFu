//! Budgeted Discovery publication proof for the native writer transaction.

use super::{conflict, invalid_data, research_action_record};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
use crate::versioned_document;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_contracts::research_discovery::{
    PublicationEvidence, BUDGETS, EVIDENCE_PAGE_ROWS, JOURNAL, OWNERS, RUNS,
};

use tofu_contracts::research_review_dispatch::{DispatchCommand, ReviewedRun, Transition, STATE};

pub(crate) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn verify(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task: &str,
    evidence: &PublicationEvidence,
) -> io::Result<()> {
    let owner = transaction.owner_user_id();
    let key = format!("{owner}:{}", hash(task.as_bytes()));
    let (run, _) = research_action_record(database, transaction, RUNS, &format!("{owner}:{task}"))?
        .ok_or_else(rejected)?;
    let (budget, 1) =
        research_action_record(database, transaction, BUDGETS, &key)?.ok_or_else(rejected)?
    else {
        return Err(rejected());
    };
    let (claim, 1) =
        research_action_record(database, transaction, OWNERS, &key)?.ok_or_else(rejected)?
    else {
        return Err(rejected());
    };
    check_exited(&claim)?;
    if evidence.has_review_transition() {
        let mut review = evidence
            .review_journal(owner, task, key, &run, &budget, &claim, hash)
            .ok_or_else(rejected)?;
        let prefix = review.key_prefix().to_owned();
        read_journal(database, transaction, &prefix, |row| review.observe(row))?;
        if !review.fully_settled(evidence.total_tokens) {
            return Err(rejected());
        }
        return Ok(());
    }
    let mut journal = evidence
        .journal(owner, task, key, &run, &budget, &claim, hash)
        .ok_or_else(rejected)?;
    let prefix = journal.key_prefix().to_owned();
    read_journal(database, transaction, &prefix, |row| journal.observe(row))?;
    if journal.finish(evidence) {
        Ok(())
    } else {
        Err(rejected())
    }
}

fn rejected() -> io::Error {
    conflict("Discovery owner, checkpoints or paid usage could not be verified")
}

fn check_exited(claim: &Value) -> io::Result<()> {
    #[cfg(feature = "native-runtime-checkpoints")]
    let exited =
        tofu_runtime::checkpoint_writer::legacy_research_writer_quiescent(&claim["process"])
            .unwrap_or(false);
    #[cfg(not(feature = "native-runtime-checkpoints"))]
    let exited = {
        let _ = claim;
        false
    };
    if !exited {
        return Err(rejected());
    }
    Ok(())
}

pub(super) fn read_journal(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key_prefix: &str,
    mut observe: impl FnMut(&Value) -> Option<()>,
) -> io::Result<()> {
    let owner = transaction.owner_user_id();
    let tenant = transaction.tenant_id();
    let (mut from, end) = EntityKey::prefix_range(
        tenant,
        owner,
        RECORD_DOCUMENT_NAMESPACE,
        &versioned_document::record_composite_key(JOURNAL, key_prefix)?,
    )?;
    loop {
        let page = versioned_document::list(
            database,
            transaction,
            &from,
            &end,
            JOURNAL,
            EVIDENCE_PAGE_ROWS,
        )?;
        let rows: Vec<Value> = serde_json::from_slice(&page)
            .map_err(|_| invalid_data("Malformed Research physical usage page"))?;
        for row in &rows {
            observe(row).ok_or_else(rejected)?;
        }
        if rows.len() < EVIDENCE_PAGE_ROWS {
            break;
        }
        let last = rows
            .last()
            .and_then(|row| row["key"].as_str())
            .ok_or_else(|| invalid_data("Malformed Research physical usage cursor"))?;
        from = versioned_document::record_key(tenant, owner, JOURNAL, &format!("{last}\0"))?;
    }
    Ok(())
}

pub(crate) fn transition_review(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task: &str,
    command: &DispatchCommand,
    updated_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let owner = transaction.owner_user_id();
    let tenant = transaction.tenant_id();
    let key = format!("{owner}:{}", hash(task.as_bytes()));
    let run_key = format!("{owner}:{task}");
    let (mut run, version) =
        research_action_record(database, transaction, RUNS, &run_key)?.ok_or_else(rejected)?;
    if version != command.version {
        return Err(conflict("Research review record version changed"));
    }
    let (budget, 1) =
        research_action_record(database, transaction, BUDGETS, &key)?.ok_or_else(rejected)?
    else {
        return Err(rejected());
    };
    let (claim, 1) =
        research_action_record(database, transaction, OWNERS, &key)?.ok_or_else(rejected)?
    else {
        return Err(rejected());
    };
    check_exited(&claim)?;
    let mut review = ReviewedRun::load(
        owner,
        task,
        key,
        &run,
        &budget,
        &claim,
        &command.producer_id,
        hash,
    )
    .ok_or_else(rejected)?;
    let prefix = review.key_prefix().to_owned();
    read_journal(database, transaction, &prefix, |row| review.observe(row))?;
    let admission_time_ms = match &command.transition {
        Transition::Reserve(_) => {
            let elapsed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            u64::try_from(elapsed.as_millis()).map_err(io::Error::other)?
        }
        Transition::Settle(_) => updated_at_ms,
    };
    let (state, write) = review
        .transition(command.transition.clone(), admission_time_ms)
        .map_err(|error| conflict(&format!("Research review: {error:?}")))?;
    let Some(write) = write else {
        return serde_json::to_vec(&json!({"version":version,"changed":false}))
            .map_err(io::Error::other);
    };
    let put = |transaction: &mut AuthorityTransaction,
               namespace: &str,
               logical_key: &str,
               value: &Value,
               expected_version: u64| {
        versioned_document::put(
            database,
            transaction,
            versioned_document::PutRequest {
                key: versioned_document::record_key(tenant, owner, namespace, logical_key)?,
                namespace: namespace.to_owned(),
                logical_key: logical_key.to_owned(),
                value_json: serde_json::to_vec(value).map_err(io::Error::other)?,
                expected_version: Some(expected_version),
                updated_at_ms,
            },
        )
    };
    put(transaction, JOURNAL, &write.key(&prefix), &write.value, 0)?;
    run["checkpoint"][STATE] = serde_json::to_value(state).map_err(io::Error::other)?;
    put(transaction, RUNS, &run_key, &run, version)?;
    serde_json::to_vec(&json!({"version":version+1,"changed":true,"attempt_ordinal":write.ordinal}))
        .map_err(io::Error::other)
}
