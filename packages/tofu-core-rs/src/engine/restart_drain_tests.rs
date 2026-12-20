use super::*;
use crate::engine::abort::{post_loop_stop, stop_verdict, TurnStatus};
use crate::engine::cancel::CancelToken;
use crate::engine::resident::{
    ActiveTurnRegistration, BackgroundCommandHandle, REFUSED_BY_PLANNED_RESTART,
};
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
        let honoured = cancelled_rx.recv_timeout(Duration::from_secs(30)).is_ok();
        let reason = token.reason();
        drop(guard);
        honoured.then_some(reason).flatten()
    });
    (cancel, handle)
}

/// An attempt that reported a resumable boundary is the state the drain ends on:
/// the stop never settles it and never fires its token, and the record names it
/// so the successor resumes it from there.
#[test]
fn a_live_attempt_at_a_resumable_boundary_is_drained_not_force_settled() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-long-turn");
    // The attempt committed its latest step and said so.
    assert!(registry.mark_resumable_boundary("task-long-turn", "attempt-task-long-turn"));

    let report = drain_for_planned_restart(&registry);

    assert_eq!(report.running_at_start, 1, "{report:?}");
    assert_eq!(
        report.resumable,
        vec!["attempt-task-long-turn".to_owned()],
        "the successor resumes this attempt from its boundary: {report:?}"
    );
    assert_eq!(report.force_settled, 0, "nothing was lost: {report:?}");
    assert_eq!(report.verdict(), "resumable", "{report:?}");
    assert_eq!(report.still_running, 1, "{report:?}");
    assert!(
        cancel.reason().is_none(),
        "the stop must not cancel work it can resume: {:?}",
        cancel.reason()
    );
    // The attempt is still live, exactly as the record says; the process is
    // about to exit, so the test lets it settle the same way the successor does.
    let settle = StopAttribution::new(PLANNED_RESTART_STOP, RestartLookup::RecordMissing, true)
        .expect("a planned stop is nameable");
    registry.cancel_all_for_stop(&settle);
    assert_eq!(
        attempt.join().unwrap().as_deref(),
        Some(PLANNED_RESTART_STOP)
    );
    assert_eq!(registry.active_count(), 0);
}

/// A stop names every attempt it settles: an attempt that has reported no
/// boundary is settled with the stop's own cause and appears by attempt id in
/// the record — never as a bare count, and never silently.
#[test]
fn a_stop_names_every_attempt_it_settles_and_never_silently_kills_one() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-live");

    let report = drain_for_planned_restart(&registry);

    assert!(report.resumable.is_empty(), "{report:?}");
    assert_eq!(
        report.force_settled_attempts,
        vec!["attempt-task-live".to_owned()],
        "the loss is named by attempt id: {report:?}"
    );
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(report.still_running, 0, "{report:?}");
    assert_eq!(report.verdict(), "forced", "{report:?}");
    assert_eq!(report.reason, PLANNED_RESTART);
    assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
    assert_eq!(attempt.join().unwrap().as_deref(), Some(PLANNED_RESTART));

    // The settlement the attempt is published with names the planned restart.
    let settlement = settlement_record(PLANNED_RESTART);
    assert_eq!(settlement["cause"], json!("server_restart"));
    assert_eq!(settlement["evidence"], json!("system_recovery"));
    assert_eq!(
        settlement["status"],
        json!(TurnStatus::Interrupted.as_str())
    );

    // Its own stamp says the stop settled it.
    let stamped = registry
        .stop_attribution_for("task-live", PLANNED_RESTART)
        .expect("the stop stamped this attempt");
    assert!(stamped.forced, "{stamped:?}");

    // The durable record names it, and states what did not have to be settled.
    let durable = registry.last_drain_report().unwrap();
    assert_eq!(durable["verdict"], json!("forced"));
    assert_eq!(
        durable["forceSettledAttempts"],
        json!(["attempt-task-live"])
    );
    assert_eq!(durable["resumableAtBoundary"], json!([]));
    assert_eq!(durable["stillRunning"], json!(0));
    assert_eq!(registry.active_count(), 0);
}

/// Nothing in the drain waits for a clock: the stop settles an attempt that is
/// inside a call immediately (its cause names the stop, so the successor resumes
/// it from its last committed step), instead of holding the process open — or
/// killing it later — on a duration.
#[test]
fn a_stop_settles_a_mid_call_attempt_without_waiting_for_a_clock() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-mid-call");
    let started = Instant::now();
    let report = drain_for_planned_restart(&registry);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "the stop settled on the state of the live set, not after {elapsed:?}"
    );
    assert_eq!(
        report.force_settled_attempts,
        vec!["attempt-task-mid-call"],
        "{report:?}"
    );
    assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
    let _ = attempt.join();
    assert_eq!(registry.active_count(), 0);
}

/// A stop quiesces the registry first: an attempt arriving after the stop began
/// is refused under the planned-restart name instead of joining work that is
/// already being settled.
#[test]
fn quiesce_refuses_new_attempt_admissions() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-before");
    let report = drain_for_planned_restart(&registry);
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
    let _ = attempt.join();

    let late = CancelToken::new();
    let refused = registry
        .register(registration("task-after", &late))
        .err()
        .expect("a quiesced registry admits nothing");
    assert_eq!(refused, REFUSED_BY_PLANNED_RESTART);
    assert!(report.quiesced, "{report:?}");
    assert_eq!(registry.active_count(), 0);
}

/// An idle restart has nothing to settle and says so; the record is written.
#[test]
fn an_idle_restart_drains_without_force_settling() {
    let registry = Arc::new(ActiveTurnRegistry::new());
    let report = drain_for_planned_restart(&registry);
    assert_eq!(report.running_at_start, 0, "{report:?}");
    assert_eq!(report.force_settled, 0, "{report:?}");
    assert_eq!(report.resumable, Vec::<String>::new(), "{report:?}");
    assert_eq!(report.still_running, 0, "{report:?}");
    assert!(
        report.waited_ms < 10,
        "an idle drain waits for no clock budget (only measurement noise): {report:?}"
    );
    assert_eq!(report.verdict(), "planned", "{report:?}");
    let durable = registry.last_drain_report().unwrap();
    assert_eq!(durable["verdict"], json!("planned"));
    assert_eq!(durable["forceSettled"], json!(0));
    assert_eq!(durable["cause"], json!(PLANNED_RESTART));
}

/// Only the planned-restart stop is settled by the drain: an operator's stop and
/// an unobserved stop keep their own name, and neither borrows a restart.
#[test]
fn only_the_planned_restart_stop_is_settled_by_the_drain() {
    assert!(settles_through_the_drain(PLANNED_RESTART_STOP));
    assert!(!settles_through_the_drain("manual"));
    assert!(!settles_through_the_drain("loop_ended"));
    let registry = Arc::new(ActiveTurnRegistry::new());
    let report = drain_for_stop(&registry, StopKind::OperatorStop);
    assert_eq!(report.stop, StopKind::OperatorStop);
    assert_eq!(report.reason, PLANNED_RESTART_STOP);
    assert_eq!(
        restart_identity_for_stop(report.stop, || RestartLookup::RecordMissing),
        RestartLookup::NoRestart,
        "a person's stop never borrows a restart, whatever the supervisor recorded"
    );
    assert_eq!(report.settlement(), "server_shutdown");
}

/// The stop decides whether a restart is named from evidence, never from the
/// assumption that every stop is a restart.
#[test]
fn the_stop_is_derived_from_the_evidence_not_assumed() {
    let identity = RestartIdentity {
        restart_id: "restart-9".to_owned(),
        actor: "restart".to_owned(),
        cause: "restart".to_owned(),
        passed_by: "supervisor_record",
        requester_pid: None,
    };
    let planned = StopKind::classify(some_signal(), Some(PLANNED_RESTART_STOP), true);
    assert_eq!(planned, StopKind::PlannedRestart);
    assert_eq!(planned.reason(), PLANNED_RESTART);
    assert_eq!(
        restart_identity_for_stop(planned, || RestartLookup::Named(identity)),
        RestartLookup::Named(RestartIdentity {
            restart_id: "restart-9".to_owned(),
            actor: "restart".to_owned(),
            cause: "restart".to_owned(),
            passed_by: "supervisor_record",
            requester_pid: None,
        })
    );
    // A person's stop is never a restart, whatever the supervisor recorded.
    let operator = StopKind::classify(some_signal(), Some("manual"), true);
    assert_eq!(operator, StopKind::OperatorStop);
    assert_eq!(
        restart_identity_for_stop(operator, || RestartLookup::Named(RestartIdentity {
            restart_id: "restart-9".to_owned(),
            actor: "restart".to_owned(),
            cause: "restart".to_owned(),
            passed_by: "supervisor_record",
            requester_pid: None,
        })),
        RestartLookup::NoRestart
    );
    // No stop evidence at all is not a stop: it is a loop that ended.
    let none = StopKind::classify(None, None, true);
    assert_eq!(none, StopKind::Unobserved);
    assert_eq!(none.settlement(), "crash");
    assert_eq!(none.noun(), "unobserved stop");
}

/// The restart identity a supervisor passed down reaches the attempt the stop
/// settles: its own stamp carries the stop's cause, the restart that asked for
/// it, and `forced: true`.
#[test]
fn the_restart_identity_reaches_the_attempt_the_stop_force_settles() {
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
    let report = drain_for_stop_with(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::Named(identity.clone()),
    );
    let forced_render = report.to_json();
    assert_eq!(
        report.force_settled_attempts,
        vec!["attempt-task-stamped".to_owned()],
        "{report:?}"
    );
    let attributed = report.attribution().expect("the stop is nameable");
    assert!(attributed.forced, "{attributed:?}");
    assert_eq!(attributed.cause, PLANNED_RESTART);
    assert_eq!(
        attributed.restart,
        RestartLookup::Named(identity.clone()),
        "the attempt's stamp carries the restart that asked for it"
    );
    assert_eq!(report.restart, RestartLookup::Named(identity));
    assert_eq!(forced_render["verdict"], json!("forced"));

    let settlement_line = settlement_record(PLANNED_RESTART).to_string();
    assert!(settlement_line.contains("interrupted"), "{settlement_line}");
    let _ = attempt.join();
    assert!(cancel.reason().is_some());
}

/// A stop no record named a restart for says so: the cause is kept, the restart
/// is never invented.
#[test]
fn an_unobserved_stop_is_never_labelled_a_planned_restart() {
    let registry = ActiveTurnRegistry::new();
    let (_, attempt) = spawn_running_attempt(&registry, "task-unnamed");
    let report = drain_for_planned_restart(&registry);
    let rendered = report.to_json();
    assert_eq!(report.restart, RestartLookup::RecordMissing);
    assert_eq!(
        rendered["restart"],
        json!({"missing": "record-missing"}),
        "the record says no restart was named, and why"
    );
    assert!(
        rendered["attribution"]
            .as_str()
            .is_some_and(|line| line.contains("restart=record-missing")),
        "the attempt's stamp names the stop and says no restart named it: {rendered}"
    );
    assert_eq!(rendered["cause"], json!(PLANNED_RESTART));
    let _ = attempt.join();
    assert_eq!(registry.active_count(), 0);
}

/// Nothing left to unwind is a completed stop of its own kind: an unobserved
/// stop with no live attempt settles as `signal`, not as a planned restart.
#[test]
fn an_unobserved_stop_with_no_live_attempt_still_names_itself() {
    let registry = ActiveTurnRegistry::new();
    let report = drain_for_stop(&registry, StopKind::Unobserved);
    assert_eq!(report.settlement(), "crash");
    assert_eq!(report.reason, PLANNED_RESTART_STOP);
    assert_eq!(report.verdict(), "unclear");
    assert_eq!(report.force_settled, 0);
    assert!(
        report.waited_ms < 10,
        "an empty stop waits for no clock budget: {report:?}"
    );
}

/// The report states what it measured, never a budget it obeyed.
#[test]
fn the_drain_records_what_it_measured_not_a_budget_it_obeyed() {
    let registry = ActiveTurnRegistry::new();
    let report = drain_for_planned_restart(&registry);
    assert_eq!(report.verdict(), "planned");
    assert!(
        report.waited_ms < 10,
        "the measurement is not a budget: {report:?}"
    );
    let durable = registry.last_drain_report().unwrap();
    assert_eq!(durable["waitedMs"], json!(report.waited_ms));
    assert!(durable.get("maxWait").is_none(), "{durable}");
    assert!(durable.get("timedOut").is_none(), "{durable}");
}

fn some_signal() -> Option<i32> {
    Some(15)
}

#[test]
fn drain_report_records_still_running_attempts_and_phase_durations() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Cooperative settlement does not invoke `on_escalate`.
    let coop_registry = ActiveTurnRegistry::new();
    let coop_cancel = CancelToken::new();
    let coop_guard = coop_registry
        .register(registration("task-coop", &coop_cancel))
        .unwrap();
    let coop_reg_ref = Arc::clone(&coop_registry);
    let coop_thread = std::thread::spawn(move || {
        while !coop_reg_ref.is_quiescing() {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(coop_reg_ref.mark_resumable_boundary("task-coop", "attempt-task-coop"));
        drop(coop_guard);
    });
    let coop_escalations = AtomicUsize::new(0);
    let coop_report = drain_for_stop_with_grace_and_hook(
        &coop_registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_secs(2),
        Duration::from_secs(2),
        || {
            coop_escalations.fetch_add(1, Ordering::SeqCst);
        },
    );
    coop_thread.join().unwrap();
    assert_eq!(coop_escalations.load(Ordering::SeqCst), 0);
    assert_eq!(coop_report.still_running, 0);
    assert!(coop_report.still_running_attempts.is_empty());
    assert_eq!(coop_report.force_settled, 0);
    let coop_durable = coop_report.to_json();
    assert_eq!(coop_durable["stillRunningAttempts"], json!([]));
    assert_eq!(
        coop_durable["cooperativeMs"],
        json!(coop_report.cooperative_ms)
    );
    assert_eq!(coop_durable["unwindMs"], json!(coop_report.unwind_ms));

    // 2. Escalation fires `on_escalate` after cancelling unmarked attempts and before `unwind_wait`,
    //    allowing an attempt blocked on an auxiliary subsystem to unwind cleanly.
    let subsys_registry = ActiveTurnRegistry::new();
    let subsys_cancel = CancelToken::new();
    let subsys_guard = subsys_registry
        .register(registration("task-subsys", &subsys_cancel))
        .unwrap();
    let (escalate_tx, escalate_rx) = std::sync::mpsc::channel();
    let subsys_thread = std::thread::spawn(move || {
        let _ = escalate_rx.recv_timeout(Duration::from_secs(5));
        drop(subsys_guard);
    });
    let subsys_escalations = Arc::new(AtomicUsize::new(0));
    let subsys_escalations_hook = Arc::clone(&subsys_escalations);
    let cancel_in_hook = subsys_cancel.clone();
    let subsys_report = drain_for_stop_with_grace_and_hook(
        &subsys_registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_millis(25),
        Duration::from_secs(2),
        move || {
            assert_eq!(
                cancel_in_hook.reason().as_deref(),
                Some(PLANNED_RESTART),
                "unmarked attempt token must be stamped before subsystem escalation"
            );
            subsys_escalations_hook.fetch_add(1, Ordering::SeqCst);
            let _ = escalate_tx.send(());
        },
    );
    subsys_thread.join().unwrap();
    assert_eq!(subsys_escalations.load(Ordering::SeqCst), 1);
    assert_eq!(subsys_report.still_running, 0, "{subsys_report:?}");
    assert!(subsys_report.still_running_attempts.is_empty());
    assert_eq!(
        subsys_report.force_settled_attempts,
        vec!["attempt-task-subsys".to_owned()]
    );
    assert!(subsys_report.cooperative_ms >= 15, "{subsys_report:?}");
    assert!(subsys_report.unwind_ms < 1000, "{subsys_report:?}");

    // 3. Wedged attempts past `unwind_wait` populate sorted `still_running_attempts` and phase timings.
    let registry = ActiveTurnRegistry::new();
    let cancel_z = CancelToken::new();
    let cancel_a = CancelToken::new();
    let _guard_z = registry
        .register(registration("task-z", &cancel_z))
        .unwrap();
    let _guard_a = registry
        .register(registration("task-a", &cancel_a))
        .unwrap();
    let wedged_escalations = AtomicUsize::new(0);

    let report = drain_for_stop_with_grace_and_hook(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_millis(25),
        Duration::from_millis(35),
        || {
            wedged_escalations.fetch_add(1, Ordering::SeqCst);
        },
    );
    assert_eq!(wedged_escalations.load(Ordering::SeqCst), 1);
    assert_eq!(report.still_running, 2);
    assert_eq!(
        report.still_running_attempts,
        vec!["attempt-task-a".to_owned(), "attempt-task-z".to_owned()]
    );
    assert!(report.cooperative_ms >= 15, "{report:?}");
    assert!(report.unwind_ms >= 20, "{report:?}");
    let durable = report.to_json();
    assert_eq!(
        durable["stillRunningAttempts"],
        json!(["attempt-task-a", "attempt-task-z"]),
        "{durable}"
    );
    assert_eq!(durable["cooperativeMs"], json!(report.cooperative_ms));
    assert_eq!(durable["unwindMs"], json!(report.unwind_ms));
}

/// A real isolated command session leader, the way `run_command` spawns a
/// server-managed session's background command (`setsid` pid == pgid == sid).
#[cfg(target_os = "linux")]
fn spawn_session_sleeper(seconds: u32) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &format!("exec sleep {seconds}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe setsid runs before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().expect("spawn session sleeper")
}

/// The 2026-12-20 ship incident, reproduced as behaviour: a restart requested
/// from a server-managed session's background command must not be held for its
/// own attempt, and the planned-restart drain must neither settle that attempt
/// nor SIGTERM the requester's process group. Real user work in another attempt
/// keeps the ordinary named force-settle semantics.
#[cfg(target_os = "linux")]
#[test]
fn a_self_referential_restart_requester_is_excluded_from_the_hold_and_spared_by_the_drain() {
    let registry = ActiveTurnRegistry::new();
    let ship_cancel = CancelToken::new();
    let ship_guard = registry
        .register(registration("task-ship", &ship_cancel))
        .unwrap();
    let child = spawn_session_sleeper(30);
    let ship_pid = child.id();
    let handle = BackgroundCommandHandle::spawn_tracker(
        7,
        "task-ship".to_owned(),
        "conv-ship".to_owned(),
        "bg_ship".to_owned(),
        "make ship".to_owned(),
        ship_pid,
        child,
        None,
        None,
        None,
        None,
    );
    registry.register_background_command(handle);

    let requester = registry
        .restart_requester(ship_pid)
        .expect("the requester's session is one this registry tracks");
    assert_eq!(requester.session_id, ship_pid, "{requester:?}");
    assert_eq!(requester.task_id.as_deref(), Some("task-ship"));
    assert_eq!(requester.attempt_id.as_deref(), Some("attempt-task-ship"));
    assert_eq!(requester.background_command_id.as_deref(), Some("bg_ship"));
    assert!(requester.active_attempt, "{requester:?}");

    let (user_cancel, user_attempt) = spawn_running_attempt(&registry, "task-user");
    assert_eq!(registry.active_count(), 2);
    assert_eq!(
        registry.active_count_excluding(Some(&requester)),
        1,
        "only the requester's own attempt is excluded from the gate count"
    );

    let report = drain_for_stop_with_grace_and_hook_preserving(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_millis(10),
        Duration::from_millis(50),
        Some(requester.clone()),
        || {},
    );
    assert_eq!(
        report.requester_preserved,
        vec!["attempt-task-ship".to_owned()],
        "{report:?}"
    );
    assert_eq!(
        report.force_settled_attempts,
        vec!["attempt-task-user".to_owned()],
        "real user work keeps its named force-settle semantics: {report:?}"
    );
    assert!(report.still_running_attempts.is_empty(), "{report:?}");
    assert_eq!(report.verdict(), "forced", "{report:?}");
    assert!(
        ship_cancel.reason().is_none(),
        "the requester's own attempt must not be settled by the stop it asked for"
    );
    assert_eq!(user_cancel.reason().as_deref(), Some(PLANNED_RESTART));
    assert_eq!(
        user_attempt.join().unwrap().as_deref(),
        Some(PLANNED_RESTART)
    );
    let durable = report.to_json();
    assert_eq!(
        durable["requester"]["backgroundCommandId"],
        json!("bg_ship"),
        "{durable}"
    );
    assert_eq!(
        durable["requesterPreserved"],
        json!(["attempt-task-ship"]),
        "{durable}"
    );

    registry.shutdown_background_commands_preserving(Some("bg_ship"));
    assert_eq!(
        unsafe { libc::kill(ship_pid as libc::pid_t, 0) },
        0,
        "the preserved requester command session must stay alive across engine shutdown"
    );
    // SAFETY: cleanup of the isolated session this test spawned.
    unsafe { libc::kill(-(ship_pid as libc::pid_t), libc::SIGKILL) };
    drop(ship_guard);
}

/// The foreground half of the same mechanism: a session leader registered as a
/// live attempt's foreground command resolves to that attempt and is spared.
#[cfg(target_os = "linux")]
#[test]
fn a_foreground_requester_session_resolves_to_its_attempt_and_is_spared() {
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let guard = registry.register(registration("task-fg", &cancel)).unwrap();
    let mut child = spawn_session_sleeper(30);
    let session = child.id();
    registry.register_foreground_command(
        "task-fg",
        "call-fg",
        session,
        CancelToken::new(),
        Arc::new(|_| None),
    );
    let requester = registry
        .restart_requester(session)
        .expect("foreground command session resolves");
    assert_eq!(requester.task_id.as_deref(), Some("task-fg"));
    assert_eq!(requester.attempt_id.as_deref(), Some("attempt-task-fg"));
    assert!(requester.background_command_id.is_none());
    assert!(requester.active_attempt);

    let report = drain_for_stop_with_grace_and_hook_preserving(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::ZERO,
        Duration::from_millis(20),
        Some(requester),
        || {},
    );
    assert!(
        cancel.reason().is_none(),
        "foreground requester attempt spared"
    );
    assert_eq!(
        report.requester_preserved,
        vec!["attempt-task-fg".to_owned()]
    );
    assert_eq!(report.verdict(), "requester_preserved", "{report:?}");
    assert_eq!(report.force_settled, 0);
    // SAFETY: cleanup of the isolated session this test spawned.
    unsafe { libc::kill(-(session as libc::pid_t), libc::SIGKILL) };
    let _ = child.wait();
    drop(guard);
}
