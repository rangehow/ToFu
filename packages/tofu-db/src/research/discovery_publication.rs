//! Budgeted Discovery publication proof for the native writer transaction.

use super::{conflict, invalid_data, research_action_record};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
use crate::versioned_document;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::research_discovery::{
    PublicationEvidence, BUDGETS, EVIDENCE_PAGE_ROWS, JOURNAL, OWNERS, RUNS,
};

pub(crate) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn verify(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task: &str,
    evidence: &PublicationEvidence,
) -> io::Result<()> {
    let rejected = || conflict("Discovery owner, checkpoints or paid usage could not be verified");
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
    let mut journal = evidence
        .journal(owner, task, key, &run, &budget, &claim, hash)
        .ok_or_else(rejected)?;

    #[cfg(feature = "native-runtime-checkpoints")]
    let exited =
        tofu_runtime::checkpoint_writer::legacy_research_writer_quiescent(&claim["process"])
            .unwrap_or(false);
    #[cfg(not(feature = "native-runtime-checkpoints"))]
    let exited = false;
    if !exited {
        return Err(rejected());
    }

    let tenant = transaction.tenant_id();
    let (mut from, end) = EntityKey::prefix_range(
        tenant,
        owner,
        RECORD_DOCUMENT_NAMESPACE,
        &versioned_document::record_composite_key(JOURNAL, journal.key_prefix())?,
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
            journal.observe(row).ok_or_else(rejected)?;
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
    if journal.finish(evidence) {
        Ok(())
    } else {
        Err(rejected())
    }
}
