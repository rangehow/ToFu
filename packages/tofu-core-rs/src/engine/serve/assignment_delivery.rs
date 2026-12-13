//! Complete the authorized checkpoint's working-tree delivery under its lease.

use super::*;
use tofu_contracts::assignment_publication::{
    AssignmentPublication, DeliveryMode, Progress, WorktreeReceipt, PROGRESS_FIELD,
    WORKSPACE_PUBLICATION_FIELD,
};
use tofu_contracts::integration_execution::IntegrationLease;
use tofu_project::dispatch_core::scope_relative_allowed;
use tofu_project::git_landing_engine::publication::{deliver_assignment_delta, AssignmentDelta};
use tofu_project::git_lanes_engine::{integration_project_root, managed_references};

pub(super) fn execute(ctx: &ServeContext, job: &Value, id: &str, claim: &WorkerClaim) {
    let Ok(execution) = serde_json::from_value::<AssignmentPublication>(job["payload"].clone())
    else {
        finish_worker_job(
            &ctx.client,
            id,
            claim,
            "failed",
            json!({"code":"file_publication_job_invalid"}),
        );
        return;
    };
    if !execution.valid(ctx.owner_user_id)
        || execution.job_id != id
        || execution.durable_key(|bytes| format!("{:x}", Sha256::digest(bytes))) != id
        || job["userId"] != execution.owner
        || job["tenantId"] != ""
        || job["idempotencyKey"] != id
    {
        finish_worker_job(
            &ctx.client,
            id,
            claim,
            "failed",
            json!({"code":"file_publication_job_invalid"}),
        );
        return;
    }
    let cancel = CancelToken::new();
    let _heartbeat = HeartbeatGuard::start_with_shutdown(
        Arc::clone(&ctx.client),
        id.to_owned(),
        claim.clone(),
        cancel.clone(),
        Some(Arc::clone(&ctx.shutdown)),
    );
    let result = execute_effect(ctx, &execution, claim, &cancel);
    let Ok(status) = result else {
        eprintln!(
            "tofu-engine serve: assignment publication {id}: {}",
            result.unwrap_err()
        );
        integration::defer_claimed_effect(ctx, job, claim);
        return;
    };
    let status = match verify_worker_claim_state(&ctx.client, id, claim, now_unix_ms()) {
        Ok(proof) if worker_cancellation_requested(&proof) => "cancelled",
        Ok(proof) if proof["ok"] == true => status,
        _ => {
            integration::defer_claimed_effect(ctx, job, claim);
            return;
        }
    };
    if finish_worker_job(&ctx.client, id, claim, status, json!({})).is_none() {
        integration::defer_claimed_effect(ctx, job, claim);
    }
}

fn execute_effect(
    ctx: &ServeContext,
    execution: &AssignmentPublication,
    claim: &WorkerClaim,
    cancel: &CancelToken,
) -> Result<&'static str, String> {
    let advance = |action: &str, receipt: Option<WorktreeReceipt>| {
        let payload = json!({
            "user_id":execution.owner, "now":now_unix_ms() as f64 / 1000.0,
            (PROGRESS_FIELD):Progress {
                lease:IntegrationLease {job_id:execution.job_id.clone(),
                    worker_id:claim.worker_id.clone(),token:claim.fencing_token},
                receipt,
            }
        });
        let command = format!(
            "assignment-publication-{action}:{}:{}",
            execution.job_id, claim.fencing_token
        );
        ctx.client
            .command(
                "integration.workspace.claim_next",
                payload.as_object(),
                Some(&command),
                None,
            )
            .map_err(|error| error.message)
    };
    let workspace = advance("begin", None)?;
    if !execution.matches_workspace(&workspace) {
        return Err("The worker received a different file publication workspace".into());
    }
    match workspace["origin"][WORKSPACE_PUBLICATION_FIELD]["phase"].as_str() {
        Some("delivered") => return Ok("succeeded"),
        Some("cancelled") => return Ok("cancelled"),
        Some("applying") => {}
        _ => return Err("The authorized file publication did not enter applying".into()),
    }
    if cancel
        .reason()
        .as_deref()
        // A planned restart stamps `planned_restart`, not `server_shutdown`: both
        // are the same stop, and neither may start a Git effect under a dying lease.
        .is_some_and(|reason| {
            reason == "server_shutdown"
                || reason == crate::engine::abort::PLANNED_RESTART
                || reason == "worker_lease_lost"
        })
        || ctx.shutdown.load(Ordering::SeqCst)
    {
        return Err("The resident cannot start the Git effect under this lease".into());
    }
    let root = Path::new(&execution.project_path);
    if integration_project_root(root).map_err(|error| error.to_string())? != root {
        return Err("The canonical project path changed".into());
    }
    let prefixes: Vec<_> = execution
        .write_paths
        .iter()
        .map(|path| json!(path))
        .collect();
    let reference = execution
        .job_id
        .split_once(':')
        .ok_or("Invalid file publication identity")?
        .1;
    let references = managed_references(root);
    let git = deliver_assignment_delta(
        root,
        AssignmentDelta {
            base: &execution.base_sha,
            checkpoint: &execution.checkpoint_sha,
            delivery_id: reference,
            workspace: &workspace,
        },
        |path| {
            scope_relative_allowed(&json!(path), &prefixes, false)
                && references.as_ref().is_ok_and(|references| {
                    references.as_ref().is_none_or(|shared| {
                        shared.verify_root().is_ok() && !shared.overlaps_mutation(Path::new(path))
                    })
                })
        },
        &HashMap::new(),
    )
    .map_err(|error| error.to_string())?;
    if git["status"] != "delivered" {
        return Err(git
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("The worktree delivery is held")
            .into());
    }
    let string = |key: &str| {
        git[key]
            .as_str()
            .map(str::to_owned)
            .ok_or("Incomplete Git delivery receipt")
    };
    let receipt = WorktreeReceipt {
        commit: string("commit")?,
        head: string("previous_head")?,
        checkpoint: string("source")?,
        mode: serde_json::from_value::<DeliveryMode>(git["mode"].clone())
            .map_err(|_| "Incomplete Git delivery receipt")?,
    };
    let saved = advance("commit", Some(receipt))?;
    if saved["origin"][WORKSPACE_PUBLICATION_FIELD]["phase"] != "delivered" {
        return Err("Storage did not acknowledge the applied worktree delivery".into());
    }
    Ok("succeeded")
}
