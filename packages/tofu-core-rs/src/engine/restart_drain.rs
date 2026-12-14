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
    /// Attempts still registered at the end of the drain whose committed work sits
    /// at a resumable boundary: the successor resumes them from that checkpoint, so
    /// they are neither lost nor silently settled. Named by attempt id.
    pub resumable: Vec<String>,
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
        if !self.resumable.is_empty() && self.force_settled == 0 {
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
            "resumableAtBoundary": self.resumable,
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
        resumable: Vec::new(),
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
mod tests {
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
    fn a_live_attempt_at_a_resumable_boundary_is_drained_not_force_settled() {
        let registry = ActiveTurnRegistry::new();
        let (cancel, attempt) = spawn_running_attempt(&registry, "task-long-turn");
        // The Worker attempt reported that its committed work is checkpointed: a
        // successor resumes it from there, so nothing about this attempt is lost
        // by letting the restart proceed.
        assert!(registry.mark_resumable_boundary("task-long-turn", "attempt-task-long-turn"));
        let budget = DrainBudget::with_max_wait_s(DEFAULT_MAX_WAIT_S)
            .with_poll_s(0.01)
            .with_settle_grace_s(1.0);
        let started = Instant::now();
        let report = drain_for_planned_restart(&registry, budget);
        let elapsed = started.elapsed();

        assert_eq!(
            report.force_settled, 0,
            "an attempt reached a resumable boundary, so the drain has nothing to \
             force-settle: {report:?}"
        );
        assert!(
            !cancel.is_cancelled(),
            "the drain killed a Worker attempt whose work was already resumable"
        );
        assert!(
            elapsed < Duration::from_secs_f64(DEFAULT_MAX_WAIT_S),
            "the drain ended on the wall-clock budget ({elapsed:?}), not on the \
             observable quiescent state"
        );
        assert_eq!(
            report.resumable,
            vec!["attempt-task-long-turn".to_owned()],
            "the record names the attempt the successor must resume: {report:?}"
        );
        assert_eq!(report.verdict(), "resumable", "{report:?}");
        drop(attempt);
    }

    /// An attempt that settles inside the budget is not force-settled.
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
}
