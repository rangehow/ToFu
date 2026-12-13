//! Resident execution of approved checkpoints. Storage owns the lease and
//! intent, while tofu-project owns the scoped Git changes and verification.

use super::*;
use crate::engine::tools::command::verify_project_integration_gate;
use crate::engine::tools::project_checkers::ProjectCheckers;
use tofu_contracts::integration_execution::{
    CandidateIntent, IntegrationAdvance, IntegrationExecution, IntegrationLease,
    IntegrationProgress, ADVANCE_OPERATION, EXECUTION_FIELD, JOB_CONTRACT,
};
use tofu_project::error::ProjectError;
use tofu_project::git_lanes_engine::{
    integration_project_root, CandidatePreparation, CandidateTransaction,
};
use tofu_project::workspace_meta::da_gate_record;

pub(super) fn execute(ctx: &ServeContext, job: &Value, id: &str, claim: &WorkerClaim) {
    let execution: IntegrationExecution =
        match serde_json::from_value::<IntegrationExecution>(job["payload"].clone()) {
            Ok(execution)
                if execution.contract == JOB_CONTRACT
                    && execution.owner == ctx.owner_user_id
                    && execution.job_id == id
                    && job["idempotencyKey"] == id
                    && job["userId"] == execution.owner
                    && job["tenantId"] == "" =>
            {
                execution
            }
            _ => {
                finish_worker_job(
                    &ctx.client,
                    id,
                    claim,
                    "failed",
                    json!({"code":"integration_job_invalid"}),
                );
                return;
            }
        };
    let cancel = CancelToken::new();
    let _heartbeat = HeartbeatGuard::start_with_shutdown(
        Arc::clone(&ctx.client),
        id.to_owned(),
        claim.clone(),
        cancel.clone(),
        Some(Arc::clone(&ctx.shutdown)),
    );
    let worker = IntegrationWorker {
        ctx,
        claim,
        execution,
        cancel,
        now: now_unix_ms() as f64 / 1000.0,
    };
    match worker.run() {
        Ok(status) => worker.finish(job, status),
        Err(error) => {
            eprintln!("tofu-engine serve: project integration {id}: {error}");
            defer_claimed_effect(ctx, job, claim);
        }
    }
}

struct IntegrationWorker<'a> {
    ctx: &'a ServeContext,
    claim: &'a WorkerClaim,
    execution: IntegrationExecution,
    cancel: CancelToken,
    now: f64,
}

impl IntegrationWorker<'_> {
    fn advance(&self, phase: &str, progress: IntegrationProgress) -> Result<Value, String> {
        let job_id = &self.execution.job_id;
        let advance = IntegrationAdvance {
            lease: IntegrationLease {
                job_id: job_id.clone(),
                worker_id: self.claim.worker_id.clone(),
                token: self.claim.fencing_token,
            },
            progress,
        };
        let payload =
            json!({"user_id":self.execution.owner,"now":self.now,"native_advance":advance});
        let command = format!("integration:{job_id}:{phase}:{}", self.claim.fencing_token);
        self.ctx
            .client
            .command(ADVANCE_OPERATION, payload.as_object(), Some(&command), None)
            .map_err(|error| error.message)
    }

    fn run(&self) -> Result<&'static str, String> {
        let row = self.advance("begin", IntegrationProgress::Begin)?;
        if row["superseded"] == true
            || matches!(row["state"].as_str(), Some("discarded" | "checkpointed"))
        {
            if let Ok(candidate) = self.candidate_read() {
                candidate
                    .release_unbound_intent(&self.execution.job_id)
                    .map_err(|error| error.to_string())?;
            }
            return Ok("cancelled");
        }
        if !self
            .execution
            .matches_workspace(&row, self.ctx.owner_user_id)
        {
            return Err("Integration workspace receipt does not match the job".into());
        }
        let stored = &row["origin"][EXECUTION_FIELD]["intent"];
        if row["state"] == "quarantined" {
            return Ok("failed");
        }
        let candidate = self.candidate_read();
        if row["state"] == "merged" {
            if let (Ok(candidate), Some(target)) = (candidate, row["candidate_sha"].as_str()) {
                if let Err(err) = candidate.release_intent(&self.execution.job_id, target) {
                    eprintln!(
                        "tofu-engine serve: failed releasing integration intent {} ({target}): {err}",
                        self.execution.job_id
                    );
                }
            }
            return Ok("succeeded");
        }
        if row["state"] != "integrating" {
            return Err("Integration workspace did not transition to integrating".into());
        }
        let mut candidate = match candidate {
            Ok(candidate) => candidate,
            Err(error) if !stored.is_null() || matches!(error, ProjectError::WorkspaceBusy(_)) => {
                return Err(error.to_string());
            }
            Err(_) => return self.quarantine("The registered project repository is unavailable"),
        };
        let intent = if stored.is_null() {
            loop {
                let claim = self.claim_state()?;
                if worker_cancellation_requested(&claim) {
                    self.quarantine("Integration was cancelled before candidate publication")?;
                    return Ok("cancelled");
                }
                if self.ctx.shutdown.load(Ordering::SeqCst) {
                    return Err("Resident is shutting down".into());
                }
                // Run merge-tree and slow verification gates outside the
                // repository lease; only shared ref linearization acquires it.
                let (intent, command) = match self.prepare(&candidate) {
                    Ok(prepared) => prepared,
                    Err(error)
                        if self.cancel.is_cancelled()
                            || self.ctx.shutdown.load(Ordering::SeqCst)
                            || matches!(&error, ProjectError::WorkspaceBusy(_)) =>
                    {
                        return Err(error.to_string());
                    }
                    Err(error) => return self.quarantine(&error.to_string()),
                };
                if self.ctx.shutdown.load(Ordering::SeqCst) {
                    return Err("Resident is shutting down".into());
                }
                let publisher = self
                    .candidate_for_publish()
                    .map_err(|error| error.to_string())?;
                if publisher.base != intent.base {
                    // Another publisher advanced refs/tofu/candidate while our
                    // private verification ran; release the lease and replay
                    // cleanly against the new base without stranding a stale
                    // prepared intent in storage.
                    drop(publisher);
                    candidate = self.candidate_read().map_err(|error| error.to_string())?;
                    continue;
                }
                if publisher
                    .gate_command()
                    .map_err(|error| error.to_string())?
                    != command
                {
                    return Err(ProjectError::workspace_busy(
                        "The integration gate changed during verification",
                    )
                    .to_string());
                }
                // Short critical section: pin intent, record durable prepare,
                // and CAS refs/tofu/candidate before releasing the lease.
                publisher
                    .pin_intent(&self.execution.job_id, &intent.target)
                    .map_err(|error| error.to_string())?;
                let prepared = self.advance(
                    "prepare",
                    IntegrationProgress::Prepared {
                        intent: intent.clone(),
                    },
                )?;
                if prepared["origin"][EXECUTION_FIELD]["intent"] != json!(intent) {
                    return Err("Storage did not acknowledge the exact integration intent".into());
                }
                publisher
                    .apply_intent(&self.execution.job_id, &intent)
                    .map_err(|error| error.to_string())?;
                drop(publisher);
                break intent;
            }
        } else {
            let intent: CandidateIntent = serde_json::from_value(stored.clone())
                .map_err(|_| "Stored integration intention is malformed".to_string())?;
            // Recovery path: finish publishing the already-durable intent
            // under the short repository lease without repeating verification.
            let publisher = self
                .candidate_for_publish()
                .map_err(|error| error.to_string())?;
            publisher
                .apply_intent(&self.execution.job_id, &intent)
                .map_err(|error| error.to_string())?;
            drop(publisher);
            intent
        };
        let done = self.advance(
            "merge",
            IntegrationProgress::Merged {
                target: intent.target.clone(),
            },
        )?;
        if done["state"] != "merged" || done["candidate_sha"] != intent.target {
            return Err("Storage did not acknowledge the published candidate".into());
        }
        if let Err(err) = candidate.release_intent(&self.execution.job_id, &intent.target) {
            eprintln!(
                "tofu-engine serve: failed releasing integration intent {} ({}): {err}",
                self.execution.job_id, intent.target
            );
        }
        Ok("succeeded")
    }

    fn verified_root(&self) -> Result<PathBuf, ProjectError> {
        let project = Path::new(&self.execution.project_path);
        let root = integration_project_root(project)?;
        if root != project {
            return Err(ProjectError::value("Registered project path changed"));
        }
        Ok(root)
    }

    fn candidate_read(&self) -> Result<CandidateTransaction, ProjectError> {
        let root = self.verified_root()?;
        CandidateTransaction::open_read(&root)
    }

    fn candidate_for_publish(&self) -> Result<CandidateTransaction, ProjectError> {
        let root = self.verified_root()?;
        CandidateTransaction::open_blocking(&root)
    }

    fn prepare(
        &self,
        candidate: &CandidateTransaction,
    ) -> Result<(CandidateIntent, Option<String>), ProjectError> {
        let (target, tree, paths, retained_paths) =
            match candidate.prepare(&self.execution.base_sha, &self.execution.checkpoint_sha)? {
                CandidatePreparation::Clean {
                    target,
                    tree,
                    paths,
                    retained_paths,
                } => (target, tree, paths, retained_paths),
                CandidatePreparation::Conflict { paths } => {
                    return Err(ProjectError::value(format!(
                        "Checkpoint conflicts with the candidate: {}",
                        paths.join(", ")
                    )));
                }
            };
        let command = candidate.gate_command()?;
        let registered = ProjectCheckers::load(
            &self.ctx.client,
            &self.execution.project_path,
            &self.execution.work_id,
            "integration",
        )?;
        verify_project_integration_gate(
            candidate,
            &candidate.base,
            &target,
            &paths,
            &retained_paths,
            command.as_deref(),
            Some(&registered),
            &self.cancel,
        )?;
        if candidate.gate_command()? != command {
            return Err(ProjectError::workspace_busy(
                "The integration gate changed during verification",
            ));
        }
        let mut acceptance = da_gate_record(
            &candidate.base,
            &target,
            &tree,
            command.as_deref().unwrap_or_default(),
            true,
            &json!(now_unix_ms()),
            "passed",
            if command.is_some() {
                "passed"
            } else {
                "not_run"
            },
        )?;
        acceptance["checkpointRevision"] = json!(self.execution.checkpoint_sha);
        Ok((
            CandidateIntent {
                base: candidate.base.clone(),
                target,
                tree,
                acceptance,
            },
            command,
        ))
    }

    fn quarantine(&self, reason: &str) -> Result<&'static str, String> {
        let reason = reason.chars().take(4000).collect();
        let row = self.advance("quarantine", IntegrationProgress::Quarantined { reason })?;
        if row["state"] != "quarantined" {
            return Err("Storage did not acknowledge integration quarantine".into());
        }
        Ok("failed")
    }

    fn claim_state(&self) -> Result<Value, String> {
        let value = verify_worker_claim_state(
            &self.ctx.client,
            &self.execution.job_id,
            self.claim,
            now_unix_ms(),
        )
        .map_err(|error| error.message)?;
        if value["ok"] != true {
            return Err("Integration worker lease ended".into());
        }
        Ok(value)
    }

    fn finish(&self, job: &Value, status: &str) {
        let id = &self.execution.job_id;
        let Ok(state) = self.claim_state() else {
            defer_claimed_effect(self.ctx, job, self.claim);
            return;
        };
        let status = if worker_cancellation_requested(&state) {
            "cancelled"
        } else {
            status
        };
        let error = if status == "failed" {
            json!({"code":"integration_quarantined"})
        } else {
            json!({})
        };
        if finish_worker_job(&self.ctx.client, id, self.claim, status, error).is_none() {
            defer_claimed_effect(self.ctx, job, self.claim);
        }
    }
}

pub(super) fn defer_claimed_effect(ctx: &ServeContext, job: &Value, claim: &WorkerClaim) {
    let Some(id) = job["taskId"].as_str() else {
        return;
    };
    // Back off exponentially by claim generation (bounded by the existing
    // `WORKER_LEASE_MS` contract constant) so repeated transient recovery
    // failures do not create a 1 Hz `worker_watch` wake storm across engine
    // and timer scheduler loops.
    let defer_shift = (claim.fencing_token.saturating_sub(1)).min(5) as u32;
    let defer_delay_ms = FAILURE_BACKOFF_MS
        .saturating_mul(1u64 << defer_shift)
        .min(WORKER_LEASE_MS);
    let mut retry_sleep_ms = FAILURE_BACKOFF_MS;
    loop {
        let now = now_unix_ms();
        let args = json!({
            "task_id":id,"worker_id":claim.worker_id,
            "fencing_token":claim.fencing_token,"now_ms":now,
            "available_at_ms":now.saturating_add(defer_delay_ms),
            "replay_cursor":job["replayCursor"],
            "observed_cancel_sequence":job["cancelSequence"],
            "observed_wake_sequence":job["wakeSequence"],
        });
        let command = format!("integration-defer:{}:{}:{now}", id, claim.fencing_token);
        match ctx
            .client
            .command("worker_job.defer", args.as_object(), Some(&command), None)
        {
            Ok(_) => break,
            Err(error) if error.retryable && !ctx.shutdown.load(Ordering::SeqCst) => {
                thread::sleep(Duration::from_millis(retry_sleep_ms));
                retry_sleep_ms = retry_sleep_ms.saturating_mul(2).min(WORKER_LEASE_MS);
            }
            Err(error) => {
                eprintln!(
                    "tofu-engine serve: could not defer integration {}: {}",
                    id, error.code
                );
                break;
            }
        }
    }
}
