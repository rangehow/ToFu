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
//!    live ([`force_settle_for_stop`], e.g. an operator's escalation). It is never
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
use crate::engine::resident::ActiveTurnRegistry;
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
    pub checkpoint_preserved: bool,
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
            "checkpointPreserved": self.checkpoint_preserved,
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

    // The observable end state: empty, or every remaining attempt resumable.
    let live = registry.wait_until_drained();
    let mut resumable: Vec<String> = live
        .iter()
        .filter(|attempt| attempt.at_resumable_boundary)
        .map(|attempt| attempt.attempt_id.clone())
        .collect();
    resumable.sort();

    let report = RestartDrainReport {
        stop,
        restart,
        reason: stop.reason().to_owned(),
        quiesced,
        running_at_start,
        settled_quietly: running_at_start.saturating_sub(resumable.len()),
        resumable,
        force_settled_attempts: Vec::new(),
        force_settled: 0,
        checkpoint_preserved: false,
        still_running: live.len(),
        waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    registry.record_drain_report(report.to_json());
    report
}

/// [`drain_for_stop_with`] for a stop no record named a restart for.
pub fn drain_for_stop(registry: &Arc<ActiveTurnRegistry>, stop: StopKind) -> RestartDrainReport {
    drain_for_stop_with(registry, stop, RestartLookup::RecordMissing)
}

/// [`drain_for_stop`] for a supervisor's planned restart.
pub fn drain_for_planned_restart(registry: &Arc<ActiveTurnRegistry>) -> RestartDrainReport {
    drain_for_stop(registry, StopKind::PlannedRestart)
}

/// Settle attempts a stop could not wait for, and say exactly which ones.
///
/// A stop sometimes must proceed with work still live: a person's escalation, or a
/// supervision whose successor is already booting. This is the only path that
/// settles work the drain did not observe finishing, and it is never silent — the
/// record names every attempt by attempt id, marks them force-settled, and states
/// whether their committed work survives (an attempt at a resumable boundary is
/// continued by the successor from its checkpoint; one that never reported a
/// boundary is work this stop could not confirm, which the verdict says too).
///
/// It ends on the same observable state as the drain: the live set emptying as the
/// cancelled loops unwind and drop their registration guards.
pub fn force_settle_for_stop(
    registry: &Arc<ActiveTurnRegistry>,
    mut report: RestartDrainReport,
) -> RestartDrainReport {
    let started = Instant::now();
    let live = registry.live_attempts();
    if !live.is_empty() {
        // The attempts are counted by the registry, not by the tokens this one
        // cancel newly fired: a token cancelled earlier by any other stop keeps its
        // first reason, and `cancel_all` would report `0` for it while the work
        // still ended here.
        let mut named: Vec<String> = live
            .iter()
            .map(|attempt| attempt.attempt_id.clone())
            .collect();
        named.sort();
        report.checkpoint_preserved = live.iter().all(|attempt| attempt.at_resumable_boundary);
        report.force_settled_attempts = named;
        report.force_settled = report.force_settled_attempts.len();
        // Explicit cause naming this stop, never an opaque abort — and stamped on
        // each attempt it settles, with `forced: true` and the restart identity.
        match StopAttribution::new(report.stop.reason(), report.restart.clone(), true) {
            Some(attribution) => {
                registry.cancel_all_for_stop(&attribution);
            }
            None => {
                registry.cancel_all(report.stop.reason());
            }
        }
        // The cancelled loops unwind and drop their guards: wait for that, not for
        // a grace period, so `stillRunning` states what is really left.
        report.still_running = registry.wait_until_empty();
    }
    report.settled_quietly = report
        .running_at_start
        .saturating_sub(report.force_settled + report.still_running);
    report.waited_ms = report
        .waited_ms
        .saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    registry.record_drain_report(report.to_json());
    report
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

    /// The drain ends on the observable state, not on a clock: an attempt that is
    /// still live is drained, and an attempt that reported a resumable boundary is
    /// the state the drain is allowed to end on. Nothing is force-settled, no token
    /// is fired, and the record names the attempt the successor must resume.
    #[test]
    fn a_live_attempt_at_a_resumable_boundary_is_drained_not_force_settled() {
        let registry = ActiveTurnRegistry::new();
        let (cancel, attempt) = spawn_running_attempt(&registry, "task-long-turn");
        // The Worker attempt reported that its committed work is checkpointed: a
        // successor resumes it from there, so nothing about this attempt is lost
        // by letting the restart proceed.
        assert!(registry.mark_resumable_boundary("task-long-turn", "attempt-task-long-turn"));
        let started = Instant::now();
        let report = drain_for_planned_restart(&registry);
        let elapsed = started.elapsed();

        assert_eq!(
            report.force_settled, 0,
            "an attempt reached a resumable boundary, so the drain has nothing to \
             force-settle: {report:?}"
        );
        assert!(report.force_settled_attempts.is_empty(), "{report:?}");
        assert!(
            !cancel.is_cancelled(),
            "the drain killed a Worker attempt whose work was already resumable"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "the drain waited {elapsed:?}: it must end on the reported boundary, not \
             on a clock"
        );
        assert_eq!(
            report.resumable,
            vec!["attempt-task-long-turn".to_owned()],
            "the record names the attempt the successor must resume: {report:?}"
        );
        assert_eq!(report.still_running, 1, "{report:?}");
        assert_eq!(report.verdict(), "resumable", "{report:?}");
        assert_eq!(report.settlement(), "planned_restart");
        assert!(report.quiesced, "{report:?}");
        assert_eq!(report.settled_quietly, 0, "{report:?}");

        let durable = registry.last_drain_report().unwrap();
        assert_eq!(durable["verdict"], json!("resumable"));
        assert_eq!(
            durable["resumableAtBoundary"],
            json!(["attempt-task-long-turn"])
        );
        assert_eq!(durable["forceSettledAttempts"], json!([]));
        assert_eq!(durable["forceSettled"], json!(0));
        assert_eq!(durable["cause"], json!(PLANNED_RESTART));

        // The attempt keeps its own outcome: a resumed attempt continues from the
        // checkpoint it reported, so its token was never fired by the restart.
        registry.mark_resumable_boundary("task-long-turn", "attempt-task-long-turn");
        drop(attempt);
    }

    /// A drain with work that is NOT at a boundary waits for the work, and the work
    /// that settles late is drained quietly — never force-settled by a deadline.
    #[test]
    fn a_drain_waits_for_long_work_instead_of_killing_it_at_a_deadline() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let guard = registry
            .register(registration("task-slow", &cancel))
            .unwrap();
        let registry_bg = Arc::clone(&registry);
        let drain = std::thread::spawn(move || drain_for_planned_restart(&registry_bg));
        // The drain has quiesced and is waiting on the live set. Had it a budget, it
        // would have force-settled this attempt by now.
        registry.wait_until_stop_attribution();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            registry.active_count(),
            1,
            "the attempt must still be registered: the drain is waiting for it"
        );
        assert!(
            !cancel.is_cancelled(),
            "the drain force-settled a live attempt before it settled"
        );
        drop(guard);
        let report = drain.join().unwrap();

        assert_eq!(report.running_at_start, 1, "{report:?}");
        assert_eq!(report.settled_quietly, 1, "{report:?}");
        assert_eq!(report.force_settled, 0, "{report:?}");
        assert!(report.force_settled_attempts.is_empty(), "{report:?}");
        assert!(report.resumable.is_empty(), "{report:?}");
        assert_eq!(report.verdict(), "planned", "{report:?}");
        assert!(report.clean(), "{report:?}");
        assert_eq!(registry.active_count(), 0);
    }

    /// A stop that must proceed with work still live settles it by name: the record
    /// lists every attempt id, says it was force-settled, and states that the
    /// committed work survives because the attempt was at a resumable boundary (a
    /// resumed attempt continues from its checkpoint).
    #[test]
    fn forcing_a_stop_names_every_attempt_it_settles_and_keeps_their_work() {
        let registry = ActiveTurnRegistry::new();
        let (cancel, attempt) = spawn_running_attempt(&registry, "task-live");
        // The attempt checkpointed its work before the stop arrived.
        assert!(registry.mark_resumable_boundary("task-live", "attempt-task-live"));
        let report = drain_for_planned_restart(&registry);
        assert_eq!(
            report.resumable,
            vec!["attempt-task-live".to_owned()],
            "{report:?}"
        );

        // The stop cannot wait any longer: it settles the attempt — by name.
        let report = force_settle_for_stop(&registry, report);
        assert_eq!(
            report.force_settled_attempts,
            vec!["attempt-task-live".to_owned()],
            "the loss is named by attempt id, never a bare count: {report:?}"
        );
        assert_eq!(report.force_settled, 1, "{report:?}");
        assert!(
            report.checkpoint_preserved,
            "the settled attempt's committed work is a checkpoint the successor \
             resumes: {report:?}"
        );
        assert_eq!(report.still_running, 0, "{report:?}");
        assert_eq!(report.verdict(), "forced", "{report:?}");
        assert_eq!(report.reason, PLANNED_RESTART);

        // (a) the attempt's settlement names the stop, end to end.
        let recorded = attempt.join().unwrap();
        assert_eq!(recorded.as_deref(), Some(PLANNED_RESTART));
        let settlement = settlement_record(PLANNED_RESTART);
        assert_eq!(settlement["cause"], json!("server_restart"));
        assert_eq!(settlement["evidence"], json!("system_recovery"));
        assert_eq!(
            settlement["status"],
            json!(TurnStatus::Interrupted.as_str())
        );
        // (b) its own stamp says it was force-settled (which is why it is resumed
        // from its checkpoint instead of being retried from the start).
        let stamped = registry
            .stop_attribution_for("task-live", PLANNED_RESTART)
            .expect("the stop stamped this attempt");
        assert!(stamped.forced, "{stamped:?}");
        assert_eq!(stamped.cause, PLANNED_RESTART);
        // (c) the durable record names the attempt and preserves its work.
        let durable = registry.last_drain_report().unwrap();
        assert_eq!(durable["verdict"], json!("forced"));
        assert_eq!(
            durable["forceSettledAttempts"],
            json!(["attempt-task-live"])
        );
        assert_eq!(durable["checkpointPreserved"], json!(true));
        assert_eq!(durable["stillRunning"], json!(0));
        assert_eq!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
        assert_eq!(registry.active_count(), 0);
    }

    /// The identity a supervisor passed down reaches the attempt the stop
    /// force-settles: the attempt's own stamp carries the stop's cause, the restart
    /// that asked for it, and `forced: true`. Without the identity the same stamp
    /// says why no restart is named — the cause is never lost, and the restart is
    /// never invented.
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
        // The attempt reported a resumable boundary, so the drain may end on it; the
        // stop then proceeds and settles it by name.
        assert!(registry.mark_resumable_boundary("task-stamped", "attempt-task-stamped"));
        let report = drain_for_stop_with(
            &registry,
            StopKind::PlannedRestart,
            RestartLookup::Named(identity.clone()),
        );
        let report = force_settle_for_stop(&registry, report);
        assert_eq!(
            report.force_settled_attempts,
            vec!["attempt-task-stamped".to_owned()],
            "{report:?}"
        );
        assert_eq!(
            report.restart,
            RestartLookup::Named(identity.clone()),
            "{report:?}"
        );
        assert!(
            report.checkpoint_preserved,
            "the record states the attempt's committed work survives as a checkpoint: \
             {report:?}"
        );
        attempt.join().unwrap();

        // Read back the way `execute_job` settles a delegated Worker: by task and
        // by the reason on its own token.
        let stamped = registry
            .stop_attribution_for("task-stamped", PLANNED_RESTART)
            .expect("the stop stamped this attempt");
        assert_eq!(stamped.cause, PLANNED_RESTART);
        assert!(stamped.forced, "the stop force-settled it");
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
        assert!(registry.mark_resumable_boundary("task-unnamed", "attempt-task-unnamed"));
        let report = drain_for_planned_restart(&registry);
        let report = force_settle_for_stop(&registry, report);
        assert_eq!(report.force_settled, 1, "{report:?}");
        assert_eq!(report.restart, RestartLookup::RecordMissing, "{report:?}");
        attempt.join().unwrap();
        let unnamed = registry
            .stop_attribution_for("task-unnamed", PLANNED_RESTART)
            .expect("the stop still names the cause");
        assert_eq!(
            unnamed.render(),
            "cancelled (planned_restart) by restart=record-missing forced=true"
        );
    }

    /// An attempt that settles on its own is drained, not killed: its own outcome
    /// survives (`cancel` never fires) and it is counted quietly.
    #[test]
    fn an_attempt_that_settles_on_its_own_is_not_force_settled() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let guard = registry
            .register(registration("task-finishing", &cancel))
            .unwrap();
        // Rendezvous deterministically: wait until the drain has quiesced, counted
        // `running_at_start == 1`, and recorded the stop attribution, then settle
        // the Turn cleanly without cancellation.
        let registry_bg = Arc::clone(&registry);
        let finisher = std::thread::spawn(move || {
            registry_bg.wait_until_stop_attribution();
            drop(guard);
        });
        let report = drain_for_planned_restart(&registry);
        finisher.join().unwrap();

        assert_eq!(report.force_settled, 0, "{report:?}");
        assert!(report.force_settled_attempts.is_empty(), "{report:?}");
        assert_eq!(report.running_at_start, 1, "{report:?}");
        assert_eq!(report.settled_quietly, 1, "{report:?}");
        assert!(report.resumable.is_empty(), "{report:?}");
        assert_eq!(report.still_running, 0, "{report:?}");
        assert!(
            !cancel.is_cancelled(),
            "a drained attempt keeps its own outcome"
        );
        assert!(report.clean(), "{report:?}");
        assert_eq!(report.verdict(), "planned", "{report:?}");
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
        let registry_bg = Arc::clone(&registry);
        let drain = std::thread::spawn(move || drain_for_planned_restart(&registry_bg));
        registry.wait_until_stop_attribution();
        assert!(registry.is_quiescing());
        // A registration admitted before the drain cannot outlive it here: the test
        // holds the only guard, so the drain waits for it to settle.
        let late = CancelToken::new();
        let refused = registry.register(registration("task-after", &late));
        assert_eq!(refused.err(), Some(REFUSED_BY_PLANNED_RESTART));
        drop(guard);
        let report = drain.join().unwrap();
        assert!(report.quiesced, "{report:?}");
        assert_eq!(report.force_settled, 0, "{report:?}");
        assert_eq!(registry.active_count(), 0);
        assert_eq!(
            registry.register(registration("task-after", &late)).err(),
            Some(REFUSED_BY_PLANNED_RESTART),
            "admission stays closed for the rest of this process"
        );
    }

    /// A restart with nothing in flight costs one quiesce and no wait.
    #[test]
    fn an_idle_restart_drains_without_force_settling() {
        let registry = ActiveTurnRegistry::new();
        let report = drain_for_planned_restart(&registry);
        assert_eq!(report.running_at_start, 0, "{report:?}");
        assert_eq!(report.force_settled, 0, "{report:?}");
        assert_eq!(report.still_running, 0, "{report:?}");
        assert!(report.quiesced, "{report:?}");
        assert_eq!(report.verdict(), "planned", "{report:?}");
        assert!(report.clean(), "{report:?}");
        // An idle drain records no wall clock worth noting.
        assert!(report.waited_ms < 1_000, "{report:?}");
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

    /// An operator's stop drains through the same observable path and settles under
    /// its own name: the attempt is stamped `server_shutdown`, never
    /// `planned_restart`, and the record says so.
    #[test]
    fn an_operator_stop_settles_under_its_own_name() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let guard = registry
            .register(registration("task-operator-stop", &cancel))
            .unwrap();
        let registry_bg = Arc::clone(&registry);
        let drain =
            std::thread::spawn(move || drain_for_stop(&registry_bg, StopKind::OperatorStop));
        registry.wait_until_stop_attribution();
        assert!(
            !cancel.is_cancelled(),
            "the drain waits; it does not cancel"
        );
        drop(guard);
        let report = drain.join().unwrap();
        assert_eq!(report.settled_quietly, 1, "{report:?}");
        assert_eq!(report.force_settled, 0, "{report:?}");
        assert_eq!(report.reason, PLANNED_RESTART_STOP);
        assert_ne!(cancel.reason().as_deref(), Some(PLANNED_RESTART));
        let durable = registry.last_drain_report().unwrap();
        assert_eq!(durable["settlement"], json!("server_shutdown"));
        assert_eq!(durable["stop"], json!("operator_stop"));
        assert_eq!(durable["cause"], json!(PLANNED_RESTART_STOP));
        assert_eq!(durable["verdict"], json!("stopped"));
        assert_eq!(registry.active_count(), 0);

        // An operator's escalation that cannot wait settles the attempt by name,
        // with the operator's own cause — never the plan's. The attempt had
        // reported a resumable boundary, which is the state the drain may end on,
        // so the escalation is what settles it.
        let held = ActiveTurnRegistry::new();
        let (token, attempt) = spawn_running_attempt(&held, "task-escalated");
        assert!(held.mark_resumable_boundary("task-escalated", "attempt-task-escalated"));
        let report = drain_for_stop_with(&held, StopKind::OperatorStop, RestartLookup::NoRestart);
        assert_eq!(report.verdict(), "resumable", "{report:?}");
        let report = force_settle_for_stop(&held, report);
        assert_eq!(
            report.force_settled_attempts,
            vec!["attempt-task-escalated".to_owned()],
            "{report:?}"
        );
        assert_eq!(report.verdict(), "forced", "{report:?}");
        assert_eq!(report.stop, StopKind::OperatorStop);
        assert_eq!(report.settlement(), "server_shutdown");
        assert!(report.checkpoint_preserved, "{report:?}");
        assert_eq!(token.reason().as_deref(), Some(PLANNED_RESTART_STOP));
        assert_eq!(
            attempt.join().unwrap().as_deref(),
            Some(PLANNED_RESTART_STOP)
        );
        assert_eq!(held.active_count(), 0);
    }

    /// Nothing left to unwind is a completed stop of its own kind: an unobserved
    /// stop is `crash`/`unclear`, never a planned restart.
    #[test]
    fn an_unobserved_stop_is_never_labelled_a_planned_restart() {
        let registry = ActiveTurnRegistry::new();
        let report = drain_for_stop(&registry, StopKind::Unobserved);
        assert_eq!(report.still_running, 0, "{report:?}");
        assert_eq!(report.verdict(), "unclear");
        let durable = registry.last_drain_report().unwrap();
        assert_eq!(durable["settlement"], json!("crash"));
        assert_eq!(durable["stop"], json!("unobserved"));
        assert_ne!(durable["settlement"], json!("planned_restart"));
    }

    /// The drain has no wall-clock budget to tune: a report carries the measured
    /// wait as a fact, and nothing in the drain reads a seconds budget.
    #[test]
    fn the_drain_records_what_it_measured_not_a_budget_it_obeyed() {
        let registry = ActiveTurnRegistry::new();
        let report = drain_for_planned_restart(&registry);
        assert_eq!(report.verdict(), "planned");
        assert_eq!(report.waited_ms, 0, "{report:?}");
        // The record states the measurement; it never states a deadline.
        let durable = registry.last_drain_report().unwrap();
        assert_eq!(durable["waitedMs"], json!(0));
        assert!(durable.get("maxWait").is_none(), "{durable}");
        assert!(durable.get("timedOut").is_none(), "{durable}");
    }
}
