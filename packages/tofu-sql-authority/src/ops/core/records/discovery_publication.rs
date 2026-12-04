//! Verify the retained budget and original producer inside the SQL publication transaction.

use super::{load_record_value, record_list_owned};
use crate::error::{fail, OpResult};
use crate::params;
use crate::session::Session;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::research_discovery::{PublicationEvidence, BUDGETS, EVIDENCE_PAGE_ROWS, JOURNAL, OWNERS, RUNS};

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn verify(session: &Session<'_>, user: u64, task: &str, terminal: &Value) -> OpResult<()> {
    let rejected = || fail("database_conflict", "Discovery owner, checkpoints or paid usage could not be verified");
    let Some(evidence) = PublicationEvidence::from_terminal(terminal, hash) else {
        return rejected();
    };
    let key = format!("{user}:{}", hash(task.as_bytes()));
    let lock = |namespace: &str, key: &str| -> OpResult<Option<(Value, i64)>> {
        session
            .fetch_one_for_update(
                "SELECT value_json, version FROM storage_records WHERE namespace=? AND record_key=?",
                &params![namespace, key],
            )?
            .map(|row| Ok((load_record_value(namespace, row.get("value_json"))?, row.int("version")?)))
            .transpose()
    };
    let Some((run, _)) = lock(RUNS, &format!("{user}:{task}"))? else {
        return rejected();
    };
    let Some((budget, 1)) = lock(BUDGETS, &key)? else {
        return rejected();
    };
    let Some((claim, 1)) = lock(OWNERS, &key)? else {
        return rejected();
    };
    let Some(mut journal) = evidence.journal(user, task, key, &run, &budget, &claim, hash) else {
        return rejected();
    };
    if !tofu_process_identity::checkpoint_writer::legacy_research_writer_quiescent(&claim["process"]).unwrap_or(false) {
        return rejected();
    }

    let mut cursor = String::new();
    loop {
        let list = json!({"namespace":JOURNAL, "prefix":journal.key_prefix(),
            "after_key":cursor, "limit":EVIDENCE_PAGE_ROWS});
        let page = record_list_owned(session, list.as_object().expect("Discovery journal query"))?;
        let Some(rows) = page.as_array() else { return rejected() };
        for row in rows {
            if journal.observe(row).is_none() {
                return rejected();
            }
        }
        if rows.len() < EVIDENCE_PAGE_ROWS {
            break;
        }
        let Some(last) = rows.last().and_then(|row| row["key"].as_str()) else {
            return rejected();
        };
        cursor = last.to_owned();
    }
    if journal.finish(&evidence) {
        Ok(())
    } else {
        rejected()
    }
}
