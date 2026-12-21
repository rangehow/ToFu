//! Unified durable `worker_job.defer` builder & executor.
//!
//! Enforces TofuDB's 24-hour single-step clock-skew ceiling
//! (`MAX_WORKER_JOB_DEFER_STEP_MS = 86_400_000`) and consistent lease-fence
//! payload construction across supply-recovery defers (`execute_job.rs`),
//! integration retry defers (`integration.rs`), and automation clock/wait
//! defers (`automation.rs`, `automation/clock.rs`).

use super::*;
use tofu_storage_client::StorageError;

/// Protocol ceiling matching TofuDB's `MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS`
/// (24h) for a single `worker_job.defer` step.
pub(super) const MAX_WORKER_JOB_DEFER_STEP_MS: u64 = 86_400_000;

/// Clamp `requested_available_at_ms` so it never exceeds `now_ms + 24h`.
pub(super) fn clamp_defer_available_at_ms(now_ms: u64, requested_available_at_ms: u64) -> u64 {
    requested_available_at_ms.min(now_ms.saturating_add(MAX_WORKER_JOB_DEFER_STEP_MS))
}

/// Assemble the canonical `worker_job.defer` command arguments with lease
/// fencing and replay/cancel/wake cursors. When `clamp_24h_step` is true,
/// clamps `available_at_ms` to TofuDB's 24-hour single-step protocol bound.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_worker_job_defer_args(
    task_id: &str,
    claim: &WorkerClaim,
    job: &Value,
    now_ms: u64,
    available_at_ms: u64,
    clamp_24h_step: bool,
    replay_cursor_override: Option<Value>,
    extra_fields: &[(&str, Value)],
) -> Value {
    let mut map = Map::new();
    map.insert("task_id".into(), json!(task_id));
    map.insert("worker_id".into(), json!(claim.worker_id));
    map.insert("fencing_token".into(), json!(claim.fencing_token));
    map.insert("now_ms".into(), json!(now_ms));
    let effective_available_at_ms = if clamp_24h_step {
        clamp_defer_available_at_ms(now_ms, available_at_ms)
    } else {
        available_at_ms
    };
    map.insert("available_at_ms".into(), json!(effective_available_at_ms));
    map.insert(
        "replay_cursor".into(),
        replay_cursor_override.unwrap_or_else(|| job["replayCursor"].clone()),
    );
    map.insert(
        "observed_cancel_sequence".into(),
        job["cancelSequence"].clone(),
    );
    map.insert("observed_wake_sequence".into(), job["wakeSequence"].clone());
    for (k, v) in extra_fields {
        map.insert((*k).to_owned(), v.clone());
    }
    Value::Object(map)
}

/// Submit a protocol-bounded `worker_job.defer` command to storage.v2 (clamping
/// `available_at_ms` to at most `now_ms + 24h`).
#[allow(clippy::too_many_arguments)]
pub(super) fn defer_worker_job_bounded(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    job: &Value,
    now_ms: u64,
    available_at_ms: u64,
    command_id: Option<&str>,
    replay_cursor_override: Option<Value>,
    extra_fields: &[(&str, Value)],
) -> Result<Value, StorageError> {
    let args = build_worker_job_defer_args(
        task_id,
        claim,
        job,
        now_ms,
        available_at_ms,
        true,
        replay_cursor_override,
        extra_fields,
    );
    client.command("worker_job.defer", args.as_object(), command_id, None)
}

/// Submit an `automation_clock: true` `worker_job.defer` command preserving
/// exact long-horizon cron schedules (weekly/monthly) without 24h clamping.
#[allow(clippy::too_many_arguments)]
pub(super) fn defer_automation_clock_job(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    job: &Value,
    now_ms: u64,
    available_at_ms: u64,
    next_cursor: u64,
) -> Result<Value, StorageError> {
    let args = build_worker_job_defer_args(
        task_id,
        claim,
        job,
        now_ms,
        available_at_ms,
        false,
        Some(json!(next_cursor)),
        &[("automation_clock", json!(true))],
    );
    client.command("worker_job.defer", args.as_object(), None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defer_args_enforce_24h_protocol_ceiling_and_preserve_cursors() {
        let claim = WorkerClaim {
            worker_id: "w-1".into(),
            fencing_token: 4,
        };
        let job = json!({
            "replayCursor": 9,
            "cancelSequence": 2,
            "wakeSequence": 7,
        });
        let now = 1_700_000_000_000u64;
        let far_future = now + 5 * MAX_WORKER_JOB_DEFER_STEP_MS;
        let args = build_worker_job_defer_args(
            "task-42",
            &claim,
            &job,
            now,
            far_future,
            true,
            Some(json!(11)),
            &[("automation_clock", json!(true))],
        );
        assert_eq!(args["task_id"], "task-42");
        assert_eq!(args["worker_id"], "w-1");
        assert_eq!(args["fencing_token"], 4);
        assert_eq!(
            args["available_at_ms"],
            now + MAX_WORKER_JOB_DEFER_STEP_MS
        );
        assert_eq!(args["replay_cursor"], 11);
        assert_eq!(args["observed_cancel_sequence"], 2);
        assert_eq!(args["observed_wake_sequence"], 7);
        assert_eq!(args["automation_clock"], true);
    }
}
