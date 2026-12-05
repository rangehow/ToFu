//! Verify the retained budget and original producer inside the SQL publication transaction.

use super::{load_record_value, now_ms, record_list_owned, record_put_owned};
use crate::error::{fail, OpResult};
use crate::params;
use crate::session::Session;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::research_discovery::{PublicationEvidence, BUDGETS, EVIDENCE_PAGE_ROWS, JOURNAL, OWNERS, RUNS};

use tofu_contracts::research_review_dispatch::{DispatchCommand, ReviewedRun, STATE};

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn verify(session: &Session<'_>, user: u64, task: &str, terminal: &Value) -> OpResult<()> {
    let Some(evidence) = PublicationEvidence::from_terminal(terminal, hash) else {
        return rejected();
    };
    let key = format!("{user}:{}", hash(task.as_bytes()));
    let Some((run, _)) = lock(session, RUNS, &format!("{user}:{task}"))? else {
        return rejected();
    };
    let Some((budget, 1)) = lock(session, BUDGETS, &key)? else {
        return rejected();
    };
    let Some((claim, 1)) = lock(session, OWNERS, &key)? else {
        return rejected();
    };
    check_exited(&claim)?;
    if evidence.has_review_transition() {
        let Some(mut review) = evidence.review_journal(user, task, key, &run, &budget, &claim, hash) else {
            return rejected();
        };
        let prefix = review.key_prefix().to_owned();
        read_journal(session, &prefix, |row| review.observe(row))?;
        if !review.fully_settled(evidence.total_tokens) {
            return rejected();
        }
        return Ok(());
    }
    let Some(mut journal) = evidence.journal(user, task, key, &run, &budget, &claim, hash) else {
        return rejected();
    };
    let prefix = journal.key_prefix().to_owned();
    read_journal(session, &prefix, |row| journal.observe(row))?;
    if journal.finish(&evidence) {
        Ok(())
    } else {
        rejected()
    }
}

fn rejected<T>() -> OpResult<T> {
    fail("database_conflict", "Discovery owner, checkpoints or paid usage could not be verified")
}

fn check_exited(claim: &Value) -> OpResult<()> {
    if !tofu_process_identity::checkpoint_writer::legacy_research_writer_quiescent(&claim["process"]).unwrap_or(false) {
        return rejected();
    }
    Ok(())
}

fn lock(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Option<(Value, i64)>> {
    session
        .fetch_one_for_update(
            "SELECT value_json, version FROM storage_records WHERE namespace=? AND record_key=?",
            &params![namespace, key],
        )?
        .map(|row| Ok((load_record_value(namespace, row.get("value_json"))?, row.int("version")?)))
        .transpose()
}

pub(super) fn read_journal(
    session: &Session<'_>,
    key_prefix: &str,
    mut observe: impl FnMut(&Value) -> Option<()>,
) -> OpResult<()> {
    let mut cursor = String::new();
    loop {
        let list = json!({"namespace":JOURNAL, "prefix":key_prefix,
            "after_key":cursor, "limit":EVIDENCE_PAGE_ROWS});
        let page = record_list_owned(session, list.as_object().expect("Discovery journal query"))?;
        let Some(rows) = page.as_array() else { return rejected() };
        for row in rows {
            if observe(row).is_none() {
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
    Ok(())
}

pub(super) fn transition_review(
    session: &Session<'_>,
    owner: u64,
    task: &str,
    command: DispatchCommand,
) -> OpResult<Value> {
    let run_key = format!("{owner}:{task}");
    session.lock_key("record", &format!("{RUNS}:{run_key}"));
    let Some((mut run, version)) = lock(session, RUNS, &run_key)? else {
        return rejected();
    };
    if u64::try_from(version).ok() != Some(command.version) {
        return fail("database_conflict", "Research review record version changed");
    }
    let key = format!("{owner}:{}", hash(task.as_bytes()));
    let Some((budget, 1)) = lock(session, BUDGETS, &key)? else { return rejected() };
    let Some((claim, 1)) = lock(session, OWNERS, &key)? else { return rejected() };
    check_exited(&claim)?;
    let Some(mut review) = ReviewedRun::load(owner, task, key, &run, &budget, &claim, &command.producer_id, hash)
    else {
        return rejected();
    };
    let prefix = review.key_prefix().to_owned();
    read_journal(session, &prefix, |row| review.observe(row))?;
    let (state, write) = match review.transition(command.transition, now_ms().max(0) as u64) {
        Ok(result) => result,
        Err(error) => return fail("database_conflict", &format!("Research review: {error:?}")),
    };
    let Some(write) = write else {
        return Ok(json!({"version":version,"changed":false}));
    };
    let put = |namespace: &str, key: &str, value: Value, expected_version: i64| {
        let payload = json!({"namespace":namespace,"key":key,"value":value,"expected_version":expected_version});
        record_put_owned(session, payload.as_object().expect("Research review record mutation"))
    };
    put(JOURNAL, &write.key(&prefix), write.value, 0)?;
    run["checkpoint"][STATE] = json!(state);
    put(RUNS, &run_key, run, version)?;
    Ok(json!({"version":version+1,"changed":true,"attempt_ordinal":write.ordinal}))
}
