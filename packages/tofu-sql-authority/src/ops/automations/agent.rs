//! Fence the staged Agent Attempt against the run authorizing its queue entry.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::automation_agent::{AgentBudget, AttemptBinding, QueueClaim, ATTEMPT_FIELD, BUDGET_FIELD};

use crate::codec::load;
use crate::error::{fail, OpResult, StorageError};
use crate::params;
use crate::session::{Session, SqlValue};

pub(crate) fn authorize_queue(
    session: &Session<'_>,
    user_id: i64,
    turn: (&str, &str, &str),
    config: &Value,
    principal: &Value,
    claim: Option<&QueueClaim>,
) -> OpResult<()> {
    let stored = config.get(ATTEMPT_FIELD);
    let (Some(binding), Some(claim)) = (stored, claim) else {
        return if stored.is_none() && claim.is_none() {
            Ok(())
        } else {
            fail("database_conflict", "Automation Attempt requires its own worker claim")
        };
    };
    let binding: AttemptBinding = serde_json::from_value(binding.clone())
        .map_err(|_| StorageError::new("database_protocol_error", "Invalid automation Attempt binding"))?;
    let ids = binding.attempt_ids(|bytes| format!("{:x}", Sha256::digest(bytes)));
    session.lock_key("automation_run", &binding.run_key)?;
    let Some(parent) = super::runs::record(session, "run", &binding.run_key)? else {
        return fail("database_conflict", "Automation parent run is missing");
    };
    let run = &parent["value"];
    let budget: AgentBudget = serde_json::from_value(config[BUDGET_FIELD].clone())
        .map_err(|_| StorageError::new("database_protocol_error", "Invalid automation Agent budget"))?;
    let job = format!("automation-run:{:x}", Sha256::digest(binding.run_key.as_bytes()));
    let tenant = principal["tenant_id"].as_str().unwrap_or_default();
    let Some(row) = session.fetch_one_for_update(
        "SELECT task_kind, payload_json FROM storage_worker_jobs WHERE task_id=? AND user_id=? AND tenant_id=?",
        &params![&job, user_id, tenant],
    )?
    else {
        return fail("database_conflict", "Automation parent job is missing");
    };
    let payload = load(row.get("payload_json"))?;
    let clock = session.worker_lease_authority()?;
    let proof = super::py::worker_job_claim_state(
        session,
        &json!(job),
        &json!(claim.worker_id),
        &json!(claim.fencing_token),
        &json!(clock.utc_now_ms),
    )?;
    if (binding.conversation_id.as_str(), ids.output_turn.as_str(), ids.attempt.as_str()) != turn
        || !matches!(row.get("task_kind"), SqlValue::Text(value) if value == "automation-run")
        || payload["runId"] != run["id"]
        || run["jobId"] != job
        || proof["ok"] != true
        || proof["cancelSequence"] != 0
        || !budget.admitted_by(run)
        || !binding.authorizes(run, principal, clock.lease_now_ms as u64, claim, |bytes| {
            format!("{:x}", Sha256::digest(bytes))
        })
    {
        return fail("database_conflict", "Automation Agent authorization changed");
    }
    Ok(())
}
