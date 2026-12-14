use super::*;
use crate::engine::abort::{post_loop_stop, stop_verdict, TurnStatus};
use crate::engine::cancel::CancelToken;
use crate::engine::resident::ActiveTurnRegistration;
use crate::engine::stop_attribution::RestartIdentity;
use serde_json::json;
use std::time::Duration;

fn registration(task: &str, cancel: &CancelToken) -> ActiveTurnRegistration {
    ActiveTurnRegistration {
        owner_user_id: 7,
        task_id: task.to_owned(),
        conversation_id: "conv-1".to_owned(),
        turn_id: format!("turn-{task}"),
        attempt_id: format!("attempt-{task}"),
        status: "running".to_owned(),
        cancel: cancel.clone(),
        pid: None,
    }
}

/// The settlement record a stopped Turn is published with, read through the
/// one abort table (the same call the finalizer makes).
fn settlement_record(reason: &str) -> Value {
    let verdict = stop_verdict(reason);
    let stop = post_loop_stop(reason, "tool_calls", "");
    json!({
        "status": verdict.status.as_str(),
        "cause": verdict.cause,
        "evidence": verdict.evidence,
        "reason": reason,
        "finishReason": stop.finish_reason,
    })
}

/// A real in-flight attempt: an admitted Turn that honours its CancelToken
/// and unregisters (drops its guard) only after the token fires.
fn spawn_running_attempt(
    registry: &Arc<ActiveTurnRegistry>,
    task: &str,
) -> (CancelToken, std::thread::JoinHandle<Option<String>>) {
    let cancel = CancelToken::new();
    let guard = registry.register(registration(task, &cancel)).unwrap();
    let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel();
    let hook_guard = cancel.on_cancel(move || {
        let _ = cancelled_tx.send(());
    });
    let token = cancel.clone();
    let handle = std::thread::spawn(move || {
        let _hook_guard = hook_guard;
        let honoured = cancelled_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        let reason = token.reason();
        drop(guard);
        honoured.then_some(reason).flatten()
    });
    (cancel, handle)
}

/// (a) the restart finishes inside the budget, (b) the attempt's settlement
/// reason names the planned restart, (c) nothing is left running.
#[test]
fn a_planned_restart_force_settles_running_attempts_with_an_explicit_cause() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-live");
    assert_eq!(registry.active_count(), 1);

    let budget = DrainBudget::with_max_wait_s(0.15)
        .with_poll_s(0.01)
        .with_settle_grace_s(1.0);
    let started = Instant::now();
    let report = drain_for_planned_restart(&registry, budget);
    let elapsed = started.elapsed();

    // (a) bounded: never hangs past the budget.
    assert!(
        elapsed <= budget.total() + Duration::from_millis(500),
        "drain took {elapsed:?}, budget {:?}",
        budget.total()
    );
    // The drain had to force-settle the in-flight attempt, and counted it.
    assert!(report.timed_out, "{report:?}");
    assert_eq!(report.running_at_start, 1, "{report:?}");
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(report.settled_quietly, 0, "{report:?}");
    assert!(report.quiesced, "{report:?}");
    assert_eq!(report.stop, StopKind::PlannedRestart);
    assert_eq!(report.reason, PLANNED_RESTART);

    // (b) the settlement reason names the planned restart, end to end.
    let recorded = attempt.join().unwrap();
    assert_eq!(recorded.as_deref(), Some(PLANNED_RESTART));
    assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
    let settlement = settlement_record(PLANNED_RESTART);
    assert_eq!(settlement["reason"], json!(PLANNED_RESTART));
    assert_eq!(settlement["cause"], json!("server_restart"));
    assert_eq!(settlement["evidence"], json!("system_recovery"));
    assert_eq!(
        settlement["status"],
        json!(TurnStatus::Interrupted.as_str())
    );
    assert_eq!(settlement["finishReason"], json!("aborted"));
    assert_ne!(settlement["cause"], json!("cancelled"));
    assert_ne!(settlement["finishReason"], json!("error"));

    // (c) no attempt is left running or unknown afterwards.
    assert_eq!(report.still_running, 0, "{report:?}");
    assert_eq!(registry.active_count(), 0);
    assert!(report.clean(), "{report:?}");

    // The restart settlement itself reads `planned`, not `crash`/`unclear`.
    let durable = registry.last_drain_report().unwrap();
    assert_eq!(durable["verdict"], json!("planned"));
    assert_eq!(durable["cause"], json!(PLANNED_RESTART));
    assert_eq!(durable["forceSettled"], json!(1));
    assert_eq!(durable["stillRunning"], json!(0));
}

/// The identity a supervisor passed down reaches the attempt the drain
/// force-settles: the attempt's own stamp carries the drain's cause, the
/// restart that asked for it, and `forced: true`. Without the identity the
/// same stamp says why no restart is named — the cause is never lost, and the
/// restart is never invented.
#[test]
fn the_restart_identity_reaches_the_attempt_the_drain_force_settles() {
    let supervisor_record = json!({
        "managerPid": 4242u64,
        "lastRestart": {
            "restartId": "restart-7",
            "source": "restart",
            "cause": "restart",
        },
    });
    let identity = RestartIdentity::from_supervisor_record(&supervisor_record, Some(4242))
        .expect("the supervising manager named this restart");

    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-stamped");
    let budget = DrainBudget::with_max_wait_s(0.1)
        .with_poll_s(0.01)
        .with_settle_grace_s(1.0);
    let report = drain_for_stop_with(
        &registry,
        budget,
        StopKind::PlannedRestart,
        RestartLookup::Named(identity.clone()),
    );
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(
        report.restart,
        RestartLookup::Named(identity.clone()),
        "{report:?}"
    );
    attempt.join().unwrap();

    // Read back the way `execute_job` settles a delegated Worker: by task and
    // by the reason on its own token.
    let stamped = registry
        .stop_attribution_for("task-stamped", PLANNED_RESTART)
        .expect("the drain stamped this attempt");
    assert_eq!(stamped.cause, PLANNED_RESTART);
    assert!(stamped.forced, "the drain force-settled it at its deadline");
    assert_eq!(stamped.restart_identity(), Some(&identity));
    assert_eq!(
        stamped.render(),
        "cancelled (planned_restart) by restart=restart-7 actor=restart cause=restart \
         passed-by=supervisor_record forced=true"
    );
    assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));

    // A token cancelled by something else never borrows the stop's identity.
    assert_eq!(
        registry.stop_attribution_for("task-stamped", "coordinator_cancel"),
        None
    );

    // With no identity passed down the cause survives and the missing restart
    // is stated, not guessed.
    let registry = ActiveTurnRegistry::new();
    let (_, attempt) = spawn_running_attempt(&registry, "task-unnamed");
    let report = drain_for_planned_restart(
        &registry,
        DrainBudget::with_max_wait_s(0.1)
            .with_poll_s(0.01)
            .with_settle_grace_s(1.0),
    );
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(report.restart, RestartLookup::RecordMissing, "{report:?}");
    attempt.join().unwrap();
    let unnamed = registry
        .stop_attribution_for("task-unnamed", PLANNED_RESTART)
        .expect("the drain still names the cause");
    assert_eq!(
        unnamed.render(),
        "cancelled (planned_restart) by restart=record-missing forced=true"
    );
}

/// An attempt that settles inside the budget is drained, not killed.
#[test]
fn an_attempt_that_settles_inside_the_budget_is_not_force_settled() {
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let guard = registry
        .register(registration("task-finishing", &cancel))
        .unwrap();
    // Rendezvous deterministically: wait until `drain_for_planned_restart`
    // has quiesced, counted `running_at_start == 1`, and recorded the stop
    // attribution, then settle the Turn cleanly without cancellation.
    let registry_bg = Arc::clone(&registry);
    let finisher = std::thread::spawn(move || {
        registry_bg.wait_until_stop_attribution();
        drop(guard);
    });
    let budget = DrainBudget::with_max_wait_s(2.0)
        .with_poll_s(0.01)
        .with_settle_grace_s(0.2);
    let report = drain_for_planned_restart(&registry, budget);
    finisher.join().unwrap();

    assert!(!report.timed_out, "{report:?}");
    assert_eq!(report.force_settled, 0, "{report:?}");
    assert_eq!(report.running_at_start, 1, "{report:?}");
    assert_eq!(report.settled_quietly, 1, "{report:?}");
    assert_eq!(report.still_running, 0, "{report:?}");
    assert!(
        !cancel.is_cancelled(),
        "a drained attempt keeps its own outcome"
    );
    assert!(report.clean(), "{report:?}");
}

/// Quiesce closes admission: the dying process refuses new attempts so the
/// successor owns them, and the refusal is the admission step of the drain.
#[test]
fn quiesce_refuses_new_attempt_admissions() {
    let registry = ActiveTurnRegistry::new();
    assert!(!registry.is_quiescing());
    let cancel = CancelToken::new();
    let guard = registry
        .register(registration("task-before", &cancel))
        .unwrap();
    let report = drain_for_planned_restart(
        &registry,
        DrainBudget::with_max_wait_s(1.0)
            .with_poll_s(0.01)
            .with_settle_grace_s(0.05),
    );
    assert!(report.quiesced, "{report:?}");
    assert!(registry.is_quiescing());
    // A registration this test still holds cannot honour its cancellation,
    // so it is force-settled and reported, never silently dropped.
    assert_eq!(report.force_settled, 1, "{report:?}");
    drop(guard);
    assert_eq!(registry.active_count(), 0);

    let late = CancelToken::new();
    let refused = registry.register(registration("task-after", &late));
    assert_eq!(
        refused.err(),
        Some("this host is quiescing for a planned restart; no new attempt is admitted")
    );
    assert_eq!(registry.active_count(), 0);
}

/// A restart with nothing in flight costs one quiesce and no wait.
#[test]
fn an_idle_restart_drains_without_force_settling() {
    let registry = ActiveTurnRegistry::new();
    let report = drain_for_planned_restart(&registry, DrainBudget::with_max_wait_s(5.0));
    assert_eq!(report.running_at_start, 0, "{report:?}");
    assert_eq!(report.force_settled, 0, "{report:?}");
    assert_eq!(report.still_running, 0, "{report:?}");
    assert!(!report.timed_out, "{report:?}");
    assert!(report.quiesced, "{report:?}");
}

/// The drain leftovers are counted and named: an attempt that outlives the
/// drain's own settle grace is cancelled with `planned_restart` (never the
/// opaque `server_shutdown` stop stamp no report counts), stays counted in
/// `forceSettled`, and the restart record is rewritten with the final count.
///
/// The same holds when an earlier stop already fired the token: the attempt
/// is still counted, because the count is the registry, not the newly-fired
/// tokens.
#[test]
fn drain_leftovers_are_counted_and_stamped_planned_restart() {
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let guard = registry
        .register(registration("task-leftover", &cancel))
        .unwrap();
    let budget = DrainBudget::with_max_wait_s(0.05)
        .with_poll_s(0.01)
        .with_settle_grace_s(0.01);
    let report = drain_for_planned_restart(&registry, budget);
    assert!(report.timed_out, "{report:?}");
    assert_eq!(
        report.still_running, 1,
        "the guard is still held, so the drain could not observe it: {report:?}"
    );
    assert_eq!(report.force_settled, 1, "{report:?}");

    let report = settle_leftovers_for_stop(&registry, report, Duration::from_millis(10));
    assert_eq!(
        report.force_settled, 1,
        "counted once, not twice: {report:?}"
    );
    assert_eq!(report.still_running, 1, "{report:?}");
    assert_eq!(report.reason, PLANNED_RESTART);
    assert_eq!(
        cancel.reason().as_deref(),
        Some(PLANNED_RESTART),
        "the leftover is named by the plan, not by an opaque stop stamp"
    );
    let durable = registry.last_drain_report().unwrap();
    // A leftover the drain could not observe settling is not a completed
    // plan: the verdict is derived from `stillRunning`, never a constant.
    assert_eq!(durable["verdict"], json!("incomplete"));
    assert_eq!(durable["settlement"], json!("planned_restart"));
    assert_eq!(durable["stop"], json!("planned_restart"));
    assert_eq!(durable["cause"], json!(PLANNED_RESTART));
    assert_eq!(durable["forceSettled"], json!(1));
    assert_eq!(durable["stillRunning"], json!(1));
    drop(guard);
    assert_eq!(registry.active_count(), 0);

    // An earlier stop that already fired the token makes `cancel_all` report
    // `0` newly cancelled; the attempt is nevertheless counted and named.
    let earlier = ActiveTurnRegistry::new();
    let token = CancelToken::new();
    let held = earlier
        .register(registration("task-already-stopped", &token))
        .unwrap();
    assert_eq!(earlier.cancel_all(PLANNED_RESTART_STOP), 1);
    let report = drain_for_planned_restart(
        &earlier,
        DrainBudget::with_max_wait_s(0.05)
            .with_poll_s(0.01)
            .with_settle_grace_s(0.01),
    );
    assert_eq!(
        report.force_settled, 1,
        "a stop that fired the token first must not hide the loss: {report:?}"
    );
    let report = settle_leftovers_for_stop(&earlier, report, Duration::from_millis(10));
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(report.still_running, 1, "{report:?}");
    drop(held);
    assert_eq!(earlier.active_count(), 0);
}

/// Only the planned-restart stop is left to the drain. `engine::serve`'s
/// shutdown hook cancels the registry immediately for every other reason, so
/// this predicate is what lets the drain be the *first* canceller of a restart
/// and therefore the one whose `planned_restart` stamp and count stick.
#[test]
fn only_the_planned_restart_stop_is_settled_by_the_drain() {
    assert!(settles_through_the_drain("server_shutdown"));
    assert!(!settles_through_the_drain(PLANNED_RESTART));
    assert!(!settles_through_the_drain("worker_lease_lost"));
    assert!(!settles_through_the_drain("control_shutdown"));
}

/// The drain runs for every stop, so the label it publishes says which stop it
/// served — derived from the recorded evidence, never a constant.
#[test]
fn the_stop_is_derived_from_the_evidence_not_assumed() {
    // A supervisor stops the engine it owns to replace it.
    assert_eq!(
        StopKind::classify(Some(libc::SIGTERM), Some("server_shutdown"), true),
        StopKind::PlannedRestart
    );
    // The same SIGTERM with nothing supervising this process: no successor is
    // replacing it, so nobody planned a restart.
    assert_eq!(
        StopKind::classify(Some(libc::SIGTERM), Some("server_shutdown"), false),
        StopKind::OperatorStop
    );
    // A person interrupted a foreground engine: a supervisor never sends this.
    assert_eq!(
        StopKind::classify(Some(libc::SIGINT), Some("server_shutdown"), true),
        StopKind::OperatorStop
    );
    // An explicit control-surface stop request (its reason is the caller's).
    assert_eq!(
        StopKind::classify(None, Some("control_shutdown"), true),
        StopKind::OperatorStop
    );
    // Nothing ever asked: the serving loop just ended.
    assert_eq!(StopKind::classify(None, None, true), StopKind::Unobserved);

    // Every kind names itself and the reason it stamps, and no kind claims a
    // planned restart it did not observe.
    assert_eq!(StopKind::PlannedRestart.settlement(), "planned_restart");
    assert_eq!(StopKind::OperatorStop.settlement(), "server_shutdown");
    assert_eq!(StopKind::Unobserved.settlement(), "crash");
    assert_eq!(StopKind::PlannedRestart.reason(), PLANNED_RESTART);
    assert_eq!(StopKind::OperatorStop.reason(), PLANNED_RESTART_STOP);
    assert_eq!(StopKind::Unobserved.reason(), PLANNED_RESTART_STOP);
    assert_ne!(StopKind::OperatorStop.reason(), PLANNED_RESTART);
    // Both stamps are rows of the one abort table, so a person's stop settles
    // as an interrupted attempt rather than as an unregistered reason.
    for kind in [
        StopKind::PlannedRestart,
        StopKind::OperatorStop,
        StopKind::Unobserved,
    ] {
        assert!(
            !crate::engine::abort::abort_cause(kind.reason()).unregistered,
            "{kind:?} stamps an unregistered reason"
        );
    }
}

/// An operator's stop drains through the same bounded path, counts the loss,
/// and settles it under its own name: the attempt is stamped
/// `server_shutdown`, never `planned_restart`, and the record says so.
#[test]
fn an_operator_stop_settles_under_its_own_name() {
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let guard = registry
        .register(registration("task-operator-stop", &cancel))
        .unwrap();
    let report = drain_for_stop(
        &registry,
        DrainBudget::with_max_wait_s(0.05).with_poll_s(0.01),
        StopKind::OperatorStop,
    );
    assert!(report.timed_out, "{report:?}");
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(report.reason, PLANNED_RESTART_STOP);
    assert_eq!(
        cancel.reason().as_deref(),
        Some(PLANNED_RESTART_STOP),
        "a person's stop must not be stamped as a planned restart"
    );
    assert_ne!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
    let report = settle_leftovers_for_stop(&registry, report, Duration::from_millis(10));
    assert_eq!(report.still_running, 1, "{report:?}");
    let durable = registry.last_drain_report().unwrap();
    assert_eq!(durable["settlement"], json!("server_shutdown"));
    assert_eq!(durable["stop"], json!("operator_stop"));
    assert_eq!(durable["cause"], json!(PLANNED_RESTART_STOP));
    assert_eq!(durable["verdict"], json!("incomplete"));
    drop(guard);
    assert_eq!(registry.active_count(), 0);
}

/// Nothing left to unwind is a completed stop of its own kind: an unobserved
/// stop is `crash`/`unclear`, never a planned restart.
#[test]
fn an_unobserved_stop_is_never_labelled_a_planned_restart() {
    let registry = ActiveTurnRegistry::new();
    let report = drain_for_stop(
        &registry,
        DrainBudget::with_max_wait_s(0.1),
        StopKind::Unobserved,
    );
    assert_eq!(report.still_running, 0, "{report:?}");
    assert_eq!(report.verdict(), "unclear");
    let durable = registry.last_drain_report().unwrap();
    assert_eq!(durable["settlement"], json!("crash"));
    assert_eq!(durable["stop"], json!("unobserved"));
    assert_ne!(durable["settlement"], json!("planned_restart"));
}

/// The budget is clamped so a restart can never block indefinitely.
#[test]
fn the_budget_is_clamped_to_the_ceiling() {
    assert_eq!(
        DrainBudget::with_max_wait_s(f64::INFINITY).max_wait,
        Duration::from_secs_f64(DEFAULT_MAX_WAIT_S)
    );
    assert_eq!(
        DrainBudget::with_max_wait_s(10_000.0).max_wait,
        Duration::from_secs_f64(MAX_WAIT_CEILING_S)
    );
    assert_eq!(DrainBudget::with_max_wait_s(-3.0).max_wait, Duration::ZERO);
}
