//! Atomic Research ideate dispatch transitions in the selected SQL authority.

use super::{discovery_birth, discovery_publication, now_ms};
use crate::error::{fail, OpResult};
use crate::ops::worker_jobs::claimed_job;
use crate::payload::{integer, required_text_512, Payload};
use crate::session::Session;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::research_discovery::{BUDGETS, JOURNAL, RUNS};
use tofu_contracts::research_discovery_birth::{self as birth, INDEX, PLAN};
use tofu_contracts::research_ideate::{self as ideate, DispatchCommand, IdeateLedger};
use tofu_contracts::research_review_dispatch::scoped_task;

fn hash(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}

fn rejected<T>() -> OpResult<T> {
    fail("database_conflict", "Research ideate stage or model evidence changed")
}

pub(super) fn transition(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner = integer(payload, "user_id", None, Some(1), None)? as u64;
    let key = required_text_512(payload, "key")?;
    let Some(task) = scoped_task(owner, &key).filter(|task| task.starts_with("research-")) else {
        return fail("database_forbidden", "Research ideate escaped its owner");
    };
    if payload.get("namespace").and_then(Value::as_str) != Some(RUNS)
        || payload.get("tenant_id").is_some_and(|value| value != "")
    {
        return fail("database_forbidden", "Research ideate escaped its owner");
    }
    let Some(command) =
        payload.get("research_ideate").and_then(|value| serde_json::from_value::<DispatchCommand>(value.clone()).ok())
    else {
        return fail("database_protocol_error", "Invalid Research ideate command");
    };
    let proof = payload.get("worker_claim").unwrap_or(&Value::Null);
    let job = claimed_job(session, &ideate::ideate_job_id(owner, task), owner as i64, proof)?;
    let settling = command.transition.is_settlement();
    if job["taskKind"] != ideate::JOB_KIND
        || job["payload"]["researchTaskId"] != task
        || (!settling && job["cancelRequestedAtMs"] != 0)
    {
        return rejected();
    }
    session.lock_key("record", &format!("{RUNS}:{key}"))?;
    let Some((mut run, version)) = discovery_birth::get(session, RUNS, &key)? else {
        return rejected();
    };
    if u64::try_from(version).ok() != Some(command.version) {
        return rejected();
    }
    let budget_key = format!("{owner}:{}", hash(task.as_bytes()));
    let Some((budget, 1)) = discovery_birth::get(session, BUDGETS, &budget_key)? else {
        return rejected();
    };
    let Some(mut ledger) = IdeateLedger::load(owner, task, &run, &budget, hash) else {
        return rejected();
    };
    let prefix = format!("{budget_key}-");
    discovery_publication::read_journal(session, &prefix, |row| ledger.observe(row))?;
    if !settling {
        let Some(request) = tofu_contracts::research_survey_map::admission(task, &run) else {
            return rejected();
        };
        let inputs = discovery_birth::papers(session, owner, &request)?;
        if birth::inputs(&request.seed_arxiv_ids, &inputs).as_ref() != Some(&run["checkpoint"][PLAN]["inputs"]) {
            return rejected();
        }
    }
    let now = now_ms().max(0) as u64;
    let Some((state, write, finalize)) = ledger.transition(command, now) else {
        return rejected();
    };
    let changed = write.is_some() || finalize.is_some();
    if !changed {
        return Ok(json!({"version":version,"changed":false}));
    }
    let Some(index_key) = birth::index_key(owner, task, &run) else {
        return rejected();
    };
    let Some((index, index_version)) = discovery_birth::get(session, INDEX, &index_key)? else {
        return rejected();
    };
    if index != birth::index(&run) {
        return rejected();
    }
    if let Some(write) = &write {
        discovery_birth::put(session, JOURNAL, &write.key(&prefix), write.value.clone(), 0)?;
    }
    match &finalize {
        Some(data) => {
            if !ideate::apply_finalize(&mut run, task, &state, data, now) {
                return rejected();
            }
        }
        None => {
            ideate::record_progress(&mut run, task, settling, now);
            run["checkpoint"][ideate::STATE] = match serde_json::to_value(&state) {
                Ok(value) => value,
                Err(_) => return rejected(),
            };
        }
    }
    discovery_birth::put(session, INDEX, &index_key, birth::index(&run), index_version)?;
    discovery_birth::put(session, RUNS, &key, run, version)?;
    Ok(json!({
        "version":version+1,
        "changed":true,
        "attempt_ordinal":write.as_ref().map(|row| row.ordinal).unwrap_or(state.base_ordinal + 1 + state.judges.len() as u64),
    }))
}
