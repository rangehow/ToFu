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
//! 2. **Drain** — give attempts the planned restart's cooperative window to
//!    settle or report a resumable checkpoint. Only attempts still unmarked
//!    at escalation are force-settled, each named in the record.
//! 3. **Unwind** — wait for yielding and cancelled attempts to unregister.
//!    The registry wakes both waits on state changes. At the unwind deadline
//!    the report counts every remaining registration, including stuck yields.
//!
//! The drain runs for **every** stop, so the label it publishes must say which
//! stop it served instead of calling all of them a planned restart:
//! [`StopKind::classify`] derives it from the evidence the process recorded (the
//! stop signal, the recorded reason, whether a supervisor owns the process), and
//! [`RestartDrainReport::settlement`] / [`RestartDrainReport::verdict`] publish the
//! derived answer.
//!
//! The graceful shutdown path in `engine::serve` calls [`drain_for_stop_with_grace`].

use crate::engine::abort::PLANNED_RESTART;
use crate::engine::resident::{ActiveTurnRegistry, LiveAttempt, RestartRequester};
use crate::engine::stop_attribution::{RestartLookup, StopAttribution};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Matches `restart_budget.NATIVE_SERVICE_STOP_SECONDS` in `tofu-manager`
/// (`packages/tofu-manager/src/resident.rs`): the supervisor's upper stop
/// contract before SIGKILL.
pub const SUPERVISOR_STOP_CONTRACT: Duration = Duration::from_secs(100);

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
    /// Attempt IDs still registered at the end of the unwind wait, in sorted order.
    pub still_running_attempts: Vec<String>,
    /// Attempts still registered at the end of the unwind wait, including any
    /// resumable attempts that have yet to release their guards.
    pub still_running: usize,
    /// The restart requester resolved from the supervisor's record, when the
    /// stop carried one: its command session (and owning attempt/background
    /// command) is the self-referential work this drain must not settle.
    pub requester: Option<RestartRequester>,
    /// Attempt IDs preserved because they are the restart requester's own live
    /// attempt: not cancelled, not waited for, not force-settled.
    pub requester_preserved: Vec<String>,
    /// Wall clock spent in the cooperative wait phase (a measurement, never a bound).
    pub cooperative_ms: u64,
    /// Wall clock spent in the post-escalation unwind wait phase (a measurement, never a bound).
    pub unwind_ms: u64,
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
        } else if !self.requester_preserved.is_empty() {
            "requester_preserved"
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
            "stillRunningAttempts": self.still_running_attempts,
            "stillRunning": self.still_running,
            "requester": self.requester.as_ref().map(RestartRequester::to_json),
            "requesterPreserved": self.requester_preserved,
            "cooperativeMs": self.cooperative_ms,
            "unwindMs": self.unwind_ms,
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
/// Escalate unmarked attempts immediately. A pre-existing resumable boundary
/// permits handoff while still registered. Attempts yielding during quiesce
/// have up to the supervisor stop contract to finish unwinding.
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
    drain_for_stop_with_grace(
        registry,
        stop,
        restart,
        Duration::ZERO,
        SUPERVISOR_STOP_CONTRACT,
    )
}

/// Two-phase cooperative drain bounded by the supervisor's stop contract.
///
/// 1. Quiesce admission (`begin_quiesce`) so the successor accepts new work and
///    in-flight turns/polling tools observe quiesce.
/// 2. For [`StopKind::PlannedRestart`], wait cooperatively on the registry's
///    condvar up to `cooperative_wait` for attempts to settle or reach a
///    resumable boundary without cancelling them.
/// 3. If unmarked attempts still remain, escalate **only** unmarked attempts
///    via [`ActiveTurnRegistry::cancel_unmarked_for_stop`] (marked-resumable
///    attempts are never force-cancelled).
/// 4. Wait up to `unwind_wait` for cancelled and cooperatively yielding attempts
///    to unregister, even if no escalation was necessary.
pub fn drain_for_stop_with_grace(
    registry: &Arc<ActiveTurnRegistry>,
    stop: StopKind,
    restart: RestartLookup,
    cooperative_wait: Duration,
    unwind_wait: Duration,
) -> RestartDrainReport {
    drain_for_stop_with_grace_and_hook(
        registry,
        stop,
        restart,
        cooperative_wait,
        unwind_wait,
        || {},
    )
}

/// Like [`drain_for_stop_with_grace`], invoking `on_escalate` once immediately
/// after escalating unmarked attempts (so auxiliary subsystems such as swarms,
/// channels, and browser handles are cancelled before `unwind_wait` begins).
/// `on_escalate` is not called when all attempts settle cooperatively or already
/// sit at resumable boundaries.
pub fn drain_for_stop_with_grace_and_hook(
    registry: &Arc<ActiveTurnRegistry>,
    stop: StopKind,
    restart: RestartLookup,
    cooperative_wait: Duration,
    unwind_wait: Duration,
    on_escalate: impl FnOnce(),
) -> RestartDrainReport {
    drain_for_stop_with_grace_and_hook_preserving(
        registry,
        stop,
        restart,
        cooperative_wait,
        unwind_wait,
        None,
        on_escalate,
    )
}

/// Like [`drain_for_stop_with_grace_and_hook`], sparing the restart requester's
/// own command session and live attempt (`requester`).
///
/// The requester is waiting on the restart answer, so the planned-restart stop
/// it asked for must not cancel, wait for, or force-settle its attempt, and the
/// background command it runs from must not be reaped before it finishes the
/// deploy's smoke/probe/receipt closure. Every other attempt keeps the ordinary
/// drain semantics: cooperative wait, resumable boundary, or named force-settle.
pub fn drain_for_stop_with_grace_and_hook_preserving(
    registry: &Arc<ActiveTurnRegistry>,
    stop: StopKind,
    restart: RestartLookup,
    cooperative_wait: Duration,
    unwind_wait: Duration,
    requester: Option<RestartRequester>,
    on_escalate: impl FnOnce(),
) -> RestartDrainReport {
    let started = Instant::now();
    registry.begin_quiesce();
    let quiesced = registry.is_quiescing();
    let active_at_start = registry.active_count();
    let preserved_task_id = requester
        .as_ref()
        .filter(|requester| requester.active_attempt)
        .and_then(|requester| requester.task_id.as_deref())
        .filter(|task| {
            registry
                .live_attempts()
                .iter()
                .any(|attempt| attempt.task_id == *task)
        });
    let requester_preserved: Vec<String> = match (preserved_task_id, &requester) {
        (Some(task), Some(requester)) => vec![requester
            .attempt_id
            .clone()
            .unwrap_or_else(|| task.to_owned())],
        _ => Vec::new(),
    };
    // An attempt the stop itself cancelled earlier (the shutdown hook fires
    // before this drain) already carries `forced: false`; repeating the same
    // attribution at the drain's start keeps the identity on it.
    if let Some(attribution) = StopAttribution::new(stop.reason(), restart.clone(), false) {
        registry.record_stop_attribution(&attribution);
    }

    let cooperative_ms = if stop == StopKind::PlannedRestart && !cooperative_wait.is_zero() {
        let cooperative_started = Instant::now();
        let _ = registry.wait_until_drained_for_excluding(cooperative_wait, preserved_task_id);
        u64::try_from(cooperative_started.elapsed().as_millis()).unwrap_or(u64::MAX)
    } else {
        0
    };

    let live_for_classify: Vec<LiveAttempt> = match preserved_task_id {
        Some(preserved) => registry
            .live_attempts()
            .into_iter()
            .filter(|attempt| attempt.task_id != preserved)
            .collect(),
        None => registry.live_attempts(),
    };
    let (_, initial_unmarked) = classify_live(live_for_classify);
    let settled_by_stop = if !initial_unmarked.is_empty() {
        let cancelled = match StopAttribution::new(stop.reason(), restart.clone(), true) {
            Some(attribution) => {
                registry.cancel_unmarked_for_stop_excluding(&attribution, preserved_task_id)
            }
            None => Vec::new(),
        };
        if !cancelled.is_empty() {
            on_escalate();
        }
        cancelled
    } else {
        Vec::new()
    };
    let unwind_started = Instant::now();
    let still_live = registry.wait_until_unwound_for_excluding(unwind_wait, preserved_task_id);
    let unwind_ms = u64::try_from(unwind_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut still_running_attempts: Vec<String> = still_live
        .iter()
        .filter(|attempt| Some(attempt.task_id.as_str()) != preserved_task_id)
        .map(|attempt| attempt.attempt_id.clone())
        .collect();
    still_running_attempts.sort();
    let still_running = still_running_attempts.len();

    let forced_set: BTreeSet<&str> = settled_by_stop.iter().map(String::as_str).collect();
    let mut resumable_set: BTreeSet<String> = still_live
        .iter()
        .filter(|attempt| {
            Some(attempt.task_id.as_str()) != preserved_task_id
                && attempt.at_resumable_boundary
                && !forced_set.contains(attempt.attempt_id.as_str())
        })
        .map(|attempt| attempt.attempt_id.clone())
        .collect();
    if stop == StopKind::PlannedRestart {
        for attempt_id in registry.quiesce_resumable_attempts() {
            if !forced_set.contains(attempt_id.as_str())
                && !requester_preserved.contains(&attempt_id)
            {
                resumable_set.insert(attempt_id);
            }
        }
    }
    let resumable: Vec<String> = resumable_set.into_iter().collect();
    let running_at_start =
        active_at_start.max(resumable.len() + settled_by_stop.len() + requester_preserved.len());

    let report = RestartDrainReport {
        stop,
        restart,
        reason: stop.reason().to_owned(),
        quiesced,
        running_at_start,
        settled_quietly: running_at_start
            .saturating_sub(resumable.len() + settled_by_stop.len() + requester_preserved.len()),
        resumable,
        force_settled: settled_by_stop.len(),
        force_settled_attempts: settled_by_stop,
        still_running_attempts,
        still_running,
        requester,
        requester_preserved,
        cooperative_ms,
        unwind_ms,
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
#[path = "restart_drain_tests.rs"]
mod tests;
