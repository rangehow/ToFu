//! Behavioural proof of drain-before-restart, through the real drain.
//!
//! Scenario: a planned restart (the manager relaunches the server to serve a
//! new source revision) while an attempt is in flight. The assertions are on
//! the attempt's recorded settlement reason, not on a log line, and the second
//! test pins what the shutdown path did before this change (an opaque
//! `server_shutdown` stamp with no wait and no count) so the difference is
//! visible in code rather than claimed in prose.

use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tofu_core_rs::engine::abort::{post_loop_stop, stop_verdict, PLANNED_RESTART};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::resident::{ActiveTurnRegistration, ActiveTurnRegistry};
use tofu_core_rs::engine::restart_drain::{drain_for_planned_restart, DrainBudget};

fn registration(task: &str, cancel: &CancelToken) -> ActiveTurnRegistration {
    ActiveTurnRegistration {
        owner_user_id: 42,
        task_id: task.to_owned(),
        conversation_id: "conv-1".to_owned(),
        turn_id: format!("turn-{task}"),
        attempt_id: format!("attempt-{task}"),
        status: "running".to_owned(),
        cancel: cancel.clone(),
        pid: None,
    }
}

/// The coordinator-visible settlement record of a stopped attempt, derived by
/// the same two calls the finalizer uses.
fn settlement_record(reason: &str) -> Value {
    let verdict = stop_verdict(reason);
    let stop = post_loop_stop(reason, "tool_calls", "");
    json!({
        "reason": reason,
        "status": verdict.status.as_str(),
        "cause": verdict.cause,
        "evidence": verdict.evidence,
        "finishReason": stop.finish_reason,
    })
}

/// A real in-flight attempt: admitted, honours its CancelToken, unregisters
/// only after the token fires (exactly how a Turn's guard unwinds).
fn spawn_running_attempt(
    registry: &std::sync::Arc<ActiveTurnRegistry>,
    task: &str,
) -> (CancelToken, std::thread::JoinHandle<Option<String>>) {
    let cancel = CancelToken::new();
    let guard = registry.register(registration(task, &cancel)).unwrap();
    let token = cancel.clone();
    let handle = std::thread::spawn(move || {
        for _ in 0..600 {
            if token.is_cancelled() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let reason = token.reason();
        std::thread::sleep(Duration::from_millis(20));
        drop(guard);
        reason
    });
    (cancel, handle)
}

/// (a) the restart completes inside its timeout budget, (b) the in-flight
/// attempt's settlement reason names the planned restart, (c) no attempt is
/// left running or unknown afterwards.
#[test]
fn a_planned_restart_names_itself_in_the_settlement_of_an_in_flight_attempt() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-in-flight");
    assert_eq!(registry.active_count(), 1);

    let budget = DrainBudget::with_max_wait_s(0.2)
        .with_poll_s(0.01)
        .with_settle_grace_s(1.0);
    let started = Instant::now();
    let report = drain_for_planned_restart(&registry, budget);
    let elapsed = started.elapsed();

    // (a) bounded: a restart never hangs on the drain.
    assert!(
        elapsed <= budget.total() + Duration::from_millis(500),
        "drain took {elapsed:?} against budget {:?}",
        budget.total()
    );

    // (b) the settlement names the planned restart.
    let settled_reason = attempt.join().unwrap();
    assert_eq!(settled_reason.as_deref(), Some(PLANNED_RESTART));
    assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
    let settlement = settlement_record(&settled_reason.unwrap());
    assert_eq!(settlement["reason"], json!("planned_restart"));
    assert_eq!(settlement["cause"], json!("server_restart"));
    assert_eq!(settlement["evidence"], json!("system_recovery"));
    assert_eq!(settlement["status"], json!("interrupted"));
    assert_eq!(settlement["finishReason"], json!("aborted"));

    // (c) nothing is left running or unknown, and the forced loss is counted.
    assert_eq!(registry.active_count(), 0);
    assert_eq!(report.still_running, 0, "{report:?}");
    assert_eq!(report.running_at_start, 1, "{report:?}");
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert!(report.quiesced, "{report:?}");
    assert!(report.timed_out, "{report:?}");

    // The restart record a successor reads names the plan, not `crash`.
    let durable = registry.last_drain_report().expect("drain recorded");
    assert_eq!(durable["verdict"], json!("planned"));
    assert_eq!(durable["cause"], json!("planned_restart"));
    assert_eq!(durable["forceSettled"], json!(1));
    assert_eq!(durable["stillRunning"], json!(0));
}

/// The shutdown step this change replaced: no quiesce, no wait, no count, one
/// opaque stamp. Pinned here so the difference is executable, not asserted.
#[test]
fn the_previous_shutdown_step_settled_in_flight_attempts_opaquely() {
    let registry = ActiveTurnRegistry::new();
    let (_cancel, attempt) = spawn_running_attempt(&registry, "task-in-flight");
    assert_eq!(registry.active_count(), 1);

    // Exactly what `serve` did on a restart before the drain existed.
    let started = Instant::now();
    let cancelled = registry.cancel_all("server_shutdown");
    let elapsed = started.elapsed();

    let legacy_reason = attempt.join().unwrap().unwrap();
    assert_eq!(cancelled, 1);
    assert_eq!(legacy_reason, "server_shutdown");
    assert!(
        elapsed < Duration::from_millis(120),
        "the old path waited for nothing: {elapsed:?}"
    );
    // The old settlement did not name the planned restart, and nothing counted
    // or bounded the work the restart destroyed.
    assert_ne!(legacy_reason, PLANNED_RESTART);
    let legacy = settlement_record(&legacy_reason);
    assert_eq!(legacy["reason"], json!("server_shutdown"));
    assert_ne!(legacy["reason"], json!("planned_restart"));
    assert!(registry.last_drain_report().is_none());
    // The reason the drain stamps is registered in the one abort table, so it
    // settles as a resumable restart rather than as a person's Stop.
    assert!(!tofu_core_rs::engine::abort::abort_cause(PLANNED_RESTART).unregistered);
}
