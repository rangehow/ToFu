use crate::engine_control::EngineRecordState;
use serde_json::{json, Value};

pub(super) const DEFER_QUIESCE_DEFAULT_MAX_WAIT_S: f64 = 3600.0;
pub(super) const APPLICATION_DEFER_QUIESCE_DEFAULT_MAX_WAIT_S: f64 = 0.0;
pub(super) const DEFER_QUIESCE_DEFAULT_POLL_S: f64 = 2.0;
pub(super) const APPLICATION_RESTART_SOURCES: [&str; 2] =
    ["application-update", "application-restart"];
/// Default bound for holding a source-driven restart while the serving worker
/// still reports live attempts.
pub(super) const RESTART_QUIESCE_DEFAULT_MAX_WAIT_S: f64 = 120.0;
/// Default poll interval while holding the restart.
pub(super) const RESTART_QUIESCE_DEFAULT_POLL_S: f64 = 1.0;
/// How long the callers of `POST /restart` actually wait for the answer:
/// `scripts/supervisor_restart.sh:131` and `scripts/release_server.sh:249` both
/// use `curl -m 600`, and `supervisor_restart.sh` treats a curl timeout as "the
/// restart is unconfirmed" and dies. A hold at or past this point is not a hold
/// the caller ever saw: the caller gives up, the restart happens anyway, and the
/// gate's record would claim a quiescence nobody waited for.
pub const RESTART_QUIESCE_CALLER_PATIENCE_S: f64 = 600.0;
/// The ceiling every hold budget is clamped to, deliberately below
/// [`RESTART_QUIESCE_CALLER_PATIENCE_S`]: half the callers' patience, so the stop,
/// the start and the answer still fit inside `curl -m 600`.
///
/// Not configurable on purpose — the callers' patience is not configurable
/// either, so a longer hold would have to raise both in the same change instead
/// of being smuggled in through an environment variable.
pub const RESTART_QUIESCE_CEILING_MAX_WAIT_S: f64 = 300.0;
/// How long a booting engine may postpone a restart before the gate releases it:
/// one hold poll, never more than this. Bounded because the record in that state
/// (`state == "starting"`) is proof the incarnation has published zero attempts,
/// so there is nothing to wait for beyond giving the engine one poll to say
/// otherwise.
pub const RESTART_QUIESCE_BOOTING_GRACE_S: f64 = 5.0;
/// Owner override of the hold budget; `0` restores the unconditional restart.
/// Values above [`RESTART_QUIESCE_CEILING_MAX_WAIT_S`] are clamped, and the clamp
/// is reported in the restart record and the log — never obeyed silently and
/// never ignored silently.
pub const RESTART_QUIESCE_MAX_WAIT_ENV: &str = "TOFU_SUPERVISOR_RESTART_QUIESCE_MAX_WAIT_S";
/// Owner override of the hold poll interval.
pub const RESTART_QUIESCE_POLL_ENV: &str = "TOFU_SUPERVISOR_RESTART_QUIESCE_POLL_S";

pub(super) fn env_seconds(name: &str, default: f64) -> f64 {
    match std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
    {
        Some(value) if value.is_finite() && value > 0.0 => value,
        _ => default,
    }
}

/// `deferred_quiesce_max_wait_s`.
pub fn deferred_quiesce_max_wait_s(source: &str) -> f64 {
    if !std::env::var("TOFU_SUPERVISOR_DEFER_QUIESCE_MAX_WAIT_S")
        .unwrap_or_default()
        .is_empty()
    {
        return env_seconds(
            "TOFU_SUPERVISOR_DEFER_QUIESCE_MAX_WAIT_S",
            DEFER_QUIESCE_DEFAULT_MAX_WAIT_S,
        );
    }
    if APPLICATION_RESTART_SOURCES.contains(&source) {
        return env_seconds(
            "TOFU_SUPERVISOR_APPLICATION_DEFER_QUIESCE_MAX_WAIT_S",
            APPLICATION_DEFER_QUIESCE_DEFAULT_MAX_WAIT_S,
        );
    }
    DEFER_QUIESCE_DEFAULT_MAX_WAIT_S
}

/// The hold budget as the owner asked for it and as the gate may spend it.
///
/// The two differ only when the ceiling cut the request down, and when they do
/// the gate says so ([`RestartTriggerDecision::max_wait_clamped_from`], the
/// `maxWaitClampedFromS` field of the restart record, and a warning line): an
/// owner who asked for more than the callers can wait for must see the number the
/// gate actually used, not the number they typed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RestartQuiesceBudget {
    /// What the owner asked for (the override, or the default when unset).
    pub requested_s: f64,
    /// What the gate may spend: `requested_s` clamped to
    /// [`RESTART_QUIESCE_CEILING_MAX_WAIT_S`], which stays below
    /// [`RESTART_QUIESCE_CALLER_PATIENCE_S`].
    pub effective_s: f64,
}

impl RestartQuiesceBudget {
    /// The budget for a requested hold, with the ceiling applied.
    ///
    /// A non-finite or negative request is `0` (the hold is disabled), exactly as
    /// before: the ceiling only ever shortens a budget, it never invents one.
    pub fn for_request(requested_s: f64) -> Self {
        let requested_s = if requested_s.is_finite() {
            requested_s.max(0.0)
        } else {
            0.0
        };
        Self {
            requested_s,
            effective_s: requested_s.min(RESTART_QUIESCE_CEILING_MAX_WAIT_S),
        }
    }

    /// The budget for a door whose requester already has its answer
    /// (`/restart-deferred` hands out its `202` before it waits), so there is no
    /// caller patience to stay inside and nothing may be silently shortened: the
    /// request *is* the budget.
    ///
    /// A non-finite or negative request is still `0`: a nonsense number is not a
    /// licence to hold forever.
    pub fn unclamped(requested_s: f64) -> Self {
        let requested_s = if requested_s.is_finite() {
            requested_s.max(0.0)
        } else {
            0.0
        };
        Self {
            requested_s,
            effective_s: requested_s,
        }
    }

    /// The ceiling shortened the owner's request, so the record must say so.
    pub fn clamped(&self) -> bool {
        self.effective_s < self.requested_s
    }
}

/// Which door is asking, because the two doors answer to different callers.
///
/// The *rule* is one rule ([`restart_quiescence_at_door`], fed by the single
/// observation [`Server::observe_worker_live_attempts`]); only the budget policy
/// and what a deliberately skipped wait means differ, and both differences are
/// recorded rather than assumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartTriggerDoor {
    /// `POST /restart`: the requester is blocked on the answer, so the hold is
    /// clamped below the callers' patience
    /// ([`RESTART_QUIESCE_CEILING_MAX_WAIT_S`]) and a `0` budget means the owner
    /// disabled the hold.
    Blocking,
    /// `POST /restart-deferred`: the requester already holds its `202`, so the hold
    /// is bounded only by its own budget (never clamped — an unspent budget costs
    /// the requester nothing) and a `0` budget is a *deliberate skip* that still
    /// owes one observation and a record saying it did not look for settlement.
    Deferred,
}

impl RestartTriggerDoor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::Deferred => "deferred",
        }
    }

    /// The budget this door may spend on the hold it was asked for.
    pub(super) fn budget(self, requested_s: f64) -> RestartQuiesceBudget {
        match self {
            Self::Blocking => RestartQuiesceBudget::for_request(requested_s),
            Self::Deferred => RestartQuiesceBudget::unclamped(requested_s),
        }
    }
}

/// The hold budget: the owner override, clamped to the ceiling below the
/// callers' patience. `TOFU_SUPERVISOR_RESTART_QUIESCE_MAX_WAIT_S=0` disables the
/// hold.
pub fn restart_quiesce_budget() -> RestartQuiesceBudget {
    let requested = match std::env::var(RESTART_QUIESCE_MAX_WAIT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
    {
        Some(value) if value.is_finite() && value >= 0.0 => value,
        _ => RESTART_QUIESCE_DEFAULT_MAX_WAIT_S,
    };
    RestartQuiesceBudget::for_request(requested)
}

/// How long a `POST /restart` may be held while the worker still reports live
/// attempts — the *effective* budget, after the ceiling
/// ([`restart_quiesce_budget`] carries the request the owner made).
pub fn restart_quiesce_max_wait_s() -> f64 {
    restart_quiesce_budget().effective_s
}

/// Poll interval used while holding a restart for the worker to go quiet.
pub fn restart_quiesce_poll_s() -> f64 {
    env_seconds(RESTART_QUIESCE_POLL_ENV, RESTART_QUIESCE_DEFAULT_POLL_S)
}

/// What asking the front door's `GET /health/quiescence` proved.
///
/// What the front door established. The worker's own registry can decide
/// quiescence, while other counts and refused connections remain evidence for
/// the separate resident boot check. Unknown never releases a hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontDoorProof {
    /// The front door answered `2xx` with an integer `in_flight`: a measurement.
    Counted(usize),
    /// The verified serving worker counted attempts in its own registry.
    WorkerRegistry(usize),
    /// Nothing can be accepted on the port the worker record names: the connect
    /// was refused (`ECONNREFUSED`), or the record names no port at all. Positive
    /// proof that the front door holds no attempt — the signature of an
    /// incarnation that has not bound yet.
    Refused,
    /// The front door may be up and its count is unavailable: a non-`2xx` status
    /// (even one whose body claims a count), a timeout, or a `2xx` body without
    /// an integer `in_flight`. No proof either way.
    Unknown,
}

impl FrontDoorProof {
    /// The measured count, when there was a measurement.
    pub fn count(self) -> Option<usize> {
        match self {
            Self::Counted(count) | Self::WorkerRegistry(count) => Some(count),
            Self::Refused | Self::Unknown => None,
        }
    }

    /// How the restart record names this proof.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Counted(_) => "counted",
            Self::WorkerRegistry(_) => "worker-registry",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }

    /// This proof can carry a release: it measured zero attempts, or it proved no
    /// attempt can be accepted on the port.
    pub(super) fn proves_nothing_in_flight(self) -> bool {
        matches!(self, Self::Counted(0) | Self::Refused)
    }
}

/// The engine-resolved restart requester: the command session (and owning
/// attempt/background command) a caller-supplied `requesterPid` belongs to.
///
/// Only an active attempt is excluded from the gate's in-flight count; the
/// session is also carried into the restart record so the stop's drain spares
/// that process group and lets the requester finish its post-restart work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartRequester {
    pub pid: u32,
    pub session_id: u32,
    pub task_id: Option<String>,
    pub attempt_id: Option<String>,
    pub background_command_id: Option<String>,
    pub active_attempt: bool,
}

impl RestartRequester {
    /// Parse the engine's `restartRequester` object. A malformed record is
    /// `None`, never a guessed exemption.
    pub fn from_json(value: &Value) -> Option<Self> {
        let pid = value
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 1)?;
        let session_id = value
            .get("sessionId")
            .and_then(Value::as_u64)
            .and_then(|sid| u32::try_from(sid).ok())
            .filter(|sid| *sid > 1)?;
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        Some(Self {
            pid,
            session_id,
            task_id: text("taskId"),
            attempt_id: text("attemptId"),
            background_command_id: text("backgroundCommandId"),
            active_attempt: value
                .get("activeAttempt")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "sessionId": self.session_id,
            "taskId": self.task_id,
            "attemptId": self.attempt_id,
            "backgroundCommandId": self.background_command_id,
            "activeAttempt": self.active_attempt,
        })
    }

    /// This requester's own attempt was removed from the gate's in-flight count.
    pub fn excluded_from_hold(&self) -> bool {
        self.active_attempt
    }
}

/// One observation of the serving worker's live work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartTriggerObservation {
    /// No attempt is in flight in any source that could be observed.
    pub quiet: bool,
    /// Attempts in flight, reported by the current execution owner.
    pub in_flight: Option<usize>,
    /// What the front door proved on `GET /health/quiescence` (see
    /// [`FrontDoorProof`]: a count, a refusal, or no proof).
    pub front_door: FrontDoorProof,
    /// Attempts the engine itself reported (`activeTurns` on its resident control
    /// surface).
    pub engine_in_flight: Option<usize>,
    /// What the engine record says about its own lifecycle
    /// ([`crate::engine_control::EngineRecordState`]).
    ///
    /// This is the one fact that separates "the engine did not answer" from "the
    /// engine is not serving yet". `None` — no record, a stale one, or a settled
    /// state (`draining`/`stopped`/`failed`) — leaves the gate with the fail-closed
    /// hold it already had.
    pub engine_record: Option<EngineRecordState>,
    /// The engine-resolved requester whose own active attempt was excluded
    /// from `in_flight` (if the caller supplied a `requesterPid` and it
    /// belonged to a tracked command session).
    pub requester: Option<RestartRequester>,
}

impl RestartTriggerObservation {
    /// Use the resident engine's count, or the verified worker registry in a
    /// single-process layout. Other front-door counts are diagnostic because
    /// old workers could answer idle without observing an execution owner.
    /// Without an authoritative count, the gate keeps its existing hold policy.
    pub fn combine(front_door: FrontDoorProof, engine: Option<usize>) -> Self {
        Self::combine_with_record(front_door, engine, None)
    }

    /// [`Self::combine`], plus the engine record's own lifecycle word.
    ///
    /// The record adds a fact the counts cannot carry: an engine whose record says
    /// `starting`/`booting` has published zero attempts, so its silence is not the
    /// "unreadable engine" that must fail closed — it is an engine that has
    /// nothing to settle yet.
    pub fn combine_with_record(
        front_door: FrontDoorProof,
        engine: Option<usize>,
        engine_record: Option<EngineRecordState>,
    ) -> Self {
        Self::combine_with_record_and_requester(front_door, engine, engine_record, None)
    }

    /// [`Self::combine_with_record`], plus the engine-resolved restart
    /// requester excluded from the engine's count.
    pub fn combine_with_record_and_requester(
        front_door: FrontDoorProof,
        engine: Option<usize>,
        engine_record: Option<EngineRecordState>,
        requester: Option<RestartRequester>,
    ) -> Self {
        let in_flight = match (engine, engine_record, front_door) {
            (None, None, FrontDoorProof::WorkerRegistry(count)) => Some(count),
            (engine, _, _) => engine,
        };
        Self {
            quiet: in_flight == Some(0),
            in_flight,
            front_door,
            engine_in_flight: engine,
            engine_record,
            requester,
        }
    }

    /// The engine's record says this incarnation has not begun serving, and no
    /// source can see an attempt: nothing a restart could discard or settle.
    ///
    /// Fail closed where it matters: any front-door count above zero outranks the
    /// record, so a pre-serving record can never shorten a hold over work some
    /// source can see.
    ///
    /// The release rests on a *proof*, never on the absence of an answer: a
    /// counted zero or a refused port
    /// ([`FrontDoorProof::proves_nothing_in_flight`]). An unmeasurable front door
    /// is `unknown`, and unknown holds the full budget — `unwrap_or(0)` here is
    /// how "could not measure" became "nothing in flight".
    pub(super) fn is_booting_with_nothing_to_settle(&self) -> bool {
        if !self
            .engine_record
            .is_some_and(EngineRecordState::not_serving_yet)
        {
            return false;
        }
        self.engine_in_flight.is_none() && self.front_door.proves_nothing_in_flight()
    }
}

/// What one probe of the serving worker found.
///
/// These are two different facts and the gate treats them differently: a worker
/// that is not running has no attempt the restart could discard (a cold start, a
/// stop, and a restart of a stopped worker must not wait), while a *serving*
/// worker whose engine cannot be read is exactly the case the gate must fail
/// closed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartProbe {
    /// No worker process is serving: nothing this restart could discard.
    NotServing,
    /// The worker is serving; these are the counts its sources reported.
    Observed(RestartTriggerObservation),
}

/// What holding a restart for the worker did, and why. Every field is reported:
/// a restart that waited, a restart released at its deadline with work still
/// running, and a restart that could not observe the worker at all are three
/// different, named outcomes — never silence.
#[derive(Clone, Debug, PartialEq)]
pub struct RestartTriggerDecision {
    /// Which door asked, and therefore which of its budgets and skip rules apply
    /// ([`RestartTriggerDoor`]).
    pub door: RestartTriggerDoor,
    /// Why the restart was requested (`source`, e.g. `release-server`).
    pub cause: String,
    /// Who requested it (the same `source` string the restart record carries).
    pub actor: String,
    /// `disabled` | `not-serving` | `quiet-now` | `quiet` | `deadline` |
    /// `deadline-unobserved` | `engine-not-ready` | `unobserved` | `not-waited`.
    ///
    /// `deadline-unobserved` means the gate reached its deadline without a
    /// current attempt count. Earlier observations remain in the receipt.
    ///
    /// `unobserved` is the same admission made *without* holding: the deferred
    /// door has nobody waiting on the answer, so an engine it cannot read is named
    /// on the spot (`settlement=engine_unobservable_restart_proceeded`) instead of
    /// burning an hour of budget to end up in the same place. It is never `quiet`:
    /// an unreadable engine is the incident, not a clearance.
    ///
    /// `not-waited` is the deferred door's deliberate skip: its budget was `0`
    /// (the `application-restart` default), so it took the one observation it still
    /// owes, recorded it, and says `observed:false` with the reason — so "we did
    /// not look for settlement" is never mistakable for "we looked and it was
    /// clear".
    ///
    /// `engine-not-ready` is the shortening release for an engine whose own record
    /// says it has not begun serving (`state == "starting"`/`"booting"`, published
    /// before `bind`). It is neither `quiet` nor `quiet-now` (the engine never said
    /// zero) and it is not `deadline-unobserved` (the gate did observe something:
    /// the record). Its settlement says exactly what was owed: nothing.
    pub outcome: String,
    /// The restart was held because an attempt was observed in flight (it waited at
    /// least one poll). `false` for the `engine-not-ready` release, which spent only
    /// its booting grace and held for nothing: `probes`, `waited_s` and the outcome
    /// carry that wait.
    pub deferred: bool,
    /// Wall clock spent holding the restart.
    pub waited_s: f64,
    /// The hold budget the gate was allowed to spend (after the ceiling).
    pub max_wait_s: f64,
    /// The budget the owner asked for, when the ceiling
    /// ([`RESTART_QUIESCE_CEILING_MAX_WAIT_S`]) cut it down. `None` when the
    /// request was honoured as asked — and reported either way, never a silent
    /// clamp and never a silent obedience.
    pub max_wait_clamped_from: Option<f64>,
    /// Attempts in flight when the hold began, when the worker reported them.
    pub in_flight_at_start: Option<usize>,
    /// Attempts in flight at the last observation.
    pub in_flight_at_release: Option<usize>,
    /// What the front door proved on the first observation: the count it
    /// reported, its refusal, or nothing at all (its blind source).
    pub front_door_at_start: FrontDoorProof,
    /// The resident engine's direct count on the first observation.
    pub engine_at_start: Option<usize>,
    /// What the front door proved at the last observation.
    pub front_door_at_release: FrontDoorProof,
    /// The resident engine's direct count at the last observation.
    pub engine_at_release: Option<usize>,
    /// The engine record's own lifecycle word at the last observation, when it said
    /// anything this gate may act on.
    pub engine_record_at_release: Option<EngineRecordState>,
    /// The engine-resolved restart requester whose own active attempt was
    /// excluded from the hold count (and whose command session the stop's
    /// drain must preserve).
    pub requester: Option<RestartRequester>,
    /// Worker observations made.
    pub probes: usize,
    /// The release rests on evidence about the worker: the engine was read (its
    /// zero, its count, or its record), or the worker lock said there is no worker
    /// to discard.
    ///
    /// `false` is the admitted absence of evidence — the deferred door's skipped
    /// wait ([`Self::observed_skip_reason`]) — and it is a different fact from
    /// `true` with `in_flight_at_start == 0`.
    pub observed: bool,
    /// Why the gate proceeded without observing settlement, when it deliberately
    /// skipped its wait. `None` whenever [`Self::observed`] is `true`.
    pub observed_skip_reason: Option<String>,
}

impl RestartTriggerDecision {
    /// The restart proceeds in every outcome: the hold is bounded, never fatal.
    pub fn proceeds(&self) -> bool {
        true
    }

    /// The gate observed that there is nothing left to settle: the engine said
    /// zero, there was no serving worker, or the engine's own record said this
    /// incarnation has not begun serving.
    ///
    /// Everything else — a count still in flight at the deadline, an engine that
    /// could not be read, a wait that was deliberately skipped — is *not* a
    /// clearance, and the deferred door's caller uses this to decide whether a
    /// non-application source still has to be cancelled. The three states are kept
    /// apart on purpose: `quiet` is evidence, `deadline`/`unobserved`/`not-waited`
    /// are admissions, and `engine-not-ready` is a record-backed nothing.
    pub fn settles_quietly(&self) -> bool {
        matches!(
            self.outcome.as_str(),
            "quiet" | "quiet-now" | "not-serving" | "engine-not-ready"
        )
    }

    /// The settlement this restart settles with, derived from what the gate
    /// actually observed — never a constant.
    ///
    /// * `planned_restart_engine_unobserved` — held to the deadline and never saw
    ///   the engine, so nothing about this release is evidence of quiescence;
    /// * `nothing_to_settle` — no worker was serving, so no attempt was discarded;
    /// * `engine_booting_nothing_to_settle` — the engine's own record said it had
    ///   not begun serving (`starting`/`booting`), so it had published no attempt
    ///   for the restart to discard or for the drain to settle;
    /// * `hold_disabled` — the owner set the hold budget to `0`;
    /// * `engine_unobservable_restart_proceeded` — the deferred door could not read
    ///   the engine and proceeded anyway, on the record, because the requester was
    ///   already answered; the restart went ahead **without evidence**;
    /// * `planned_restart_without_waiting` — the deferred door's budget was `0` and
    ///   it deliberately did not wait for settlement (one observation taken, and
    ///   `observed:false` says so);
    /// * `planned_restart` — the engine was read: it reported zero (the restart
    ///   had nothing to wait for) or a last gate count, not a drain outcome.
    pub fn settlement(&self) -> &'static str {
        match self.outcome.as_str() {
            "not-serving" => "nothing_to_settle",
            "engine-not-ready" => "engine_booting_nothing_to_settle",
            "disabled" => "hold_disabled",
            "deadline-unobserved" => "planned_restart_engine_unobserved",
            "unobserved" => "engine_unobservable_restart_proceeded",
            "not-waited" => "planned_restart_without_waiting",
            // A deadline that fires while the engine still reports live attempts
            // is an explicit override, never the generic planned restart: the
            // legacy label describes the gate decision, not a terminal drain
            // outcome or a count of attempts actually cancelled.
            "deadline" if self.in_flight_at_release.is_some_and(|count| count > 0) => {
                "live_attempts_force_settled"
            }
            _ => "planned_restart",
        }
    }

    /// Why a restart that is not a quiet clearance still proceeds, in one
    /// explicit machine-readable word.
    ///
    /// A restart must never proceed on the strength of an observation it did
    /// not make (or attempts it could not settle) without saying so: the
    /// blocking door records this in the result and in `lastRestart.triggerQuiesce`,
    /// and the deferred door's audit line already carries the same record.
    pub fn proceed_reason(&self) -> &'static str {
        match self.outcome.as_str() {
            "quiet" | "quiet-now" => "quiescence-observed",
            "not-serving" => "no-serving-worker",
            "engine-not-ready" => "engine-record-not-serving",
            "disabled" => "hold-disabled",
            "deadline" if self.in_flight_at_release.is_some_and(|count| count > 0) => {
                "deadline-live-attempts-force-settled"
            }
            "deadline" => "deadline-observed",
            "deadline-unobserved" => "deadline-attempt-count-unobserved",
            "unobserved" => "engine-attempt-count-unobserved",
            "not-waited" => "wait-deliberately-skipped",
            _ => "unspecified",
        }
    }

    /// How the restart record names the engine count.
    ///
    /// A count is a measurement and is never invented: when the engine published
    /// no count but its own record said it had not begun serving, the record says
    /// `"not-ready"` instead of the `unknown` it would otherwise print, and
    /// `engineRecordState` carries the record's literal state next to it. When the
    /// gate *named* the unobservable engine as its outcome (`unobserved`), the
    /// record prints the literal `"unknown"` rather than falling back to `null`, so
    /// the restart that went ahead without evidence carries the word for it.
    pub(super) fn engine_repr(&self, at_release: bool) -> Value {
        let count = if at_release {
            self.engine_at_release
        } else {
            self.engine_at_start
        };
        match count {
            Some(count) => json!(count),
            None if self.outcome == "engine-not-ready" => json!("not-ready"),
            None if self.outcome == "unobserved" => json!("unknown"),
            None => Value::Null,
        }
    }

    /// The JSON record attached to the restart result (`triggerQuiesce`) and to the
    /// deferred door's `[audit]` line.
    pub fn to_json(&self) -> Value {
        let mut record = json!({
            "door": self.door.as_str(),
            "cause": self.cause,
            "actor": self.actor,
            "outcome": self.outcome,
            "observed": self.observed,
            "observedSkipReason": self.observed_skip_reason,
            "deferred": self.deferred,
            "waitedS": (self.waited_s * 1000.0).round() / 1000.0,
            "maxWaitS": self.max_wait_s,
            "maxWaitClampedFromS": self.max_wait_clamped_from,
            "inFlightAtStart": self.in_flight_at_start,
            "inFlightAtRelease": self.in_flight_at_release,
            // The count only when it was measured, and the proof beside it: a
            // reader can tell "I looked and it was zero" (`counted` + `0`) from
            // "I could not look" (`unknown` + `null`) and from "nothing can be
            // accepted on that port" (`refused` + `null`).
            "frontDoorAtStart": self.front_door_at_start.count(),
            "frontDoorProof": self.front_door_at_start.as_str(),
            "engineAtStart": self.engine_repr(false),
            "frontDoorAtRelease": self.front_door_at_release.count(),
            "frontDoorProofAtRelease": self.front_door_at_release.as_str(),
            "engineAtRelease": self.engine_repr(true),
            "engineRecordState": self.engine_record_at_release.map(EngineRecordState::as_str),
            "requester": self.requester.as_ref().map(RestartRequester::to_json),
            "probes": self.probes,
            "settlement": self.settlement(),
            "proceedReason": self.proceed_reason(),
        });
        // The ceiling and the callers' patience are the *blocking* door's facts.
        // Printing them on a deferred record that spent 3600 s would be a
        // contradiction on its face, so each door names only its own bounds.
        if let Some(object) = record.as_object_mut() {
            match self.door {
                RestartTriggerDoor::Blocking => {
                    object.insert(
                        "maxWaitCeilingS".into(),
                        json!(RESTART_QUIESCE_CEILING_MAX_WAIT_S),
                    );
                    object.insert(
                        "callerPatienceS".into(),
                        json!(RESTART_QUIESCE_CALLER_PATIENCE_S),
                    );
                }
                RestartTriggerDoor::Deferred => {
                    // The requester already has its `202`: nobody is waiting, so
                    // there is no patience to clamp the hold to.
                    object.insert("requesterAnswered".into(), json!(true));
                }
            }
        }
        record
    }

    /// The one-line record written to the supervisor log and the journal.
    pub fn log_line(&self) -> String {
        let count = |value: Option<usize>| match value {
            Some(count) => count.to_string(),
            None => "unknown".to_owned(),
        };
        let engine = |value: Option<usize>| match value {
            Some(count) => count.to_string(),
            None if self.outcome == "engine-not-ready" => "not-ready".to_owned(),
            None => "unknown".to_owned(),
        };
        let front_door = |proof: FrontDoorProof| match proof {
            FrontDoorProof::Counted(count) | FrontDoorProof::WorkerRegistry(count) => {
                count.to_string()
            }
            FrontDoorProof::Refused => "refused".to_owned(),
            FrontDoorProof::Unknown => "unknown".to_owned(),
        };
        let requester_pid = self
            .requester
            .as_ref()
            .map(|requester| requester.pid.to_string())
            .unwrap_or_else(|| "none".to_owned());
        let requester_session = self
            .requester
            .as_ref()
            .map(|requester| requester.session_id.to_string())
            .unwrap_or_else(|| "none".to_owned());
        let requester_attempt = self
            .requester
            .as_ref()
            .and_then(|requester| requester.attempt_id.as_deref())
            .unwrap_or("none")
            .to_owned();
        let requester_excluded = self
            .requester
            .as_ref()
            .is_some_and(RestartRequester::excluded_from_hold);
        format!(
            "door={} cause={} actor={} outcome={} observed={} observedSkipReason={} frontDoor={} frontDoorProof={} engine={} engineAtRelease={} engineRecordState={} inFlightAtStart={} inFlightAtRelease={} waitedS={:.1} heldForS={:.1} maxWaitS={:.1} maxWaitClampedFromS={} maxWaitCeilingS={} settlement={}",
            self.door.as_str(),
            self.cause,
            self.actor,
            self.outcome,
            self.observed,
            self.observed_skip_reason.as_deref().unwrap_or("none"),
            front_door(self.front_door_at_start),
            self.front_door_at_start.as_str(),
            engine(self.engine_at_start),
            engine(self.engine_at_release),
            self.engine_record_at_release
                .map(EngineRecordState::as_str)
                .unwrap_or("unknown"),
            count(self.in_flight_at_start),
            count(self.in_flight_at_release),
            self.waited_s,
            self.waited_s,
            self.max_wait_s,
            match self.max_wait_clamped_from {
                Some(requested) => format!("{requested:.1}"),
                None => "none".to_owned(),
            },
            // Only the blocking door has a ceiling: the deferred door's requester
            // already has its answer, so `none` is the truthful word here.
            match self.door {
                RestartTriggerDoor::Blocking => {
                    format!("{RESTART_QUIESCE_CEILING_MAX_WAIT_S:.1}")
                }
                RestartTriggerDoor::Deferred => "none".to_owned(),
            },
            self.settlement()
        ) + &format!(
            " proceedReason={} requesterPid={} requesterSession={} requesterAttempt={} requesterExcluded={}",
            self.proceed_reason(),
            requester_pid,
            requester_session,
            requester_attempt,
            requester_excluded
        )
    }
}
