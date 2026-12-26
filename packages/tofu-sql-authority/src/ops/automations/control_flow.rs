//! Bind deterministic orchestration admission to the held automation lease.
use serde_json::json;
use sha2::{Digest, Sha256};
use tofu_contracts::automation_flow::{Admission, Identity};

use crate::codec::load;
use crate::error::{fail, OpResult};
use crate::params;
use crate::payload::Payload;
use crate::session::Session;

pub(crate) fn authorize(
    session: &Session<'_>,
    admission: &Admission,
    user: i64,
    tenant: &str,
    payload: &Payload,
) -> OpResult<Identity> {
    let job = format!("automation-run:{:x}", Sha256::digest(admission.run_key.as_bytes()));
    session.lock_key("automation_run", &admission.run_key)?;
    let Some(parent) = super::runs::record(session, "run", &admission.run_key)? else {
        return fail("database_conflict", "Automation flow parent run is missing");
    };
    let run = &parent["value"];
    let Some(row) = session.fetch_one_for_update(
        "SELECT task_kind, payload_json FROM storage_worker_jobs WHERE task_id=? AND user_id=? AND tenant_id=?",
        &params![&job, user, tenant],
    )?
    else {
        return fail("database_conflict", "Automation flow parent job is missing");
    };
    let job_payload = load(row.get("payload_json"))?;
    let clock = session.worker_lease_authority()?;
    let proof = super::py::worker_job_claim_state(
        session,
        &json!(job),
        &json!(admission.claim.worker_id),
        &json!(admission.claim.fencing_token),
        &json!(clock.utc_now_ms),
    )?;
    if row.text("task_kind") != "automation-run"
        || run["jobId"] != job
        || job_payload["runId"] != run["id"]
        || proof["ok"] != true
        || proof["cancelSequence"] != 0
    {
        return fail("database_conflict", "Automation flow claim changed");
    }
    match admission.authorize(run, user as u64, tenant, clock.lease_now_ms as u64, payload, |bytes| {
        format!("{:x}", Sha256::digest(bytes))
    }) {
        Some(identity) => Ok(identity),
        None => fail("database_conflict", "Automation flow authorization changed"),
    }
}
