//! Bounded drain before a planned restart (drain-before-restart).
//!
//! A planned restart (a new source revision the manager must serve) stops the
//! serving process. Before this module existed the shutdown path cancelled
//! every in-flight Turn at once with an opaque `server_shutdown` stamp, so the
//! attempt's settlement was indistinguishable from an arbitrary cancellation
//! and nothing counted the work lost.
//!
//! Order of operations, all bounded by one budget:
//! 1. **Quiesce** — the registry refuses new attempt admissions
//!    (`ActiveTurnRegistry::begin_quiesce`), so the successor process, not this
//!    dying one, accepts the work.
//! 2. **Drain** — wait (bounded) for in-flight attempts to settle on their own.
//! 3. **Force-settle** — every attempt still registered at the deadline is
//!    cancelled with the explicit reason of the stop it belongs to
//!    ([`StopKind`]: [`PLANNED_RESTART`] for a planned restart), and the count is
//!    recorded so the loss is countable rather than invisible.
//!
//! A restart can never hang: the budget is a hard deadline and the post-cancel
//! observation window is bounded too. `max_wait` defaults to a few seconds
//! (`TOFU_RESTART_DRAIN_MAX_WAIT_S`).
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
use std::time::{Duration, Instant};

/// Seconds a planned restart may spend draining in-flight attempts.
pub const DRAIN_MAX_WAIT_ENV: &str = "TOFU_RESTART_DRAIN_MAX_WAIT_S";
/// Default drain budget (a restart must never block on long work).
pub const DEFAULT_MAX_WAIT_S: f64 = 5.0;
/// Hard ceiling: the drain never delays a restart longer than this.
pub const MAX_WAIT_CEILING_S: f64 = 30.0;
/// Poll interval while waiting for attempts to settle.
pub const DEFAULT_POLL_S: f64 = 0.05;
/// Bounded observation after the forced cancel, while cancelled loops unwind
/// and drop their registration guards.
pub const DEFAULT_SETTLE_GRACE_S: f64 = 1.0;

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

/// How long one planned restart may spend draining. Copied, never global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrainBudget {
    /// Hard deadline for attempts to settle on their own.
    pub max_wait: Duration,
    /// Poll interval inside the wait and the post-cancel observation.
    pub poll: Duration,
    /// Bounded observation window after force-settling the remainder.
    pub settle_grace: Duration,
}

fn env_seconds(name: &str, fallback: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(fallback)
}

impl DrainBudget {
    /// The configured budget: `TOFU_RESTART_DRAIN_MAX_WAIT_S`, clamped to
    /// `[0, MAX_WAIT_CEILING_S]` so a restart never stops serving indefinitely.
    pub fn from_env() -> Self {
        Self::with_max_wait_s(env_seconds(DRAIN_MAX_WAIT_ENV, DEFAULT_MAX_WAIT_S))
    }

    /// A budget with an explicit drain deadline.
    pub fn with_max_wait_s(seconds: f64) -> Self {
        let seconds = if seconds.is_finite() {
            seconds.clamp(0.0, MAX_WAIT_CEILING_S)
        } else {
            DEFAULT_MAX_WAIT_S
        };
        Self {
            max_wait: Duration::from_secs_f64(seconds),
            poll: Duration::from_secs_f64(DEFAULT_POLL_S),
            settle_grace: Duration::from_secs_f64(DEFAULT_SETTLE_GRACE_S),
        }
    }

    /// Tighten the poll interval (tests keep wall clock small).
    pub fn with_poll_s(mut self, seconds: f64) -> Self {
        self.poll = Duration::from_secs_f64(seconds.clamp(0.001, 1.0));
        self
    }

    /// Tighten the post-cancel observation window.
    pub fn with_settle_grace_s(mut self, seconds: f64) -> Self {
        self.settle_grace = Duration::from_secs_f64(seconds.clamp(0.001, MAX_WAIT_CEILING_S));
        self
    }

    /// The wall clock a caller must allow this drain.
    pub fn total(&self) -> Duration {
        self.max_wait + self.settle_grace
    }
}

impl Default for DrainBudget {
    fn default() -> Self {
        Self::from_env()
    }
}

/// What one stop's drain did. `reason` is stamped on every attempt the drain had
/// to force-settle; `force_settled` is the countable loss.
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
    /// Attempts that settled on their own inside the budget.
    pub settled_quietly: usize,
    /// Attempts still running at the deadline, force-settled with `reason`.
    pub force_settled: usize,
    /// Attempts still registered after the bounded observation window; must be
    /// `0` for a clean drain (a non-zero value is reported, never silent).
    pub still_running: usize,
    /// The drain hit its deadline and force-settled the remainder.
    pub timed_out: bool,
    /// Wall clock the drain itself took.
    pub waited_ms: u64,
}

impl RestartDrainReport {
    /// The settlement label of the stop this drain served, derived from the
    /// observed stop — `planned_restart`, `server_shutdown` (an operator's stop)
    /// or `crash` (an unobserved stop).
    pub fn settlement(&self) -> &'static str {
        self.stop.settlement()
    }

    /// Did the plan (or the person's stop) settle what the drain found?
    ///
    /// `incomplete` wins whenever attempts were still registered after the bounded
    /// observation window: the process is about to exit with work whose fate it
    /// could not observe, and the record must not call that a completed plan.
    pub fn verdict(&self) -> &'static str {
        if self.still_running > 0 {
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
    /// completed, `settlement`/`stop` name which stop it was, `cause` is the
    /// reason stamped on the attempts it had to settle).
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
            "forceSettled": self.force_settled,
            "stillRunning": self.still_running,
            "timedOut": self.timed_out,
            "waitedMs": self.waited_ms,
        })
    }

    /// True when nothing is left running or unknown: every attempt the drain
    /// found was settled, quietly or with the explicit planned-restart cause.
    pub fn clean(&self) -> bool {
        self.still_running == 0
            && self.running_at_start == self.settled_quietly + self.force_settled
    }

    /// The attribution this drain stamps on the attempts it settles: the stop's
    /// own cause, the restart its supervisor named (never a guess), and whether
    /// the attempt was force-settled past the drain's deadline.
    pub fn attribution(&self) -> Option<StopAttribution> {
        StopAttribution::new(
            self.stop.reason(),
            self.restart.clone(),
            self.force_settled > 0,
        )
    }
}
fn wait_until(count: impl Fn() -> usize, deadline: Instant, poll: Duration) -> usize {
    loop {
        let remaining = count();
        let now = Instant::now();
        if remaining == 0 || now >= deadline {
            return remaining;
        }
        let slice = deadline.saturating_duration_since(now).min(poll);
        std::thread::sleep(if slice.is_zero() {
            Duration::from_millis(1)
        } else {
            slice
        });
    }
}

/// Quiesce this process, drain its in-flight attempts, and force-settle the
/// remainder with the explicit planned-restart cause.
///
/// The bound is hard: at most `budget.max_wait` for attempts to settle plus
/// `budget.settle_grace` for the cancelled loops to unwind. The report is
/// recorded on the registry (`ActiveTurnRegistry::last_drain_report`) so the
/// settlement of the restart is coordinator-visible, and returned.
///
/// The stop's attribution (`engine::stop_attribution`) is recorded on the
/// registry before the deadline cancel, so every attempt this drain settles
/// names the cause and the restart in its own record. `restart` is the identity
/// the supervisor published for this restart; nothing is derived when it is
/// `None`.
pub fn drain_for_stop_with(
    registry: &Arc<ActiveTurnRegistry>,
    budget: DrainBudget,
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

    let deadline = started + budget.max_wait;
    let mut remaining = wait_until(|| registry.active_count(), deadline, budget.poll);
    let timed_out = remaining > 0;

    let mut force_settled = 0;
    if timed_out {
        // Every attempt still registered at the deadline is force-settled by this
        // stop, so count the registry rather than only the tokens this one cancel
        // newly fired: a token cancelled earlier by any other stop keeps its first
        // reason, and `cancel_all` would report `0` for it while the work still
        // died. The count is the loss; the reason is the stop.
        let at_deadline = registry.active_count();
        // Explicit cause naming this stop, never an opaque abort — and stamped on
        // each attempt it settles, with the restart that asked for it.
        match StopAttribution::new(stop.reason(), restart.clone(), true) {
            Some(attribution) => {
                registry.cancel_all_for_stop(&attribution);
            }
            None => {
                registry.cancel_all(stop.reason());
            }
        }
        force_settled = at_deadline;
        let grace_end = Instant::now() + budget.settle_grace;
        remaining = wait_until(|| registry.active_count(), grace_end, budget.poll);
    }

    let report = RestartDrainReport {
        stop,
        restart,
        reason: stop.reason().to_owned(),
        quiesced,
        running_at_start,
        settled_quietly: running_at_start.saturating_sub(force_settled + remaining),
        force_settled,
        still_running: remaining,
        timed_out,
        waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    registry.record_drain_report(report.to_json());
    report
}

/// [`drain_for_stop_with`] for a stop no record named a restart for.
pub fn drain_for_stop(
    registry: &Arc<ActiveTurnRegistry>,
    budget: DrainBudget,
    stop: StopKind,
) -> RestartDrainReport {
    drain_for_stop_with(registry, budget, stop, RestartLookup::RecordMissing)
}

/// [`drain_for_stop`] for a supervisor's planned restart.
pub fn drain_for_planned_restart(
    registry: &Arc<ActiveTurnRegistry>,
    budget: DrainBudget,
) -> RestartDrainReport {
    drain_for_stop(registry, budget, StopKind::PlannedRestart)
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

/// Settle the attempts a bounded drain could not observe unwinding, through the
/// drain's own accounting.
///
/// `engine::serve` calls this between [`drain_for_stop`] and stopping the process:
/// the leftovers are the attempts whose registration guards were still held past
/// the settle grace. They are cancelled with the reason of the stop that owns the
/// drain ([`StopKind::reason`]) — never an opaque stamp that no report counts — and
/// they stay counted in `force_settled` even when an earlier stop already fired
/// their token (`cancel_all` reports `0` newly cancelled there, which is exactly
/// how the loss used to disappear). The report is recorded again so the restart
/// record carries the final `still_running`.
pub fn settle_leftovers_for_stop(
    registry: &Arc<ActiveTurnRegistry>,
    mut report: RestartDrainReport,
    settle_grace: Duration,
) -> RestartDrainReport {
    let started = Instant::now();
    let registered = registry.active_count();
    // The leftovers are force-settled here, past the deadline, so their record
    // says `forced: true` and keeps the restart identity the drain was given.
    match StopAttribution::new(report.stop.reason(), report.restart.clone(), true) {
        Some(attribution) => {
            registry.cancel_all_for_stop(&attribution);
        }
        None => {
            registry.cancel_all(report.stop.reason());
        }
    }
    let remaining = if registered == 0 {
        0
    } else {
        wait_until(
            || registry.active_count(),
            Instant::now() + settle_grace,
            Duration::from_secs_f64(DEFAULT_POLL_S),
        )
    };
    report.force_settled = report.force_settled.max(registered);
    report.still_running = remaining;
    report.settled_quietly = report
        .running_at_start
        .saturating_sub(report.force_settled + remaining);
    report.waited_ms = report
        .waited_ms
        .saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    registry.record_drain_report(report.to_json());
    report
}

#[cfg(test)]
#[path = "restart_drain_tests.rs"]
mod tests;
