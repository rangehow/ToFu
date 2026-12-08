//! Atomic Research map intent/receipt transitions in the native writer.

use super::{conflict, discovery_birth, discovery_publication, research_action_record};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::worker_job::{self, PublicationClaim};
use serde_json::json;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_contracts::research_discovery::{BUDGETS, JOURNAL, RUNS};
use tofu_contracts::research_discovery_birth::{self as birth, INDEX, PLAN};
use tofu_contracts::research_survey_map::{self as survey, Command, MapLedger};

pub(crate) fn transition(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    task: &str,
    claim: &PublicationClaim,
    command: Command,
    updated_at: u64,
) -> io::Result<Vec<u8>> {
    let refused = || conflict("Research Survey stage or model evidence changed");
    let settling = command.transition.is_settlement();
    let phase = command.transition.phase();
    let owner = tx.owner_user_id();
    worker_job::require_research_claim(
        database,
        tx,
        task,
        &phase.job_id(owner, task),
        phase.kind(),
        claim,
        settling,
    )?;
    let key = format!("{owner}:{task}");
    let (mut run, version) =
        research_action_record(database, tx, RUNS, &key)?.ok_or_else(refused)?;
    if command.version != version {
        return Err(refused());
    }
    let hash = discovery_publication::hash;
    let budget_key = format!("{owner}:{}", hash(task.as_bytes()));
    let (budget, 1) =
        research_action_record(database, tx, BUDGETS, &budget_key)?.ok_or_else(refused)?
    else {
        return Err(refused());
    };
    let mut ledger = MapLedger::load(owner, task, &run, &budget, hash).ok_or_else(refused)?;
    let prefix = format!("{budget_key}-");
    discovery_publication::read_journal(database, tx, &prefix, |row| ledger.observe(&prefix, row))?;
    if !settling {
        let request = survey::admission(task, &run).ok_or_else(refused)?;
        let inputs = birth::inputs(
            &request.seed_arxiv_ids,
            &discovery_birth::papers(database, tx, &request)?,
        )
        .ok_or_else(refused)?;
        if inputs != run["checkpoint"][PLAN]["inputs"] {
            return Err(refused());
        }
    }
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis(),
    )
    .map_err(io::Error::other)?;
    let (state, write) = ledger
        .transition(command.transition, now)
        .ok_or_else(refused)?;
    let Some(write) = write else {
        return serde_json::to_vec(&json!({"version":version,"changed":false}))
            .map_err(io::Error::other);
    };
    let index_key = birth::index_key(owner, task, &run).ok_or_else(refused)?;
    let (index, index_version) =
        research_action_record(database, tx, INDEX, &index_key)?.ok_or_else(refused)?;
    if index != birth::index(&run) {
        return Err(refused());
    }
    survey::record_progress(&mut run, task, phase, settling, updated_at);
    phase.write_state(&mut run, state).ok_or_else(refused)?;
    discovery_birth::put(
        database,
        tx,
        JOURNAL,
        &write.key(&prefix),
        &write.value,
        0,
        updated_at,
    )?;
    discovery_birth::put(database, tx, RUNS, &key, &run, version, updated_at)?;
    discovery_birth::put(
        database,
        tx,
        INDEX,
        &index_key,
        &birth::index(&run),
        index_version,
        updated_at,
    )?;
    serde_json::to_vec(
        &json!({"version":version+1,"changed":true,"attempt_ordinal":phase.ordinal()}),
    )
    .map_err(io::Error::other)
}
