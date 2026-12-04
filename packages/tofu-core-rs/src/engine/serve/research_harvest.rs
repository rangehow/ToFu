//! Claim the durable cached discovery harvest and persist its authority receipt.

use super::*;
use tofu_contracts::research_discovery::RUNS;
use tofu_contracts::research_discovery_birth::{self as birth, HARVEST_PROTOCOL};

pub(super) fn execute(ctx: &ServeContext, job: &Value, job_id: &str, claim: &WorkerClaim) {
    let outcome = run(ctx, job, job_id, claim);
    let (status, error) = match outcome {
        Ok(true) => ("succeeded", json!({})),
        Ok(false) => ("failed", json!({"code":"research_harvest_sources_changed"})),
        Err(code) => ("failed", json!({"code":code})),
    };
    finish_worker_job(&ctx.client, job_id, claim, status, error);
}

fn run(ctx: &ServeContext, job: &Value, job_id: &str, claim: &WorkerClaim) -> Result<bool, String> {
    let owner = ctx.owner_user_id;
    let task = job["payload"]["researchTaskId"]
        .as_str()
        .ok_or("research_harvest_invalid_job")?;
    if job["userId"] != owner || birth::job_id(owner, task) != job_id {
        return Err("research_harvest_invalid_job".into());
    }
    if !verify_worker_claim_state(&ctx.client, job_id, claim, now_unix_ms())
        .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
    {
        return Err("research_harvest_lost_claim".into());
    }
    let payload = json!({"namespace":RUNS,"key":format!("{owner}:{task}"),"user_id":owner,
        "expected_version":HARVEST_PROTOCOL,"worker_claim":claim.to_json()});
    let command = format!("research-harvest-commit:{job_id}:{}", claim.fencing_token);
    let receipt = ctx
        .client
        .command("record.put", payload.as_object(), Some(&command), None)
        .map_err(|failure| failure.code)?;
    receipt["harvested"]
        .as_bool()
        .ok_or_else(|| "research_harvest_unacknowledged".into())
}
