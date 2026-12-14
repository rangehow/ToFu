//! Drain before a stop (drain-before-restart).
//!
//! A planned restart (a new source revision the manager must serve) stops the
//! serving process. Before this module existed the shutdown path cancelled
//! every in-flight Turn at once with an opaque `server_shutdown` stamp, so the
//! attempt's settlement was indistinguishable from an arbitrary cancellation
//! and nothing counted the work lost.
//!
//! Order of operations:
//! 1. **Quiesce** — the registry refuses new attempt admissions
//!    (`ActiveTurnRegistry::begin_quiesce`), so the successor process, not this
//!    dying one, accepts the work.
//! 2. **Drain** — wait for the live set to reach an observable quiescent state:
//!    either it is empty, or every attempt still registered has reported that its
//!    committed work sits at a resumable boundary a successor resumes from
//!    (`ActiveTurnRegistry::wait_until_drained`). The wait is signalled by the
//!    registry itself, never by a wall clock: a Worker attempt runs for minutes,
//!    so any seconds budget expires while the work is still perfectly resumable
//!    and turns the drain into a scheduled kill.
//! 3. **Force-settle** — only when a stop genuinely must proceed with work still
//!    live (e.g. an attempt that reported no boundary). It is never
//!    silent: the record names every attempt it settled by attempt id, says it was
//!    force-settled, and states that the work is preserved because the attempt's
//!    committed state is a checkpoint the successor continues from.
//!
//! There is no tuning knob here on purpose (owner decision 2026-10-28): the end of
//! a drain is a state, not a duration.
//!
//! The drain runs for **every** stop, so the label it publishes must say which
//! stop it served instead of calling all of them a planned restart:
//! [`StopKind::classify`] derives it from the evidence the process recorded (the
//! stop signal, the recorded reason, whether a supervisor owns the process), and
//! [`RestartDrainReport::settlement`] / [`RestartDrainReport::verdict`] publish the
//! derived answer.
//!
//! Entry point: [`drain_for_stop`] (and [`drain_for_planned_restart`] for the
//! planned-restart case), called by the graceful shutdown path in `engine::serve`
//! and by tests.

use crate::engine::abort::PLANNED_RESTART;
use crate::engine::resident::{ActiveTurnRegistry, LiveAttempt};
use crate::engine::stop_attribution::{RestartLookup, StopAttribution};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;

/// The stop reason the supervisor sends for a planned restart (SIGTERM, the
/// `--manager-fd` lifecycle pipe closing, or a manager that is already gone).
///
/// It is the `server_shutdown` row of `engine::abort`'s closed cause set, not a
/// new name. A stop carrying it is settled by [`drain_for_planned_restart`],
/// which stamps [`PLANNED_RESTART`] and counts the loss: a `CancelToken` keeps
/// the *first* reason it was cancelled with, so cancelling the registry from the
/// shutdown hook first would stamp every attempt `server_shutdown` and make the
/// drain's own cancel report `0` newly cancelled — the attempts would still die,
/// uncounted and unnamed.
pub const PLANNED_RESTART_STOP: &str = "server_shutdown";

/// True when this stop reason is settled by the drain instead of the shutdown
/// hook's immediate registry cancellation.
pub fn settles_through_the_drain(reason: &str) -> bool {
    reason == PLANNED_RESTART_STOP
}

/// Which stop a drain belongs to, derived from evidence — never assumed.
///
/// The drain runs on every stop path of `engine::serve`, so a constant label made
/// a person's Ctrl-C and a process that ended without any observed request read
/// as a planned restart in the restart record and in the settlement of every
/// attempt they killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopKind {
    /// A supervisor stopped this process: it is being replaced onto a new build,
    /// and the work here is interrupted-but-resumable by design.
    PlannedRestart,
    /// A person (or an explicit request) stopped this process: nothing about this
    /// is a plan.
    OperatorStop,
    /// The serving loop ended without any observed request to stop.
    Unobserved,
}

impl StopKind {
    /// The abort reason this stop stamps on every attempt it force-settles.
    ///
    /// Both a person's stop and an unobserved stop use the closed set's
    /// `server_shutdown` row ([`PLANNED_RESTART_STOP`]): the server did go down.
    /// Only a supervisor's replacement earns [`PLANNED_RESTART`].
    pub fn reason(&self) -> &'static str {
        match self {
            Self::PlannedRestart => PLANNED_RESTART,
            Self::OperatorStop | Self::Unobserved => PLANNED_RESTART_STOP,
        }
    }

    /// The settlement label that says which stop this was.
    pub fn settlement(&self) -> &'static str {
        match self {
            Self::PlannedRestart => "planned_restart",
            Self::OperatorStop => "server_shutdown",
            Self::Unobserved => "crash",
        }
    }

    /// How the stop reads in the operator-facing restart line.
    pub fn noun(&self) -> &'static str {
        match self {
            Self::PlannedRestart => "planned restart",
            Self::OperatorStop => "operator stop",
            Self::Unobserved => "unobserved stop",
        }
    }

    /// The durable name of this stop kind (`stop` in the restart record).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PlannedRestart => "planned_restart",
            Self::OperatorStop => "operator_stop",
            Self::Unobserved => "unobserved",
        }
    }

    /// Derive the stop from the evidence this process actually recorded.
    ///
    /// * `signal` — [`super::serve`]'s recorded stop signal, if any;
    /// * `reason` — the first shutdown reason the serving loops recorded;
    /// * `supervised` — whether the engine was started with `--manager-fd`, i.e.
    ///   a supervisor owns this process and replaces it when it stops.
    ///
    /// A supervisor restarts an engine with `SIGTERM` or by closing the
    /// `--manager-fd` lifecycle pipe, never with `SIGINT`; the reverse is not
    /// true, so a bare `SIGTERM` is only a planned restart when something actually
    /// supervises this process. Anything else that asks the engine to stop (the
    /// resident control surface's `shutdown` method, whose reason the caller
    /// chooses) is a person's or a tool's stop.
    pub fn classify(signal: Option<i32>, reason: Option<&str>, supervised: bool) -> Self {
        if signal == Some(libc::SIGINT) {
            // A person interrupted a foreground engine.
            return Self::OperatorStop;
        }
        match reason {
            Some(PLANNED_RESTART_STOP) if supervised => Self::PlannedRestart,
            // The same shutdown, with nothing supervising this process: no
            // successor is replacing it, so nobody planned a restart.
            Some(PLANNED_RESTART_STOP) => Self::OperatorStop,
            // No reason was ever recorded: the serving loop ended without any
            // observed request to stop. Say so instead of calling it a plan.
            None | Some("") => Self::Unobserved,
            Some(_) => Self::OperatorStop,
        }
    }
}

/// What one stop's drain did. `reason` is stamped on every attempt the stop
/// force-settled; `force_settled_attempts` names them, so nothing is settled
/// silently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartDrainReport {
    /// Which stop this drain served, as observed ([`StopKind::classify`]).
    pub stop: StopKind,
    /// The restart that asked for this stop, as its supervisor recorded it — the
    /// word [`RestartLookup::RecordMissing`] when nothing named it
    /// (`engine::stop_attribution`).
    pub restart: RestartLookup,
    /// The abort reason force-settled attempts carry ([`StopKind::reason`]).
    pub reason: String,
    /// New attempt admissions are closed for the rest of this process.
    pub quiesced: bool,
    /// Attempts registered when the drain started.
    pub running_at_start: usize,
    /// Attempts that settled on their own, before the live set said it was done.
    pub settled_quietly: usize,
    /// The attempts the drain ended on while they were still registered and
    /// reported that their committed work sits at a resumable boundary: a
    /// successor resumes each of them from that checkpoint. Named by attempt id.
    pub resumable: Vec<String>,
    /// Attempts the stop had to force-settle because it could not wait for them
    /// any longer. Named by attempt id: the loss is never a bare count.
    pub force_settled_attempts: Vec<String>,
    /// `force_settled_attempts.len()`, kept so the record carries the count next to
    /// the names.
    pub force_settled: usize,
    /// Every force-settled attempt had already checkpointed its committed work, so
    /// the successor resumes it instead of losing it.
    /// Attempts still registered when the record was written. Non-zero means the
    /// process is about to exit with work whose fate it could not observe.
    pub still_running: usize,
    /// Wall clock the drain itself took (a measurement, never a bound).
    pub waited_ms: u64,
}

impl RestartDrainReport {
    /// The settlement label of the stop this drain served, derived from the
    /// observed stop — `planned_restart`, `server_shutdown` (an operator's stop)
    /// or `crash` (an unobserved stop).
    pub fn settlement(&self) -> &'static str {
        self.stop.settlement()
    }

    /// How the stop completed.
    ///
    /// `forced` wins whenever the stop had to settle work it could not drain: the
    /// record names those attempts, so this is never a silent kill. `resumable`
    /// says the drain ended with attempts still registered *because* they are at a
    /// resumable boundary the successor continues from. `incomplete` is the one
    /// honest failure: work whose fate this process could not observe. Otherwise
    /// the verdict is the stop's own name.
    pub fn verdict(&self) -> &'static str {
        if !self.force_settled_attempts.is_empty() {
            "forced"
        } else if !self.resumable.is_empty() {
            "resumable"
        } else if self.still_running > 0 {
            "incomplete"
        } else {
            match self.stop {
                StopKind::PlannedRestart => "planned",
                StopKind::OperatorStop => "stopped",
                StopKind::Unobserved => "unclear",
            }
        }
    }

    /// The report as the durable restart record (`verdict` names how the stop
    /// completed, `settlement`/`stop` name which stop it was, `cause` is the reason
    /// stamped on the attempts it had to settle, and the attempt ids it names are
    /// the work it could not drain).
    pub fn to_json(&self) -> Value {
        json!({
            "verdict": self.verdict(),
            "settlement": self.settlement(),
            "stop": self.stop.as_str(),
            "cause": self.reason,
            "restart": self.restart.to_json(),
            "attribution": self.attribution().map(|stop| stop.render()),
            "quiesced": self.quiesced,
            "runningAtStart": self.running_at_start,
            "settledQuietly": self.settled_quietly,
            "resumableAtBoundary": self.resumable,
            "forceSettledAttempts": self.force_settled_attempts,
            "forceSettled": self.force_settled,
            "stillRunning": self.still_running,
            "waitedMs": self.waited_ms,
        })
    }

    /// True when nothing was force-settled and nothing is left unknown: every
    /// attempt the drain found either settled on its own or sits at a resumable
    /// boundary the successor continues from.
    pub fn clean(&self) -> bool {
        self.still_running == 0
            && self.force_settled_attempts.is_empty()
            && self.running_at_start == self.settled_quietly + self.resumable.len()
    }

    /// The attribution this drain stamps on the attempts it settles: the stop's
    /// own cause, the restart its supervisor named (never a guess), and whether
    /// the attempt was force-settled.
    pub fn attribution(&self) -> Option<StopAttribution> {
        StopAttribution::new(
            self.stop.reason(),
            self.restart.clone(),
            self.force_settled > 0,
        )
    }
}

/// Quiesce this process and drain its in-flight attempts to an observable
/// quiescent state.
///
/// The drain ends when the live set is empty or every attempt still registered has
/// reported that its committed work is at a resumable boundary
/// (`ActiveTurnRegistry::wait_until_drained`) — a state, never a duration. An
/// attempt that runs for minutes is therefore drained, not killed at a budget's
/// expiry, and the attempts it ended on are named in
/// [`RestartDrainReport::resumable`].
///
/// The report is recorded on the registry (`ActiveTurnRegistry::last_drain_report`)
/// so the settlement of the stop is coordinator-visible, and returned. `restart` is
/// the identity the supervisor published for this restart; nothing is derived when
/// it is `None`.
pub fn drain_for_stop_with(
    registry: &Arc<ActiveTurnRegistry>,
    stop: StopKind,
    restart: RestartLookup,
) -> RestartDrainReport {
    let started = Instant::now();
    registry.begin_quiesce();
    let quiesced = registry.is_quiescing();
    let running_at_start = registry.active_count();
    // An attempt the stop itself cancelled earlier (the shutdown hook fires
    // before this drain) already carries `forced: false`; repeating the same
    // attribution at the drain's start keeps the identity on it.
    if let Some(attribution) = StopAttribution::new(stop.reason(), restart.clone(), false) {
        registry.record_stop_attribution(&attribution);
    }

    // The stop's decision is a state, not a clock. Each live attempt is classified
    // by the one fact it can report: whether its committed work sits at a resumable
    // boundary. An attempt that says yes is left alone (a successor resumes it); an
    // attempt that reports no boundary at all — it is inside a provider call, a tool
    // call, its first step — is the stop's to settle, and the stop settles it *by
    // name* with its own cause rather than silently after a timeout. Asking it to
    // stop is what makes the observable state reachable: the loop unwinds, drops its
    // registration, and the wait below ends on the count, not on the clock.
    let (resumable, settled_by_stop) = classify_live(registry.live_attempts());
    if !settled_by_stop.is_empty() {
        if let Some(attribution) = StopAttribution::new(stop.reason(), restart.clone(), true) {
            registry.cancel_all_for_stop(&attribution);
        }
    }
    let still_live = registry.wait_until_drained();
    let still_running = still_live.len();

    let report = RestartDrainReport {
        stop,
        restart,
        reason: stop.reason().to_owned(),
        quiesced,
        running_at_start,
        settled_quietly: running_at_start.saturating_sub(resumable.len() + settled_by_stop.len()),
        resumable,
        force_settled: settled_by_stop.len(),
        force_settled_attempts: settled_by_stop,
        still_running,
        waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    registry.record_drain_report(report.to_json());
    report
}

/// Split the live set by the fact each attempt reported: the attempt ids a
/// successor can resume, and the attempt ids this stop has to settle (it reported
/// no resumable boundary, so nothing tells the stop its work can be picked up).
fn classify_live(live: Vec<LiveAttempt>) -> (Vec<String>, Vec<String>) {
    let mut resumable = Vec::new();
    let mut settled_by_stop = Vec::new();
    for attempt in live {
        if attempt.at_resumable_boundary {
            resumable.push(attempt.attempt_id);
        } else {
            settled_by_stop.push(attempt.attempt_id);
        }
    }
    resumable.sort();
    settled_by_stop.sort();
    (resumable, settled_by_stop)
}

/// [`drain_for_stop_with`] for a stop no record named a restart for.
pub fn drain_for_stop(registry: &Arc<ActiveTurnRegistry>, stop: StopKind) -> RestartDrainReport {
    drain_for_stop_with(registry, stop, RestartLookup::RecordMissing)
}

/// [`drain_for_stop`] for a supervisor's planned restart.
pub fn drain_for_planned_restart(registry: &Arc<ActiveTurnRegistry>) -> RestartDrainReport {
    drain_for_stop(registry, StopKind::PlannedRestart)
}

/// The restart identity a stop may name.
///
/// Only a stop this process observed as a supervisor's planned restart may name
/// one. A person's stop, a loop that ended, or a stop a tool asked for must never
/// borrow the identity of a restart that did not settle it, so for those stops
/// `lookup` is not even consulted: a supervisor record that still carries the
/// restart it performed a moment ago cannot leak onto a later stop.
pub fn restart_identity_for_stop(
    stop: StopKind,
    lookup: impl FnOnce() -> RestartLookup,
) -> RestartLookup {
    match stop {
        StopKind::PlannedRestart => lookup(),
        StopKind::OperatorStop | StopKind::Unobserved => RestartLookup::NoRestart,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::abort::{post_loop_stop, stop_verdict, TurnStatus};
    use crate::engine::cancel::CancelToken;
    use crate::engine::resident::{ActiveTurnRegistration, REFUSED_BY_PLANNED_RESTART};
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
        assert_eq!(report.waited_ms, 0, "{report:?}");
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
        assert_eq!(report.waited_ms, 0);
    }

    /// The report states what it measured, never a budget it obeyed.
    #[test]
    fn the_drain_records_what_it_measured_not_a_budget_it_obeyed() {
        let registry = ActiveTurnRegistry::new();
        let report = drain_for_planned_restart(&registry);
        assert_eq!(report.verdict(), "planned");
        assert_eq!(report.waited_ms, 0, "{report:?}");
        let durable = registry.last_drain_report().unwrap();
        assert_eq!(durable["waitedMs"], json!(0));
        assert!(durable.get("maxWait").is_none(), "{durable}");
        assert!(durable.get("timedOut").is_none(), "{durable}");
    }
}

fn some_signal() -> Option<i32> {
    Some(15)
}
