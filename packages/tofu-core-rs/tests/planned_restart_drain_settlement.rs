//! Behavioural proof of drain-before-restart, through the real drain.
//!
//! Scenario: a planned restart (the manager relaunches the server to serve a
//! new source revision) while an attempt is in flight. The assertions are on
//! the attempt's recorded settlement reason, not on a log line, and the second
//! test pins what the shutdown path did before this change (an opaque
//! `server_shutdown` stamp with no wait and no count) so the difference is
//! visible in code rather than claimed in prose.
//!
//! The last test drives the *records*: a restart leaves two files in the data
//! root — the manager's own state record (`server-manager-state.json`, where
//! `LifecycleManager::restart` mints `lastRestart.restartId`) and the process
//! record the engine publishes for itself (`--state-file`,
//! `execution-service.json`). Both are written here with the key lists the real
//! writers publish, and the settlement line is produced by the engine's own
//! wiring, so a settlement that cannot name the restart fails here.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tofu_core_rs::engine::abort::{post_loop_stop, stop_verdict, PLANNED_RESTART};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::resident::{ActiveTurnRegistration, ActiveTurnRegistry};
use tofu_core_rs::engine::restart_drain::{drain_for_planned_restart, PLANNED_RESTART_STOP};
use tofu_core_rs::engine::stop_attribution::{RestartLookup, StopAttribution};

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
    let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel();
    let hook_guard = cancel.on_cancel(move || {
        let _ = cancelled_tx.send(());
    });
    let token = cancel.clone();
    let handle = std::thread::spawn(move || {
        let _hook_guard = hook_guard;
        let reason = cancelled_rx
            .recv_timeout(Duration::from_secs(5))
            .ok()
            .and_then(|()| token.reason());
        drop(guard);
        reason
    });
    (cancel, handle)
}

/// (a) the drain ends on the observable state — the live set it settles, or an
/// attempt that reported a resumable boundary — instead of waiting out a clock,
/// (b) the in-flight attempt's settlement reason names the planned restart, (c) no
/// attempt is left running or unknown afterwards, and the record names the attempt
/// it settled.
#[test]
fn a_planned_restart_names_itself_in_the_settlement_of_an_in_flight_attempt() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-in-flight");
    assert_eq!(registry.active_count(), 1);

    let started = Instant::now();
    let report = drain_for_planned_restart(&registry);
    let elapsed = started.elapsed();

    // (a) the drain ended on the state of the live set, not on a wall clock: this
    // attempt reported no boundary, so the stop settled it by name and the drain
    // returned as soon as the attempt unwound.
    assert!(
        elapsed < Duration::from_millis(500),
        "the drain waited {elapsed:?}: it must end on the state, not on a budget"
    );
    assert!(report.resumable.is_empty(), "{report:?}");
    assert_eq!(
        report.force_settled_attempts,
        vec!["attempt-task-in-flight".to_owned()],
        "the loss is named, never a bare count: {report:?}"
    );
    assert_eq!(report.force_settled, 1, "{report:?}");
    assert_eq!(report.verdict(), "forced", "{report:?}");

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

    // (c) nothing is left running or unknown, and the settled work is named.
    assert_eq!(registry.active_count(), 0);
    assert_eq!(report.still_running, 0, "{report:?}");
    assert_eq!(report.running_at_start, 1, "{report:?}");
    assert!(report.quiesced, "{report:?}");

    // The restart record a successor reads names the plan, not `crash`, and names
    // the attempt it settled.
    let durable = registry.last_drain_report().expect("drain recorded");
    assert_eq!(durable["verdict"], json!("forced"));
    assert_eq!(durable["cause"], json!("planned_restart"));
    assert_eq!(
        durable["forceSettledAttempts"],
        json!(["attempt-task-in-flight"])
    );
    assert_eq!(durable["forceSettled"], json!(1));
    assert_eq!(durable["stillRunning"], json!(0));
}

/// An attempt that reported a resumable boundary is never settled by the stop: the
/// successor resumes it from that boundary, and the record names it instead of
/// counting it as a loss.
#[test]
fn an_attempt_at_a_resumable_boundary_is_left_for_the_successor() {
    let registry = ActiveTurnRegistry::new();
    let (cancel, attempt) = spawn_running_attempt(&registry, "task-checkpointed");
    assert!(registry.mark_resumable_boundary("task-checkpointed", "attempt-task-checkpointed"));

    let report = drain_for_planned_restart(&registry);

    assert_eq!(
        report.resumable,
        vec!["attempt-task-checkpointed".to_owned()],
        "{report:?}"
    );
    assert_eq!(report.force_settled, 0, "{report:?}");
    assert_eq!(report.verdict(), "resumable", "{report:?}");
    assert_eq!(report.still_running, 1, "{report:?}");
    assert!(
        cancel.reason().is_none(),
        "the stop must not cancel work it can resume: {:?}",
        cancel.reason()
    );
    let settle = StopAttribution::new(PLANNED_RESTART_STOP, RestartLookup::RecordMissing, true)
        .expect("a planned stop is nameable");
    registry.cancel_all_for_stop(&settle);
    assert_eq!(
        attempt.join().unwrap().as_deref(),
        Some(PLANNED_RESTART_STOP),
        "the process exit settles it, and the reason is the stop's own"
    );
    assert_eq!(registry.active_count(), 0);
}

/// A stop that is not a restart never names one — even when the supervisor's own
/// record still carries the restart it performed a moment ago — and an attempt a
/// tool cancelled keeps the tool's cause when the restart's cancel races it on
/// the same attempt.
#[test]
fn a_stop_that_is_not_a_restart_never_borrows_the_restarts_identity() {
    use tofu_core_rs::engine::restart_drain::{restart_identity_for_stop, StopKind};
    use tofu_core_rs::engine::stop_attribution::RestartIdentity;

    let named = || {
        RestartLookup::Named(
            RestartIdentity::from_last_restart(&json!({
                "restartId": "restart-7",
                "source": "restart",
                "cause": "restart",
            }))
            .expect("the supervisor minted this restart"),
        )
    };

    // (a) the gate: only a stop the process observed as a planned restart looks
    //     for one. A stale supervisor record cannot leak onto a person's stop,
    //     because the record is not even consulted.
    let mut consulted = false;
    assert_eq!(
        restart_identity_for_stop(StopKind::PlannedRestart, || {
            consulted = true;
            named()
        }),
        named()
    );
    assert!(consulted, "a planned restart must look for its identity");
    for stop in [StopKind::OperatorStop, StopKind::Unobserved] {
        let mut consulted = false;
        assert_eq!(
            restart_identity_for_stop(stop, || {
                consulted = true;
                named()
            }),
            RestartLookup::NoRestart
        );
        assert!(
            !consulted,
            "{stop:?} must not consult a restart record at all"
        );
        let line = StopAttribution::new(stop.reason(), RestartLookup::NoRestart, false)
            .expect("a classified stop has a closed-set cause")
            .render();
        assert!(line.contains("restart=none"), "{line}");
        assert!(!line.contains("restart-7"), "{line}");
    }

    // (b) the race: a tool cancels one attempt, then the restart's cancel arrives
    //     for the attempts still in flight. The first reason wins on the token,
    //     and the attempt the tool cancelled is never re-labelled as the restart's.
    let registry = ActiveTurnRegistry::new();
    let (tool_cancel, tool_attempt) = spawn_running_attempt(&registry, "task-tool-cancel");
    let (_restart_cancel, restart_attempt) =
        spawn_running_attempt(&registry, "task-restart-cancel");
    assert!(
        registry.cancel_task("task-tool-cancel", "cancel_project_work"),
        "the tool's cancel reached the attempt first"
    );

    // Exactly the order the drain uses: record the stop's attribution, then
    // cancel everything still registered with it.
    let attribution = StopAttribution::new(PLANNED_RESTART, named(), true).unwrap();
    registry.record_stop_attribution(&attribution);
    registry.cancel_all_for_stop(&attribution);

    assert_eq!(
        tool_cancel.reason().as_deref(),
        Some("cancel_project_work"),
        "the tool's cause is the attempt's own cause"
    );
    assert_eq!(
        registry.stop_attribution_for("task-tool-cancel", "cancel_project_work"),
        None,
        "a tool-cancelled attempt must not borrow the restart's identity"
    );
    assert_eq!(
        registry
            .stop_attribution_for("task-restart-cancel", PLANNED_RESTART)
            .expect("the restart cancelled this attempt")
            .render(),
        "cancelled (planned_restart) by restart=restart-7 actor=restart cause=restart \
         passed-by=supervisor_record forced=true"
    );
    assert_eq!(
        tool_attempt.join().unwrap().as_deref(),
        Some("cancel_project_work")
    );
    assert_eq!(
        restart_attempt.join().unwrap().as_deref(),
        Some(PLANNED_RESTART)
    );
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

// ─── the records, as the two writers publish them ────────────────────────────

/// The record the engine publishes for itself (`--state-file`). The manager
/// prepublishes it before `exec` (`packages/tofu-manager/src/resident.rs`, the
/// execution branch of `spawn_prepublished`) and the engine preserves those keys
/// when it publishes its own state, so this is the key list a running engine's
/// record carries.
fn engine_state_record(manager_pid: u64, project: &str) -> Value {
    json!({
        "format": "tofu.execution-service/v1",
        "host": "build-host",
        "projectPath": project,
        "serviceId": "execution-service:restart-check",
        "pid": 9001,
        "processStartTime": 4_242_424,
        "managerPid": manager_pid,
        "managerStartTime": 45_687,
        "managerControl": {"fd": 7, "device": 65_537, "inode": 1_234_567},
        "implementation": "rust",
        "plan": {"dataRoot": "/tmp/project/data", "binarySha256": "c6b4"},
        "state": "starting",
    })
}

/// The manager's own state record (`data/server-manager-state.json`), as
/// `LifecycleManager` keeps it: `default_state`'s key list plus the
/// `lastRestart` the restart path mints before it stops the engine it is
/// replacing (`restart_identity`, `source`, `cause`, preparation phase).
fn manager_state_record(project: &str, restart_id: &str, outcome: &str) -> Value {
    let mut state = Map::new();
    state.insert("version".into(), json!(1));
    state.insert("projectPath".into(), json!(project));
    state.insert("desired".into(), json!("running"));
    state.insert("observed".into(), json!("running"));
    state.insert("worker".into(), json!({"pid": 9001, "ready": true}));
    state.insert("serverArgs".into(), json!([]));
    state.insert("serverEnv".into(), json!({}));
    state.insert("serverEnvOverrides".into(), json!({}));
    state.insert("port".into(), json!(8790));
    state.insert("restartCount".into(), json!(7));
    state.insert(
        "lastRestart".into(),
        json!({
            "source": "application-restart",
            "outcome": outcome,
            "restartId": restart_id,
            "cause": "restart",
            "startedAt": 1_797_165_756.016_7,
            "requestedAt": 1_797_165_756.016_7,
            "uncleanCloses": [],
            "preparation": {"phase": "checking", "elapsedSeconds": 0, "updatedAt": 1_797_165_756.02},
        }),
    );
    state.insert("lastTransitionAt".into(), json!(1_797_165_756.02));
    state.insert("launchSource".into(), json!("application-restart"));
    state.insert("updatedAt".into(), json!(1_797_165_756.02));
    Value::Object(state)
}

fn scratch_data_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "tofu-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write_record(path: &Path, record: &Value) {
    std::fs::write(path, serde_json::to_vec_pretty(record).unwrap()).unwrap();
}

/// The engine's own wiring for a stop's restart identity: the same call
/// `engine::serve`'s `stop_identity` makes, from the same `--state-file`,
/// `--data-root` and `--manager-pid` (both records in one directory here).
fn engine_restart_lookup(data_root: &Path, manager_pid: u32) -> RestartLookup {
    RestartLookup::from_paths(
        Some(&data_root.join("execution-service.json")),
        Some(data_root),
        Some(manager_pid),
    )
}

/// The same call with the runtime root relocated (`TOFU_DATA_DIR`): the process
/// record stays beside the checkout, the manager keeps its record in the data
/// root the engine was given as `--data-root`.
fn relocated_restart_lookup(
    checkout_data: &Path,
    runtime_data: &Path,
    manager_pid: u32,
) -> RestartLookup {
    RestartLookup::from_paths(
        Some(&checkout_data.join("execution-service.json")),
        Some(runtime_data),
        Some(manager_pid),
    )
}

fn engine_settlement_line(data_root: &Path, manager_pid: u32) -> String {
    settlement_line(engine_restart_lookup(data_root, manager_pid))
}

fn settlement_line(lookup: RestartLookup) -> String {
    StopAttribution::new(PLANNED_RESTART, lookup, true)
        .expect("planned_restart is a stop cause")
        .render()
}

/// A restart that settles a Worker's attempt must name *that* restart in the
/// Worker's settlement — the supervisor mints the id, the engine reads it, and
/// neither invents it.
#[test]
fn the_settlement_of_an_attempt_a_restart_settled_names_that_restart() {
    let manager_pid = 3683;
    let project = "/tmp/project";
    let restart_id = "restart:1797165756.907330:3683";
    let data_root = scratch_data_root("restart-identity");

    write_record(
        &data_root.join("execution-service.json"),
        &engine_state_record(manager_pid, project),
    );
    write_record(
        &data_root.join("server-manager-state.json"),
        &manager_state_record(project, restart_id, "started"),
    );

    let line = engine_settlement_line(&data_root, manager_pid as u32);
    assert_eq!(
        line,
        format!(
            "cancelled (planned_restart) by restart={restart_id} actor=application-restart \
             cause=restart passed-by=supervisor_record forced=true"
        ),
        "the settlement must name the restart the supervisor minted"
    );

    // The same two records, once the restart is over: a later stop must not
    // credit the attempt to a restart that already finished.
    write_record(
        &data_root.join("server-manager-state.json"),
        &manager_state_record(project, restart_id, "completed"),
    );
    assert_eq!(
        engine_settlement_line(&data_root, manager_pid as u32),
        "cancelled (planned_restart) by restart=unverified forced=true",
        "a finished restart is not the restart stopping this process"
    );

    // No records at all: the engine says it looked and found nothing, instead of
    // printing the old conclusion (`not-passed`).
    let empty_root = scratch_data_root("restart-identity-absent");
    assert_eq!(
        engine_settlement_line(&empty_root, manager_pid as u32),
        "cancelled (planned_restart) by restart=record-missing forced=true"
    );
    drop(std::fs::remove_dir_all(&empty_root));

    // A record written by another manager is another restart: never borrowed.
    write_record(
        &data_root.join("server-manager-state.json"),
        &manager_state_record(project, restart_id, "started"),
    );
    write_record(
        &data_root.join("execution-service.json"),
        &engine_state_record(manager_pid + 1, project),
    );
    assert_eq!(
        engine_settlement_line(&data_root, manager_pid as u32),
        "cancelled (planned_restart) by restart=unverified forced=true"
    );
    let _ = std::fs::remove_dir_all(&data_root);
}

/// A relocated runtime root (`TOFU_DATA_DIR` → `datapaths::runtime_base` outside
/// the checkout) keeps the manager's `server-manager-state.json` in `--data-root`
/// while `--state-file` stays beside the checkout. The settlement must read the
/// manager's record where the manager really writes it — and must not shop
/// between the two directories for a record it likes better.
#[test]
fn the_settlement_finds_the_restart_when_the_runtime_root_is_relocated() {
    let manager_pid = 3683;
    let project = "/tmp/project";
    let restart_id = "restart:1797165756.907330:3683";
    let checkout_data = scratch_data_root("restart-relocated-checkout");
    let runtime_data = scratch_data_root("restart-relocated-runtime");
    write_record(
        &checkout_data.join("execution-service.json"),
        &engine_state_record(manager_pid, project),
    );

    // The restart the manager minted, in the data root it really uses.
    write_record(
        &runtime_data.join("server-manager-state.json"),
        &manager_state_record(project, restart_id, "started"),
    );
    assert_eq!(
        settlement_line(relocated_restart_lookup(
            &checkout_data,
            &runtime_data,
            manager_pid as u32,
        )),
        format!(
            "cancelled (planned_restart) by restart={restart_id} actor=application-restart \
             cause=restart passed-by=supervisor_record forced=true"
        ),
        "the restart the manager minted in its own data root must be named"
    );

    // A record in the data root that is not this process's restart is not
    // skipped in favour of a nicer one beside `--state-file`: the first record
    // that exists is the one read, and it is reported as it is.
    write_record(
        &runtime_data.join("server-manager-state.json"),
        &manager_state_record(project, restart_id, "completed"),
    );
    write_record(
        &checkout_data.join("server-manager-state.json"),
        &manager_state_record(project, restart_id, "started"),
    );
    assert_eq!(
        settlement_line(relocated_restart_lookup(
            &checkout_data,
            &runtime_data,
            manager_pid as u32,
        )),
        "cancelled (planned_restart) by restart=unverified forced=true",
        "a lookup must not shop between records until one names a restart"
    );

    // With no restart record anywhere, the engine still says it looked and
    // found none instead of naming one from the other directory.
    drop(std::fs::remove_file(
        checkout_data.join("server-manager-state.json"),
    ));
    drop(std::fs::remove_file(
        runtime_data.join("server-manager-state.json"),
    ));
    assert_eq!(
        settlement_line(relocated_restart_lookup(
            &checkout_data,
            &runtime_data,
            manager_pid as u32,
        )),
        "cancelled (planned_restart) by restart=record-missing forced=true"
    );
    let _ = std::fs::remove_dir_all(&checkout_data);
    let _ = std::fs::remove_dir_all(&runtime_data);
}

#[test]
fn cooperative_drain_waits_for_boundary_and_only_cancels_unmarked_attempts() {
    use std::sync::Arc;
    use tofu_core_rs::engine::restart_drain::{drain_for_stop_with_grace, StopKind};

    let registry = ActiveTurnRegistry::new();
    let cancel_a = CancelToken::new();
    let guard_a = registry
        .register(registration("task-cooperative", &cancel_a))
        .unwrap();
    let (cancel_b, handle_b) = spawn_running_attempt(&registry, "task-wedged");

    // Keep A live through escalation, then let both turns unwind before the report.
    let (release_a, released) = std::sync::mpsc::channel();
    let _on_escalation = cancel_b.on_cancel(move || {
        let _ = release_a.send(());
    });
    let reg_a = Arc::clone(&registry);
    let handle_a = std::thread::spawn(move || {
        while !reg_a.is_quiescing() {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(reg_a.mark_resumable_boundary("task-cooperative", "attempt-task-cooperative"));
        released.recv().unwrap();
        drop(guard_a);
    });

    let report = drain_for_stop_with_grace(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_millis(80),
        Duration::from_secs(2),
    );
    assert_eq!(report.resumable, vec!["attempt-task-cooperative"]);
    assert_eq!(report.force_settled_attempts, vec!["attempt-task-wedged"]);
    assert_eq!(report.still_running, 0, "{report:?}");
    assert!(
        cancel_a.reason().is_none(),
        "marked-resumable attempt must never be force-cancelled: {:?}",
        cancel_a.reason()
    );
    assert_eq!(cancel_b.reason().as_deref(), Some(PLANNED_RESTART));
    assert_eq!(handle_b.join().unwrap().as_deref(), Some(PLANNED_RESTART));
    handle_a.join().unwrap();
}

#[test]
fn cooperative_boundary_does_not_end_unwind_while_the_guard_is_held() {
    use tofu_core_rs::engine::restart_drain::{drain_for_stop_with_grace, StopKind};

    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let guard = registry
        .register(registration("task-yield", &cancel))
        .unwrap();
    // The shutdown hook can quiesce before the serving loop enters the drain.
    // Hold the worker between its checkpoint and guard drop for the entire wait.
    registry.begin_quiesce();
    assert!(registry.mark_resumable_boundary("task-yield", "attempt-task-yield"));
    let unwind_wait = Duration::from_millis(40);
    let report = drain_for_stop_with_grace(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_secs(5),
        unwind_wait,
    );
    assert!(
        Duration::from_millis(report.waited_ms) >= unwind_wait,
        "{report:?}"
    );
    assert_eq!(report.still_running, 1);
    assert!(!report.clean());
    assert_eq!(report.resumable, vec!["attempt-task-yield"]);
    assert_eq!(report.force_settled, 0);
    assert!(cancel.reason().is_none());
    drop(guard);
}

#[test]
fn cooperative_drain_completes_cleanly_when_all_attempts_yield_and_bounds_stuck_unwind() {
    use std::sync::Arc;
    use tofu_core_rs::engine::restart_drain::{drain_for_stop_with_grace, StopKind};

    let registry = ActiveTurnRegistry::new();
    let cancel_a = CancelToken::new();
    let guard_a = registry
        .register(registration("task-yield", &cancel_a))
        .unwrap();
    let reg_a = Arc::clone(&registry);
    let handle_a = std::thread::spawn(move || {
        while !reg_a.is_quiescing() {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(reg_a.mark_resumable_boundary("task-yield", "attempt-task-yield"));
        drop(guard_a);
    });

    let started = Instant::now();
    let report = drain_for_stop_with_grace(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_secs(5),
        Duration::from_secs(5),
    );
    handle_a.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "drain must wake immediately once all attempts yield: {:?}",
        started.elapsed()
    );
    assert_eq!(report.force_settled, 0);
    assert_eq!(report.resumable, vec!["attempt-task-yield"]);
    assert_eq!(report.verdict(), "resumable");
    assert!(report.clean(), "{report:?}");

    // Unmarked attempt that ignores cancel is still bounded by `unwind_wait`.
    let stuck_registry = ActiveTurnRegistry::new();
    let stuck_cancel = CancelToken::new();
    let _stuck_guard = stuck_registry
        .register(registration("task-stuck", &stuck_cancel))
        .unwrap();
    let started = Instant::now();
    let stuck_report = drain_for_stop_with_grace(
        &stuck_registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_millis(15),
        Duration::from_millis(40),
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        stuck_report.force_settled_attempts,
        vec!["attempt-task-stuck"]
    );
    assert_eq!(stuck_report.still_running, 1);
    assert_eq!(stuck_cancel.reason().as_deref(), Some(PLANNED_RESTART));
}
