//! Resident supervision of the optional native scripted replay executable.
//! Worker job leases stay with the resident and checkpoints with the trading plugin.

use std::process::{Child, Command, Stdio};

use tofu_runtime_ops::serverctl::common::is_executable_file;
use tofu_storage_client::trading_replay_job::{self as replay_job, WorkerOutcome};

use super::*;
use crate::engine::tools::command::{scrubbed_child_environment, COMMAND_POLL_MS, REAP_GRACE_MS};
use crate::engine::tools::command_background::{
    read_pipe_bounded_and_drain, wait_child_for_reap_grace, JoinableTask, PIPE_CAPTURE_MAX_BYTES,
};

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

/// Run `cmd` with `Stdio::null()` stdin, a wall-clock `timeout`, and concurrent
/// stdout/stderr draining capped at `max_stream_bytes` per stream via the
/// engine's shared pipe-drain and reap helpers.
pub(super) fn run_bounded_command(
    cmd: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    context: &str,
) -> io::Result<std::process::Output> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout_task = child
        .stdout
        .take()
        .map(|out| JoinableTask::spawn(move || read_pipe_bounded_and_drain(out, max_stream_bytes)));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| JoinableTask::spawn(move || read_pipe_bounded_and_drain(err, max_stream_bytes)));
    let poll = Duration::from_millis(COMMAND_POLL_MS);
    let reap_grace = Duration::from_millis(REAP_GRACE_MS);
    let status_res = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = wait_child_for_reap_grace(&mut child, context);
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{context} timed out"),
                    ));
                }
                thread::sleep(remaining.min(poll));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = wait_child_for_reap_grace(&mut child, context);
                break Err(err);
            }
        }
    };
    let join_deadline = Instant::now() + reap_grace;
    match status_res {
        Ok(status) => {
            let stdout = stdout_task
                .and_then(|task| task.join_until(join_deadline, context, "stdout"))
                .unwrap_or_default();
            let stderr = stderr_task
                .and_then(|task| task.join_until(join_deadline, context, "stderr"))
                .unwrap_or_default();
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(err) => {
            if let Some(task) = stdout_task {
                let _ = task.join_until(join_deadline, context, "stdout");
            }
            if let Some(task) = stderr_task {
                let _ = task.join_until(join_deadline, context, "stderr");
            }
            Err(err)
        }
    }
}

fn compatible(path: &Path) -> bool {
    compatible_with_timeout(
        path,
        crate::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT,
    )
}

fn compatible_with_timeout(path: &Path, timeout: Duration) -> bool {
    let mut cmd = Command::new(path);
    cmd.arg(replay_job::probe_command())
        .env_clear()
        .envs(scrubbed_child_environment());
    run_bounded_command(
        &mut cmd,
        timeout,
        PIPE_CAPTURE_MAX_BYTES,
        "trading_replay::probe",
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        let script = dir.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                script.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        script
    }

    #[cfg(unix)]
    #[test]
    fn compatible_probe_times_out_hanging_stub_and_accepts_matching_version() {
        let dir = tempfile::tempdir().unwrap();
        let ok_stub = write_stub(
            dir.path(),
            "ok-trading.sh",
            &format!("printf '%s\\n' '{}'", replay_job::protocol_version()),
        );
        assert!(compatible_with_timeout(&ok_stub, Duration::from_secs(5)));

        let pid_file = dir.path().join("hang.pid");
        let hang_stub = write_stub(
            dir.path(),
            "hang-trading.sh",
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let _ = tx.send(compatible_with_timeout(
                &hang_stub,
                Duration::from_millis(150),
            ));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            if let Ok(pid) = fs::read_to_string(&pid_file) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).status();
            }
            let _ = handle.join();
            panic!("compatible_with_timeout did not time out hanging stub promptly");
        }
        let _ = handle.join();
        assert!(!outcome.unwrap());

        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            "dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\\0' 'a'; dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\\0' 'b' >&2",
        ]);
        let out = run_bounded_command(&mut chatty, Duration::from_secs(5), 512, "test_chatty")
            .expect("chatty child must drain without deadlocking");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 512);
        assert_eq!(out.stderr.len(), 512);
    }
}
