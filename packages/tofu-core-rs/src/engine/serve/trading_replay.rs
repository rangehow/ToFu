//! Resident supervision of the optional native scripted replay executable.
//! Worker job leases stay with the resident and checkpoints with the trading plugin.

use std::process::{Child, Command, Stdio};

use tofu_runtime_ops::serverctl::common::is_executable_file;
use tofu_storage_client::trading_replay_job::{self as replay_job, WorkerOutcome};

use super::*;
use crate::engine::tools::command::{scrubbed_child_environment, COMMAND_POLL_MS};

pub(super) struct Runner {
    executable: PathBuf,
    storage_config: PathBuf,
}

impl Runner {
    pub(super) fn discover(storage_config: &Path) -> Option<Self> {
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|program| program.parent().map(|dir| dir.join("tofu-trading")));
        let executable = sibling
            .into_iter()
            .chain(
                std::env::var_os("PATH")
                    .iter()
                    .flat_map(std::env::split_paths)
                    .map(|directory| directory.join("tofu-trading")),
            )
            .filter_map(|path| path.canonicalize().ok())
            .find(|path| is_executable_file(path) && compatible(path))?;
        Some(Self {
            executable,
            storage_config: storage_config.to_owned(),
        })
    }

    fn launch(
        &self,
        ctx: &ServeContext,
        task: &str,
        claim: &WorkerClaim,
    ) -> std::io::Result<Child> {
        Command::new(&self.executable)
            .arg(replay_job::worker_command())
            .arg(&self.storage_config)
            .arg(task)
            .arg(&claim.worker_id)
            .arg(claim.fencing_token.to_string())
            .arg(replay_job::authority_witness(&ctx.client))
            .env_clear()
            .envs(scrubbed_child_environment())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }
}

fn compatible(path: &Path) -> bool {
    Command::new(path)
        .arg(replay_job::probe_command())
        .env_clear()
        .envs(scrubbed_child_environment())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|result| {
            result.status.success()
                && std::str::from_utf8(&result.stdout)
                    .is_ok_and(|version| version.trim() == replay_job::protocol_version())
        })
}

pub(super) fn execute(ctx: &ServeContext, job: &Value, task: &str, claim: &WorkerClaim) {
    let tenant = ctx
        .client
        .tenant_id()
        .map(|tenant| tenant.to_string())
        .unwrap_or_default();
    if replay_job::owned_payload(job, ctx.owner_user_id, &tenant, task).is_none() {
        finish_worker_job(
            &ctx.client,
            task,
            claim,
            "failed",
            json!({"code":"trading_replay_job_invalid"}),
        );
        return;
    }
    let Some(runner) = &ctx.trading_replay else {
        integration::defer_claimed_effect(ctx, job, claim);
        return;
    };
    let cancel = CancelToken::new();
    let _heartbeat = HeartbeatGuard::start_with_shutdown(
        Arc::clone(&ctx.client),
        task.to_owned(),
        claim.clone(),
        cancel.clone(),
        Some(Arc::clone(&ctx.shutdown)),
    );
    let Ok(mut child) = runner.launch(ctx, task, claim) else {
        finish_worker_job(
            &ctx.client,
            task,
            claim,
            "failed",
            json!({"code":"trading_replay_worker_unavailable"}),
        );
        return;
    };
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().and_then(WorkerOutcome::from_exit_code),
            Ok(None)
                if !ctx.shutdown.load(Ordering::SeqCst)
                    && cancel.reason().as_deref() != Some("worker_lease_lost") =>
            {
                // A user cancellation is settled by the child through its live
                // claim and the replay checkpoint. Shutdown and lease loss reap it.
                thread::sleep(Duration::from_millis(COMMAND_POLL_MS));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break Some(WorkerOutcome::Retry);
            }
        }
    };
    match outcome {
        Some(WorkerOutcome::Completed) => {
            finish_worker_job(&ctx.client, task, claim, "succeeded", json!({}));
        }
        Some(WorkerOutcome::Cancelled) => {
            finish_worker_job(&ctx.client, task, claim, "cancelled", json!({}));
        }
        Some(WorkerOutcome::Invalid) => {
            finish_worker_job(
                &ctx.client,
                task,
                claim,
                "failed",
                json!({"code":"trading_replay_scenario_invalid"}),
            );
        }
        Some(WorkerOutcome::Retry) | None => integration::defer_claimed_effect(ctx, job, claim),
    }
}
