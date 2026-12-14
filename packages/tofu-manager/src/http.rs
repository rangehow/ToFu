//! The supervisor HTTP door (`supervisor`), protocol-identical.
//!
//! Endpoints: `GET /health`, `GET /status?projectPath=&probe=`, `POST /start`,
//! `/stop`, `/restart`, `/restart-deferred`, `/reload`. No separate auth: the
//! only guard is the exact-realpath project allow-list (see supervisor's
//! header for why). One accept loop; each accepted request runs on its own
//! thread, as `ThreadingHTTPServer` does, so a long restart never queues a
//! status poll behind it and nothing is sized from the host.
//!
//! A `POST /restart` is the trigger that stops the serving worker (a landing
//! deploys, the deploy restarts, the worker's shutdown path is what decides the
//! fate of every in-flight Turn). The trigger therefore holds the restart while
//! the worker still reports live attempts — bounded by
//! [`RESTART_QUIESCE_MAX_WAIT_ENV`] — and only then hands over to the planned
//! restart drain (`tofu_core_rs::engine::restart_drain`), which stays the last
//! line of defence.

use crate::engine_control::EngineRecordState;
use crate::envpolicy::path_is_pytest_owned;
use crate::fingerprint::{self, SUPERVISOR_PROTOCOL_VERSION, SUPERVISOR_VERSION};
use crate::json::{Object, ObjectExt};
use crate::manager::LifecycleManager;
use crate::probe;
use crate::reload_request::{ReloadJournal, ReloadRecord, ReloadRequester};
use crate::timing::{now, sleep, Deadline};
use crate::{resident, slog};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

const DEFAULT_PORT: u16 = 15001;
const DEFER_QUIESCE_DEFAULT_MAX_WAIT_S: f64 = 3600.0;
const APPLICATION_DEFER_QUIESCE_DEFAULT_MAX_WAIT_S: f64 = 0.0;
const DEFER_QUIESCE_DEFAULT_POLL_S: f64 = 2.0;
const APPLICATION_RESTART_SOURCES: [&str; 2] = ["application-update", "application-restart"];
/// Default bound for holding a source-driven restart while the serving worker
/// still reports live attempts.
const RESTART_QUIESCE_DEFAULT_MAX_WAIT_S: f64 = 120.0;
/// Default poll interval while holding the restart.
const RESTART_QUIESCE_DEFAULT_POLL_S: f64 = 1.0;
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
const MAX_REQUEST_BODY: usize = 1024 * 1024;
const OWNERSHIP_POLL_SECONDS: f64 = 0.5;

pub struct Config {
    pub host: String,
    pub port: u16,
    pub allowlist: BTreeSet<String>,
    pub source_root: PathBuf,
    pub owner_pid: Option<i64>,
}

fn realpath(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// `parse_allowlist`.
pub fn parse_allowlist(raw: &str) -> BTreeSet<String> {
    raw.split(':')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(realpath)
        .collect()
}

/// `parse_owner_pid`.
pub fn parse_owner_pid(raw: Option<&str>) -> Result<Option<i64>, String> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    match raw.parse::<i64>() {
        Ok(pid) if pid > 0 => Ok(Some(pid)),
        _ => Err("TOFU_SUPERVISOR_OWNER_PID must be a positive PID".into()),
    }
}

fn parse_supervisor_port(raw: Option<&str>) -> u16 {
    raw.and_then(|raw| raw.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(DEFAULT_PORT)
}

/// The loopback lifecycle-manager port this process serves. The same value is
/// forwarded to the managed worker so its browser restart door can attach.
pub fn configured_port() -> u16 {
    parse_supervisor_port(std::env::var("TOFU_SUPERVISOR_PORT").ok().as_deref())
}

impl Config {
    pub fn from_environment(source_root: Option<PathBuf>) -> Result<Config, String> {
        let host = std::env::var("TOFU_SUPERVISOR_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port = configured_port();
        let configured = std::env::var("TOFU_SUPERVISOR_PROJECTS").unwrap_or_default();
        let mut allowlist = parse_allowlist(&configured);
        let source_root = source_root
            .or_else(|| allowlist.iter().next().map(PathBuf::from))
            .ok_or("--source-root is required when TOFU_SUPERVISOR_PROJECTS is empty")?;
        let source_root = std::fs::canonicalize(&source_root)
            .map_err(|e| format!("{}: {e}", source_root.display()))?;
        if configured.trim().is_empty() {
            allowlist.insert(source_root.to_string_lossy().into_owned());
        }
        let owner_pid =
            parse_owner_pid(std::env::var("TOFU_SUPERVISOR_OWNER_PID").ok().as_deref())?;
        Ok(Config {
            host,
            port,
            allowlist,
            source_root,
            owner_pid,
        })
    }
}

/// `is_allowed`: allow-listed and still a Tofu checkout (requires the native
/// manager manifest sentinel).
pub fn is_allowed(project: &str, allowlist: &BTreeSet<String>) -> bool {
    if project.is_empty() {
        return false;
    }
    let canonical = realpath(project);
    let root = Path::new(&canonical);
    allowlist.contains(&canonical) && root.join(crate::ownership::SENTINEL_RELATIVE).is_file()
}

/// `lifecycle_control_source_error`.
pub fn lifecycle_control_source_error(project: &str, source: Option<&Value>) -> String {
    let text = match source {
        Some(Value::String(text)) => text.to_lowercase(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().to_lowercase(),
    };
    let parts: BTreeSet<String> = text
        .replace('_', "-")
        .split('-')
        .map(str::to_owned)
        .collect();
    if ["test", "tests", "pytest"]
        .iter()
        .any(|part| parts.contains(*part))
        && !path_is_pytest_owned(project, Path::new(project))
    {
        return "Test lifecycle control cannot target a production checkout.".into();
    }
    String::new()
}

fn env_seconds(name: &str, default: f64) -> f64 {
    match std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
    {
        Some(value) if value > 0.0 => value,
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
    fn budget(self, requested_s: f64) -> RestartQuiesceBudget {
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
/// Three outcomes, named, because two of them used to be one `Option`:
/// `None` meant both "nothing is listening" and "I could not read it", and the
/// boot-release guard read that `None` as zero (`unwrap_or(0)`). The first is
/// proof that no attempt can be accepted; the second proves nothing at all and
/// must never release a hold. This is the doctrine
/// [`RestartTriggerObservation::combine_with_record`] already applies to the
/// engine — `None` is unknown, unknown is never quiet — now applied to the front
/// door.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontDoorProof {
    /// The front door answered `2xx` with an integer `in_flight`: a measurement.
    Counted(usize),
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
            Self::Counted(count) => Some(count),
            Self::Refused | Self::Unknown => None,
        }
    }

    /// How the restart record names this proof (`counted` | `refused` |
    /// `unknown`), so a reader can tell "I looked and it was zero" from "I could
    /// not look".
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Counted(_) => "counted",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }

    /// This proof can carry a release: it measured zero attempts, or it proved no
    /// attempt can be accepted on the port.
    fn proves_nothing_in_flight(self) -> bool {
        matches!(self, Self::Counted(0) | Self::Refused)
    }
}

/// One observation of the serving worker's live work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartTriggerObservation {
    /// No attempt is in flight in any source that could be observed.
    pub quiet: bool,
    /// Attempts in flight, taken from the largest count any source reported.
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
}

impl RestartTriggerObservation {
    /// Combine the front door's answer with the engine's own count.
    ///
    /// The engine owns the attempts, so the engine is the only source that may
    /// hold or release the restart. The front door is kept as evidence, never as
    /// the decision:
    ///
    /// * **engine reports `0` → quiet**, whatever the front door says. A front
    ///   door answering `quiet:false` must not veto an idle engine for the whole
    ///   budget: the engine's zero is a measurement, the front door's answer is a
    ///   second opinion about a registry it cannot see.
    /// * **engine reports `> 0` → not quiet**, whatever the front door says. This
    ///   is the incident: the front door answered its constant
    ///   `{"quiet":true,"in_flight":0}` while the engine held 8 attempts, and the
    ///   restart was released after one 0.1 s poll (`outcome=quiet-now
    ///   inFlightAtStart=0 inFlightAtRelease=0 waitedS=0.1`) next to the engine's
    ///   `runningAtStart=8`.
    /// * **engine unobservable → not quiet.** Fail closed. The front door's
    ///   `quiet` is a second opinion about a registry it does not own, and is
    ///   `null` when it cannot measure (`GET /health/quiescence` now reports
    ///   `state: "measured"` with the engine's count or `state: "unknown"` with
    ///   no count at all), so it is not evidence that anything settled.
    ///   Treating a constant as evidence is what made every `None` return of
    ///   [`crate::engine_control::live_attempts`] release the restart at probe 1.
    ///   The caller's budget bounds the hold, so failing closed costs time,
    ///   never work.
    /// * **no source at all** — the caller reports [`RestartProbe::NotServing`] for a
    ///   worker that is not running, never a guessed zero.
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
        Self {
            // Only the engine can say zero. `None` is unknown, and unknown is
            // never quiet.
            quiet: engine == Some(0),
            // Unknown while the engine is unobservable: the front door's count is
            // the constant that never measured the registry, so it is reported as
            // `front_door` (forensics only) and never as the attempt count the
            // restart is released on.
            in_flight: engine,
            front_door,
            engine_in_flight: engine,
            engine_record,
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
    fn is_booting_with_nothing_to_settle(&self) -> bool {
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    /// `deadline-unobserved` is the failing-closed release: the gate held for its
    /// whole budget without ever reading the engine, so it proceeded on the
    /// admission that the worker was never *observed* quiet — never as
    /// `quiet-now`.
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
    /// The engine's own count on the first observation (the source of truth).
    pub engine_at_start: Option<usize>,
    /// What the front door proved at the last observation.
    pub front_door_at_release: FrontDoorProof,
    /// The engine's own count at the last observation.
    pub engine_at_release: Option<usize>,
    /// The engine record's own lifecycle word at the last observation, when it said
    /// anything this gate may act on.
    pub engine_record_at_release: Option<EngineRecordState>,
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
    ///   had nothing to wait for) or a count the drain will force-settle.
    pub fn settlement(&self) -> &'static str {
        match self.outcome.as_str() {
            "not-serving" => "nothing_to_settle",
            "engine-not-ready" => "engine_booting_nothing_to_settle",
            "disabled" => "hold_disabled",
            "deadline-unobserved" => "planned_restart_engine_unobserved",
            "unobserved" => "engine_unobservable_restart_proceeded",
            "not-waited" => "planned_restart_without_waiting",
            _ => "planned_restart",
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
    fn engine_repr(&self, at_release: bool) -> Value {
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
            "probes": self.probes,
            "settlement": self.settlement(),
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
            FrontDoorProof::Counted(count) => count.to_string(),
            FrontDoorProof::Refused => "refused".to_owned(),
            FrontDoorProof::Unknown => "unknown".to_owned(),
        };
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
        )
    }
}

/// Hold a restart while the serving worker still has live attempts, bounded by
/// `max_wait_s`.
///
/// The observation is a closure so the decision is testable without a worker.
/// It returns [`RestartProbe`], which keeps two different facts apart:
///
/// * [`RestartProbe::NotServing`] — no worker process is serving. There is no
///   attempt to lose, so the restart proceeds after one probe. This is the *only*
///   release that does not rest on an observation of the engine, and it rests on the
///   worker lock, not on a `quiet` answer.
/// * [`RestartProbe::Observed`] — the worker is serving. The gate reads the engine
///   (see [`RestartTriggerObservation::combine`]): `0` releases it, `> 0` holds it,
///   and an unreadable engine holds it to the deadline because the front door's
///   `quiet` is a constant. A restart is therefore never released on the strength of
///   a source that cannot see the attempts, and never held past its budget: at the
///   deadline it proceeds and the drain
///   (`tofu_core_rs::engine::restart_drain`) settles the remainder under the name of
///   the stop it observed.
///
/// Two bounds keep that hold inside what the caller can actually wait for:
///
/// * `max_wait_s` is clamped to [`RESTART_QUIESCE_CEILING_MAX_WAIT_S`], which stays
///   below the callers' patience, so no override can make the gate outlive the
///   `curl -m 600` that asked for the restart (and the clamp is reported, see
///   [`RestartTriggerDecision::max_wait_clamped_from`]);
/// * an engine whose own record says `starting`/`booting` has published zero
///   attempts, so the gate pays one short grace instead of the whole budget and
///   releases as `engine-not-ready` — a different name from `quiet` (the engine
///   never said zero) and from `deadline-unobserved` (the gate did read something).
pub fn await_restart_quiescence<F>(
    cause: &str,
    actor: &str,
    max_wait_s: f64,
    poll: std::time::Duration,
    observe: F,
) -> RestartTriggerDecision
where
    F: FnMut() -> RestartProbe,
{
    restart_quiescence_at_door(
        RestartTriggerDoor::Blocking,
        cause,
        actor,
        max_wait_s,
        poll,
        observe,
    )
}

/// The `/restart-deferred` door's hold: the same rule and the same observation as
/// [`await_restart_quiescence`], with the two differences its caller forces.
///
/// The deferred requester **already holds its `202`** — the supervisor answers
/// "accepted, waits for quiescence" and restarts from a background thread — so:
///
/// * the budget is *not* clamped to the callers' patience
///   ([`RestartQuiesceBudget::unclamped`]): there is no `curl -m 600` to outlive,
///   and `DEFER_QUIESCE_DEFAULT_MAX_WAIT_S` (`3600`) keeps its meaning;
/// * a `0` budget is a *deliberate skip*, not a disabled hold: it still costs one
///   observation and records [`RestartTriggerDecision::observed`]`= false` with a
///   reason ([`RestartTriggerDecision::observed_skip_reason`]), so "we did not look
///   for settlement" can never be read as "we looked and it was clear";
/// * an engine that cannot be read is named on the spot (`outcome=unobserved`,
///   `settlement=engine_unobservable_restart_proceeded`) instead of holding a
///   budget nobody is waiting for and then proceeding anyway — the record says the
///   restart went ahead *without evidence*.
///
/// What it must never do is decide quiescence from the front-door constant: that
/// is what made the deferred door approve `application-restart` with zero probes
/// while the engine held live attempts.
pub fn await_deferred_restart_quiescence<F>(
    cause: &str,
    actor: &str,
    max_wait_s: f64,
    poll: std::time::Duration,
    observe: F,
) -> RestartTriggerDecision
where
    F: FnMut() -> RestartProbe,
{
    restart_quiescence_at_door(
        RestartTriggerDoor::Deferred,
        cause,
        actor,
        max_wait_s,
        poll,
        observe,
    )
}

/// The one gate both doors run: one rule, two budget policies.
fn restart_quiescence_at_door<F>(
    door: RestartTriggerDoor,
    cause: &str,
    actor: &str,
    max_wait_s: f64,
    poll: std::time::Duration,
    mut observe: F,
) -> RestartTriggerDecision
where
    F: FnMut() -> RestartProbe,
{
    let started = std::time::Instant::now();
    // The ceiling is enforced here and not only where the environment is read: a
    // caller hand-feeding a budget cannot buy a hold the callers cannot wait for.
    // The deferred door has no caller waiting, so its budget is spent as asked.
    let budget = door.budget(max_wait_s);
    let mut decision = RestartTriggerDecision {
        door,
        cause: cause.to_owned(),
        actor: actor.to_owned(),
        outcome: "disabled".into(),
        observed: false,
        observed_skip_reason: None,
        deferred: false,
        waited_s: 0.0,
        max_wait_s: budget.effective_s,
        max_wait_clamped_from: budget.clamped().then_some(budget.requested_s),
        in_flight_at_start: None,
        in_flight_at_release: None,
        // Nothing was asked yet: `unknown`, never a zero the gate could later
        // mistake for a measurement.
        front_door_at_start: FrontDoorProof::Unknown,
        engine_at_start: None,
        front_door_at_release: FrontDoorProof::Unknown,
        engine_at_release: None,
        engine_record_at_release: None,
        probes: 0,
    };
    // `POST /restart` with a `0` budget is the owner disabling the hold: it never
    // observes and says `hold_disabled`. The deferred door with a `0` budget
    // *deliberately skips the wait* and still owes its one observation — the two
    // are different decisions and must not share a record.
    let skip_wait = decision.max_wait_s <= 0.0;
    if skip_wait && door == RestartTriggerDoor::Blocking {
        return decision;
    }
    let deadline = Deadline::after(decision.max_wait_s);
    let poll_s = if poll.is_zero() {
        0.001
    } else {
        poll.as_secs_f64()
    };
    // One poll of grace for the engine to say it is something else after all,
    // bounded by the booting ceiling and by the hold budget itself.
    let booting_grace = Deadline::after(
        poll_s
            .min(RESTART_QUIESCE_BOOTING_GRACE_S)
            .min(decision.max_wait_s)
            .max(0.001),
    );
    loop {
        decision.probes += 1;
        match observe() {
            RestartProbe::NotServing => {
                // No worker process at all: nothing to hold for, and never a
                // reason to hang a cold start, a stop or a restart of a stopped
                // worker. This is not "cannot observe" — it is "nothing to lose".
                decision.outcome = "not-serving".into();
                decision.observed = true;
                break;
            }
            RestartProbe::Observed(observation) => {
                // First sample, not "first attempt that had a count": an
                // unobservable engine leaves `in_flight_at_start` at `None` and
                // must stay the *start* sample, never the latest one.
                if decision.probes == 1 {
                    decision.in_flight_at_start = observation.in_flight;
                    decision.front_door_at_start = observation.front_door;
                    decision.engine_at_start = observation.engine_in_flight;
                }
                decision.in_flight_at_release = observation.in_flight;
                decision.front_door_at_release = observation.front_door;
                decision.engine_at_release = observation.engine_in_flight;
                decision.engine_record_at_release = observation.engine_record;
                // The deferred door's `0` budget: the one observation it owes is
                // taken above and recorded, and the skip is named. Whatever it saw
                // is on the record (`engineAtStart`, `inFlightAtStart`); what it
                // did *not* do is wait for settlement, and `observed: false` says
                // exactly that instead of the old silent `approved`.
                if skip_wait {
                    decision.outcome = "not-waited".into();
                    decision.observed_skip_reason = Some(format!(
                        "{cause} waits {:.1}s for quiescence (TOFU_SUPERVISOR_DEFER_QUIESCE_MAX_WAIT_S / TOFU_SUPERVISOR_APPLICATION_DEFER_QUIESCE_MAX_WAIT_S), so the wait was deliberately skipped; one observation was taken and the restart proceeds without waiting for settlement",
                        decision.max_wait_s
                    ));
                    break;
                }
                // A booting engine is not an unobserved one. The record published
                // before `bind` says this incarnation has accepted no attempt, so
                // the restart cannot discard anything and the drain has nothing to
                // settle: paying the full budget for it would be a hold nobody
                // needed, reported under a name (`deadline-unobserved`) that is not
                // what happened. The grace is short and the outcome says exactly
                // what the record said — never `quiet`, because the engine never
                // said zero.
                if observation.is_booting_with_nothing_to_settle()
                    && (booting_grace.expired() || deadline.expired())
                {
                    decision.outcome = "engine-not-ready".into();
                    decision.observed = true;
                    break;
                }
                if observation.quiet {
                    decision.outcome = if decision.probes == 1 {
                        "quiet-now".into()
                    } else {
                        decision.deferred = true;
                        "quiet".into()
                    };
                    decision.observed = true;
                    break;
                }
                if observation.in_flight.is_none() && door == RestartTriggerDoor::Deferred {
                    // Unobservable through the deferred door: nobody is waiting on
                    // this answer, so there is nothing to hold for. Break at once
                    // under a name that admits the restart goes ahead without
                    // evidence — an unreadable engine is never "quiet", and an
                    // hour of budget spent to proceed anyway would be a hold the
                    // requester cannot even see.
                    decision.outcome = "unobserved".into();
                    break;
                }
                if deadline.expired() {
                    // Only a count that was actually read may be released as
                    // `deadline`: the gate watched attempts until its budget ran
                    // out. A hold that never saw the engine is a different fact
                    // and says so — it proceeded on the admission that it could
                    // not observe the worker, never as evidence of quiescence.
                    decision.outcome = if decision.engine_at_release.is_some() {
                        decision.observed = true;
                        "deadline".into()
                    } else {
                        "deadline-unobserved".into()
                    };
                    break;
                }
                sleep(deadline.remaining().min(poll_s).max(0.001));
            }
        }
    }
    decision.waited_s = started.elapsed().as_secs_f64();
    decision
}

/// Write the hold decision where an operator can find it.
fn log_restart_trigger(decision: &RestartTriggerDecision) {
    // A clamped budget is announced before the outcome: an owner who raised the
    // override past the callers' patience must learn that the gate did not obey
    // the number they set, instead of inferring it from a shorter hold.
    if let Some(requested) = decision.max_wait_clamped_from {
        slog!(
            Warning,
            "{}={requested:.1} exceeds the {:.1}s ceiling (the callers wait {:.1}s: scripts/supervisor_restart.sh, scripts/release_server.sh use `curl -m 600`); the restart hold is clamped to {:.1}s, not obeyed and not ignored: cause={} actor={}",
            RESTART_QUIESCE_MAX_WAIT_ENV,
            RESTART_QUIESCE_CEILING_MAX_WAIT_S,
            RESTART_QUIESCE_CALLER_PATIENCE_S,
            decision.max_wait_s,
            decision.cause,
            decision.actor
        );
    }
    match decision.outcome.as_str() {
        "quiet" => slog!(
            Info,
            "restart held for live attempts: {}",
            decision.log_line()
        ),
        "quiet-now" => slog!(Info, "restart trigger: {}", decision.log_line()),
        "deadline" => slog!(
            Warning,
            "restart trigger released at its deadline with attempts still in flight; proceeding to the planned-restart drain: {}",
            decision.log_line()
        ),
        "deadline-unobserved" => slog!(
            Warning,
            "restart trigger held for its whole budget without ever observing the engine (engineAtStart=unknown); proceeding on the admission that the worker was never observed quiet: {}",
            decision.log_line()
        ),
        "not-serving" => slog!(
            Info,
            "restart trigger found no serving worker (nothing to hold for): {}",
            decision.log_line()
        ),
        "engine-not-ready" => slog!(
            Warning,
            "restart trigger released without waiting out its budget: the engine record says this incarnation has not begun serving, so it published no attempt to discard or settle; the restart proceeds and the record names not-ready: {}",
            decision.log_line()
        ),
        "unobserved" => slog!(
            Warning,
            "deferred restart proceeds WITHOUT evidence: the engine could not be read (engineAtStart=unknown), so quiescence was never observed and nothing about this release is a clearance; the restart goes ahead because the requester already holds its 202: {}",
            decision.log_line()
        ),
        "not-waited" => slog!(
            Warning,
            "deferred restart proceeds WITHOUT waiting for quiescence: the defer budget is 0s for this source, so the gate deliberately skipped the wait after exactly one observation (observed=false); what it saw is on the record, and what it did not do is wait for settlement: {}",
            decision.log_line()
        ),
        _ => slog!(
            Info,
            "restart trigger hold disabled by {}: {}",
            RESTART_QUIESCE_MAX_WAIT_ENV,
            decision.log_line()
        ),
    }
}

/// Python `repr` of a JSON value, for `[audit]` lines written like supervisor's.
fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("'{k}': {}", py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn audit_log(event: &str, details: Value) {
    slog!(Info, "[audit] {event} {}", py_repr(&details));
}

struct PendingReload {
    request: Object,
    /// Who asked for this re-exec, what it will exec and what it replaces.
    /// Journaled before the exec, so the image this reload creates can name it.
    record: ReloadRecord,
    image: std::fs::File,
}

impl PendingReload {
    fn executable(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.image.as_raw_fd()))
    }
}

pub struct Server {
    pub config: Config,
    pub managers: BTreeMap<String, Arc<LifecycleManager>>,
    pub started_at: f64,
    pub source_fingerprint: String,
    pub executable: PathBuf,
    binary_sha256: String,
    /// The dev-host gate this process applies to its own reload ladder.
    reload_policy: ReloadPolicy,
    /// The last reload this process REFUSED by name, and when.
    reload_refusal: Mutex<Option<(ReloadRefusal, f64)>>,
    reload_request: Mutex<Option<PendingReload>>,
    /// Who asked for the last live reload — this process's own queue, or (after
    /// a re-exec) what the image being replaced wrote down before it exec'd.
    reload_journal: Mutex<ReloadJournal>,
    deferred: Mutex<BTreeSet<String>>,
    shutdown: AtomicBool,
    pub shutdown_signal: AtomicI32,
}

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    body: Vec<u8>,
    version: String,
    raw_target: String,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match u8::from_str_radix(&text[index + 1..index + 3], 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &TcpStream) -> Result<Request, String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("empty request")?.to_owned();
    let target = parts.next().ok_or("no request target")?.to_owned();
    let version = parts.next().unwrap_or("HTTP/1.0").to_owned();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; length.min(MAX_REQUEST_BODY)];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    let (path, query_text) = target.split_once('?').unwrap_or((&target, ""));
    let mut query = BTreeMap::new();
    for pair in query_text.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query
            .entry(percent_decode(key))
            .or_insert_with(|| percent_decode(value));
    }
    let trimmed = path.trim_end_matches('/');
    Ok(Request {
        method,
        path: if trimmed.is_empty() {
            "/".into()
        } else {
            trimmed.to_owned()
        },
        query,
        body,
        version,
        raw_target: target,
    })
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    }
}

fn send_json(stream: &mut TcpStream, status: u16, payload: &Value) {
    let body = payload.to_string();
    let head = format!(
        "HTTP/1.0 {status} {}\r\nServer: TofuSupervisor/{SUPERVISOR_VERSION} tofu-manager\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

impl Server {
    pub fn new(config: Config) -> Result<Arc<Server>, String> {
        let mut managers = BTreeMap::new();
        for project in &config.allowlist {
            if is_allowed(project, &config.allowlist) {
                managers.insert(
                    project.clone(),
                    LifecycleManager::new(Path::new(project), config.source_root.clone())?,
                );
            }
        }
        let source_fingerprint = fingerprint::installed_source_fingerprint().to_owned();
        let executable = std::env::current_exe()
            .map_err(|error| format!("Resolve manager executable: {error}"))?;
        // Read what the image this process replaced wrote down before it exec'd:
        // a reload's attribution must survive the reload that created us.
        let reload_journal = ReloadJournal::load(&config.source_root);
        Ok(Arc::new(Server {
            config,
            managers,
            started_at: now(),
            source_fingerprint,
            executable,
            binary_sha256: crate::self_image::SelfImage::current().sha256.clone(),
            reload_policy: ReloadPolicy::from_environment(),
            reload_refusal: Mutex::new(None),
            reload_request: Mutex::new(None),
            reload_journal: Mutex::new(reload_journal),
            deferred: Mutex::new(BTreeSet::new()),
            shutdown: AtomicBool::new(false),
            shutdown_signal: AtomicI32::new(0),
        }))
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// A foreground deployment owns this source project through final process exit.
    pub fn stop_source_on_exit(&self) -> Result<(), String> {
        let root = self.config.source_root.to_string_lossy();
        let manager = self
            .manager(&root)
            .ok_or_else(|| format!("Source project is not managed: {root}"))?;
        let result = manager.stop("foreground-manager-exit");
        if result.truthy("ok") {
            Ok(())
        } else {
            Err(result.str_of("message").to_owned())
        }
    }

    pub fn reload_request(&self) -> Option<Object> {
        self.reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reload| reload.request.clone())
    }

    pub fn pending_exec(&self) -> Option<(Object, PathBuf)> {
        self.reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reload| (reload.request.clone(), reload.executable()))
    }

    /// Who asked for the re-exec this process is about to perform, if any.
    ///
    /// The re-exec's own log line uses this: a line that says
    /// "Re-executing Supervisor for generation X" while leaving out who asked
    /// is the defect this exists to remove.
    pub fn pending_reload_record(&self) -> Option<ReloadRecord> {
        self.reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reload| reload.record.clone())
    }

    /// What this manager will and will not re-exec, the last refusal, and the
    /// last LIVE reload with the requester that names it.
    ///
    /// Carried on `/health` (and `/status`) because a refusal that exists only
    /// in a 409 body is invisible to every prover that asks the manager what it
    /// is: the operator sees "the deploy did not change the serving image", not
    /// "the ladder refused a generation that only a debug build had compiled".
    ///
    /// The same rule governs a reload that was ACCEPTED: on 2026-12-13 22:16:03
    /// pid 3683 re-exec'd onto a release image written 25.8s earlier and
    /// `/health` answered `lastRefusal: null`, because that reload was never
    /// this process's refusal and the record of who asked died with the exec.
    /// `lastRequest` (see [`crate::reload_request`]) is read from the journal the
    /// re-exec'd image inherits, so this process can name the reload that
    /// created it.
    pub fn reload_report(&self) -> Value {
        let refusal = self
            .reload_refusal
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let attribution = {
            let journal = self
                .reload_journal
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::reload_request::request_attribution(&journal)
        };
        json!({
            "devHost": self.reload_policy.serving_dev_host,
            "allowDevReload": self.reload_policy.allow_dev_reload,
            "optIn": DEV_RELOAD_OPT_IN_ENV,
            "devCandidateSelectable": self.reload_policy.may_select_dev(),
            "lastRefusal": refusal.as_ref().map(|(refusal, _)| refusal.to_json()),
            "refusedAt": refusal.as_ref().map(|(_, at)| *at),
            // `lastRequest` is `null` only when no reload has ever been recorded
            // here; a reload nobody named is present with `requestedBy: unknown`.
            "lastRequest": attribution.get("lastRequest").cloned().unwrap_or(Value::Null),
            "requesters": attribution.get("requesters").cloned().unwrap_or(Value::Null),
            "journal": attribution.get("journal").cloned().unwrap_or(Value::Null),
        })
    }

    fn manager(&self, project: &str) -> Option<Arc<LifecycleManager>> {
        self.managers.get(&realpath(project)).cloned()
    }

    fn handle(self: &Arc<Self>, mut stream: TcpStream) {
        let peer = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "-".into());
        let request = match read_request(&stream) {
            Ok(request) => request,
            Err(_) => return,
        };
        let (status, payload) = self.route(&request);
        send_json(&mut stream, status, &payload);
        slog!(
            Info,
            "{peer} - \"{} {} {}\" {status} -",
            request.method,
            request.raw_target,
            request.version
        );
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }

    fn not_allowed(project: &str) -> (u16, Value) {
        (
            403,
            json!({"ok": false, "error": "projectPath not in allow-list", "projectPath": project}),
        )
    }

    fn route(self: &Arc<Self>, request: &Request) -> (u16, Value) {
        match request.method.as_str() {
            "GET" => self.route_get(request),
            "POST" => self.route_post(request),
            _ => (404, json!({"ok": false, "error": "not found"})),
        }
    }

    fn route_get(&self, request: &Request) -> (u16, Value) {
        match request.path.as_str() {
            "/health" => {
                // WHICH binary, by INODE: the digest above only says "some
                // bytes", and a digest of the file at a path describes the
                // replacement after any rename-over. `SelfIdentity` measures the
                // mapped inode through a descriptor retained at startup AND
                // whatever that path holds now, so this reply can say out loud
                // that the file at its own path is no longer what it runs.
                let identity = crate::self_image::SelfIdentity::live();
                (
                    200,
                    json!({
                        "ok": true, "version": SUPERVISOR_VERSION, "protocolVersion": SUPERVISOR_PROTOCOL_VERSION,
                        "managerPid": std::process::id(), "projects": self.config.allowlist,
                        "sourceFingerprint": self.source_fingerprint,
                        "sourceProjectPath": self.config.source_root.to_string_lossy(),
                        "startedAt": self.started_at, "implementation": "rust",
                        "binarySha256": self.binary_sha256,
                        // The RUNNING image: digest read through the descriptor on
                        // the mapped inode, `fstat` dev/ino/size/mtime from the same
                        // descriptor, and `deleted` rather than a stripped
                        // " (deleted)" suffix.
                        "image": identity.image.to_json(),
                        // The same object under the name every existing prover
                        // reads. One builder, so the two can never disagree.
                        "executable": identity.image.to_json(),
                        // The FILE AT THE PATH, measured separately and compared.
                        "pathImage": identity.path_image.to_json(),
                        // Closed set: running | path-replaced | path-missing |
                        // unmeasured.
                        "identity": identity.condition(),
                        // ONE machine-readable verdict: does the file at this
                        // process's own path still carry the bytes it executes?
                        // Consumers deciding "is my fix live" read this and
                        // `image.sha256`; never `pathImage`.
                        "imageMatchesPath": identity.image_matches_path(),
                        // What a reload would select, and the last refusal by name:
                        // the manager's own answer to "will you ever re-exec a
                        // development image, and did you refuse one?".
                        "reload": self.reload_report(),
                    }),
                )
            }
            "/status" => {
                let project = request
                    .query
                    .get("projectPath")
                    .map(|p| p.trim().to_owned())
                    .unwrap_or_default();
                if !is_allowed(&project, &self.config.allowlist) {
                    return Self::not_allowed(&project);
                }
                let Some(manager) = self.manager(&project) else {
                    return Self::not_allowed(&project);
                };
                let probe = request.query.get("probe").map(String::as_str) == Some("1");
                let mut payload = json!({
                    "ok": true, "supervisorVersion": SUPERVISOR_VERSION,
                    "supervisorProtocolVersion": SUPERVISOR_PROTOCOL_VERSION,
                    "supervisorSourceFingerprint": self.source_fingerprint,
                    "supervisorSourceProjectPath": self.config.source_root.to_string_lossy(),
                    "supervisorStartedAt": self.started_at,
                    "supervisorReload": self.reload_report(),
                });
                for (key, value) in manager.status(probe) {
                    payload[key] = value;
                }
                // The supervisor's own image, on `/status` exactly as on
                // `/health` — set AFTER the project projection so a manager
                // status key can never shadow the identity of this process.
                let identity = crate::self_image::SelfIdentity::live();
                payload["image"] = identity.image.to_json();
                payload["pathImage"] = identity.path_image.to_json();
                payload["identity"] = json!(identity.condition());
                payload["imageMatchesPath"] = json!(identity.image_matches_path());
                (200, payload)
            }
            _ => (404, json!({"ok": false, "error": "not found"})),
        }
    }

    fn route_post(self: &Arc<Self>, request: &Request) -> (u16, Value) {
        if ![
            "/start",
            "/stop",
            "/restart",
            "/reload",
            "/restart-deferred",
        ]
        .contains(&request.path.as_str())
        {
            return (404, json!({"ok": false, "error": "not found"}));
        }
        let body: Value = if request.body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&request.body) {
                Ok(value) => value,
                Err(error) => {
                    slog!(Warning, "bad JSON body: {error}");
                    json!({})
                }
            }
        };
        let Some(body) = body.as_object() else {
            return (
                400,
                json!({"ok": false, "error": "JSON body must be an object"}),
            );
        };
        let project = body.str_of("projectPath").trim().to_owned();
        if !is_allowed(&project, &self.config.allowlist) {
            return Self::not_allowed(&project);
        }
        let control_error = lifecycle_control_source_error(&project, body.get("source"));
        if !control_error.is_empty() {
            audit_log(
                "lifecycle_control_refused",
                json!({"projectPath": project, "source": body.get("source"), "reason": control_error}),
            );
            return (403, json!({"ok": false, "message": control_error}));
        }
        let source = |default: &str| -> String {
            match body.get("source") {
                Some(value) if crate::json::truthy(Some(value)) => value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string()),
                _ => default.to_owned(),
            }
        };
        let Some(manager) = self.manager(&project) else {
            return Self::not_allowed(&project);
        };
        let status_of = |result: Object| -> (u16, Value) {
            (
                if result.truthy("ok") { 200 } else { 409 },
                Value::Object(result),
            )
        };
        match request.path.as_str() {
            "/reload" => self.reload(&project, body, &source("http")),
            "/restart-deferred" => {
                let source = source("http-deferred");
                let requested_at = body
                    .get("requestedAt")
                    .and_then(|value| {
                        value
                            .as_f64()
                            .or_else(|| value.as_str().and_then(|t| t.parse().ok()))
                    })
                    .filter(|candidate| (now() - candidate).abs() <= 3600.0);
                let accepted = self.schedule_deferred_restart(&project, &source, requested_at);
                let wait_s = deferred_quiesce_max_wait_s(&source);
                let payload = if accepted {
                    // `waitsForQuiescence` is a promise, so it is only made when the
                    // door will actually wait: a `0`s budget (the `application-restart`
                    // default) still probes the engine once, and says so instead of
                    // advertising a wait that never happens.
                    json!({"ok": true, "accepted": true, "waitsForQuiescence": wait_s > 0.0,
                           "observesEngine": true, "maxWaitS": wait_s})
                } else {
                    json!({"ok": false, "accepted": false, "message": "A deferred worker restart is already pending."})
                };
                (if accepted { 202 } else { 409 }, payload)
            }
            "/start" => status_of(manager.start(
                body.get("serverArgs").filter(|v| !v.is_null()),
                body.get("serverEnv").filter(|v| !v.is_null()),
                &source("http"),
                true,
            )),
            "/restart" => {
                // The trigger holds while live attempts are registered: a
                // landing-driven deploy must not silently discard a working
                // Turn. Bounded, and never a reason to skip the restart.
                let source = source("http");
                let gate = Self::hold_restart_for_live_attempts(&manager, &source);
                let mut result = manager.restart(
                    body.get("serverArgs").filter(|v| !v.is_null()),
                    body.get("serverEnv").filter(|v| !v.is_null()),
                    &source,
                    None,
                    body.get("engineOverride").filter(|v| !v.is_null()),
                );
                result.insert("triggerQuiesce".into(), gate.to_json());
                status_of(result)
            }
            _ => status_of(manager.stop(&source("http"))),
        }
    }

    /// Prove the serving worker is quiet before the restart stops it.
    ///
    /// The restart record carries the outcome, so a forced restart is visible
    /// as forced: `outcome=deadline` with `inFlightAtRelease > 0`, next to the
    /// `planned_restart` settlement the drain publishes for every attempt it
    /// had to settle.
    fn hold_restart_for_live_attempts(
        manager: &Arc<LifecycleManager>,
        source: &str,
    ) -> RestartTriggerDecision {
        let decision = await_restart_quiescence(
            source,
            source,
            restart_quiesce_max_wait_s(),
            std::time::Duration::from_secs_f64(restart_quiesce_poll_s()),
            || Self::observe_worker_live_attempts(manager),
        );
        log_restart_trigger(&decision);
        decision
    }

    /// The `/restart-deferred` door's hold, on the *same* observation and the same
    /// rule as [`Self::hold_restart_for_live_attempts`].
    ///
    /// This is the door the incident came back through: it decided quiescence from
    /// `GET /health/quiescence` — the front host's constant — approved
    /// `application-restart` (`wait_s == 0`) with **zero** probes, and stopped a
    /// worker that was mid-Turn. The defer budget is kept as it was
    /// ([`deferred_quiesce_max_wait_s`], `DEFER_QUIESCE_DEFAULT_MAX_WAIT_S = 3600`
    /// unclamped: nobody is waiting on a `202`), but the decision is now made from
    /// the engine ([`crate::engine_control::live_attempts`] via
    /// [`Self::observe_worker_live_attempts`]) and every release names what it saw:
    ///
    /// * `quiet`/`quiet-now` — the engine said zero (or there is no worker).
    /// * `deadline` — held the whole budget with attempts still in flight.
    /// * `unobserved` — the engine could not be read: the restart proceeds without
    ///   evidence and says so (`engineAtStart=unknown`,
    ///   `settlement=engine_unobservable_restart_proceeded`).
    /// * `not-waited` — a `0`s budget skipped the wait: one observation is still
    ///   taken, and `observed=false` plus the reason records the skip.
    ///
    /// `slog!` and an `[audit]` line carry the record, so the restart that went
    /// ahead without evidence is findable afterwards.
    fn deferred_restart_gate(
        manager: &Arc<LifecycleManager>,
        source: &str,
    ) -> RestartTriggerDecision {
        let decision = await_deferred_restart_quiescence(
            source,
            source,
            deferred_quiesce_max_wait_s(source),
            std::time::Duration::from_secs_f64(env_seconds(
                "TOFU_SUPERVISOR_DEFER_QUIESCE_POLL_S",
                DEFER_QUIESCE_DEFAULT_POLL_S,
            )),
            || Self::observe_worker_live_attempts(manager),
        );
        log_restart_trigger(&decision);
        audit_log("deferred_restart_gate", decision.to_json());
        decision
    }

    /// One observation of the worker's live attempts, from both sources.
    ///
    /// The front door's `/health/quiescence` is asked first, because it is the
    /// published contract, but it is not the truth: the front host does not see
    /// the engine's registry and answers a constant. The engine itself is asked
    /// over its resident control surface ([`crate::engine_control`]), and
    /// [`RestartTriggerObservation::combine`] fails closed on the engine's count.
    ///
    /// **Both** restart doors observe through this one function — `POST /restart`
    /// through [`Self::hold_restart_for_live_attempts`], `/restart-deferred` through
    /// [`Self::deferred_restart_gate`] — so there is no second, looser rule for the
    /// deferred path to fall back to, and no path that decides quiescence from the
    /// front-door constant.
    pub fn observe_worker_live_attempts(manager: &Arc<LifecycleManager>) -> RestartProbe {
        let status = manager.status(false);
        let port = status
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or(0);
        Self::observe_sources(status.truthy("running"), port, &manager.execution.record())
    }

    /// The gate's one observation, given the two facts the manager can reach.
    ///
    /// `worker_running` is the worker lock's answer (`status["running"]`): a
    /// worker that is not running has no attempt to lose, so the gate must not
    /// hold. Everything else is observed: the front door over loopback and the
    /// engine over its control surface. Nothing here guesses — an unobservable
    /// engine is not quiet (see [`RestartTriggerObservation::combine`]).
    ///
    /// Public so a test can drive the real probes (real sockets, the real engine
    /// control client) instead of hand-feeding `combine`: the wiring that used to
    /// be deleted without any test noticing is the `live_attempts` call below.
    pub fn observe_sources(
        worker_running: bool,
        front_door_port: u16,
        engine_record: &Object,
    ) -> RestartProbe {
        let front_door = Self::observe_front_door(front_door_port);
        // The record's own lifecycle word, beside the count it may or may not
        // answer with: `starting`/`booting` is the manager's pre-`bind` record and
        // proves this incarnation has published no attempt, while `ready` is an
        // engine that must be asked (and whose silence fails closed).
        let engine_state = EngineRecordState::from_record(engine_record);
        let engine = crate::engine_control::live_attempts(
            engine_record,
            crate::engine_control::PROBE_TIMEOUT,
        );
        if !worker_running && engine.is_none() {
            // No worker process and no engine record: nothing this restart could
            // discard. This is the only release that does not rest on a hold, and
            // it rests on the worker lock, not on a quiet answer.
            return RestartProbe::NotServing;
        }
        RestartProbe::Observed(RestartTriggerObservation::combine_with_record(
            front_door,
            engine,
            engine_state,
        ))
    }

    /// What the front door proved on one probe: a count, a refusal, or nothing.
    ///
    /// The three outcomes are kept apart because the gate releases a boot hold on
    /// two of them and must never read the third as a zero:
    ///
    /// * `2xx` with an integer `in_flight` → [`FrontDoorProof::Counted`]. The body's
    ///   own `quiet`/`quiescent` booleans are not read: they are the front host's
    ///   second opinion about a registry it may not own, and it leaves them
    ///   `null` whenever it could not measure (`state: "unknown"`, see
    ///   `packages/tofu-front-rs/host/src/routes/quiescence.rs`), so only the
    ///   integer is evidence.
    /// * a refused connect (or no port at all) → [`FrontDoorProof::Refused`]:
    ///   positive proof no attempt can be accepted on that port.
    /// * anything else → [`FrontDoorProof::Unknown`]: a non-`2xx` (a `500` whose
    ///   body claims `in_flight:3` is not a measurement — the front door is up and
    ///   its real count may be above zero), a timeout (the 2 s probe accepted the
    ///   connection and never answered), or a `2xx` body with no integer
    ///   `in_flight` (a bare `{}` is not a count of zero).
    fn observe_front_door(front_door_port: u16) -> FrontDoorProof {
        if front_door_port == 0 {
            // The worker record names no port: nothing can be accepted there,
            // which is the same fact as a refused connect.
            return FrontDoorProof::Refused;
        }
        match probe::get_json_proof(front_door_port, "/health/quiescence", 2.0) {
            Ok((200, payload)) => ["in_flight", "inFlight", "activeTurns"]
                .into_iter()
                .find_map(|key| payload.get(key).and_then(Value::as_u64))
                .map(|count| FrontDoorProof::Counted(usize::try_from(count).unwrap_or(usize::MAX)))
                .unwrap_or(FrontDoorProof::Unknown),
            // A non-2xx is not a count, whatever its body says.
            Ok((_status, _payload)) => FrontDoorProof::Unknown,
            Err(error) if error.is_refused() => FrontDoorProof::Refused,
            Err(_) => FrontDoorProof::Unknown,
        }
    }

    /// The image a reload of THIS process may re-exec, or the named refusal.
    ///
    /// The dev-host gate is the manager's own: [`ReloadPolicy::from_environment`]
    /// reads this process's image (`/proc/self/exe`, measured once) and the
    /// `TOFU_ALLOW_DEV_RELOAD` opt-in. Tests substitute the field, never the
    /// environment, so no decision here depends on which binary is running.
    fn reload_selection(&self, expected_fingerprint: Option<&str>) -> ReloadSelection {
        select_reload_candidate(
            &self.config.source_root,
            expected_fingerprint,
            Some(&self.executable),
            self.reload_policy,
        )
    }

    fn reload(&self, project: &str, body: &Object, source: &str) -> (u16, Value) {
        let expected = body
            .get("expectedFingerprint")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default();
        let expected = expected.trim().to_owned();
        let disk = match fingerprint::checkout_source_fingerprint(&self.config.source_root) {
            Ok(disk) => disk,
            Err(error) => {
                return (
                    409,
                    json!({"ok":false,"message":format!("Cannot fingerprint native manager source: {error}")}),
                )
            }
        };
        if expected.len() != 64
            || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
            || disk.as_ref().is_some_and(|disk| disk != &expected)
        {
            return (
                409,
                json!({"ok": false, "message": "Supervisor reload fingerprint does not match native source.",
                       "expectedFingerprint": expected, "diskFingerprint": disk}),
            );
        }
        let candidate_path = match self.reload_selection(Some(&expected)) {
            ReloadSelection::Selected(path) => path,
            // A refusal is a NAMED answer, never a quiet fallback to whatever
            // image happens to sit first on the ladder. This is the one fact
            // that turned a release unit into a dev host on 2026-12-13: the
            // requested generation was only compiled into `target/debug`, the
            // ladder fell through to it, and nothing in the reply said so.
            ReloadSelection::Refused(refusal) => {
                // One refusal is not a refusal: the requested generation is the
                // one THIS process already executes, and the file at our own
                // path still holds the bytes we execute. Nothing can be re-exec'd
                // and nothing needs to be. Asked only AFTER the ladder (so a
                // freshly published candidate that reports the same generation
                // is still adopted above) and keyed on the bytes (so a rebuilt
                // image that only claims the generation is not mistaken for a
                // no-op).
                //
                // `is_absence()` is the load-bearing part: this quiet answer may
                // rest ONLY on a ladder that probed every candidate and found
                // none reporting the generation. A candidate whose probe could
                // not run leaves the generation UNKNOWN, and an unknown answered
                // as `reloading: false` is how a failed measurement became
                // "there is nothing to do" (2 of ~8 full-suite runs, 2026-12-14).
                if refusal.is_absence()
                    && refusal.generation == self.source_fingerprint
                    && crate::certification::sha256_file(&self.executable)
                        .ok()
                        .as_deref()
                        == Some(self.binary_sha256.as_str())
                {
                    return (
                        200,
                        json!({"ok": true, "reloading": false,
                               "sourceFingerprint": expected,
                               "binarySha256": self.binary_sha256}),
                    );
                }
                *self
                    .reload_refusal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some((refusal.clone(), now()));
                audit_log("supervisor_reload_refused", refusal.to_json());
                slog!(Warning, "{}", refusal.reason);
                return (
                    409,
                    json!({
                        "ok": false, "reloading": false,
                        "expectedFingerprint": expected,
                        "message": refusal.reason,
                        "refusal": refusal.to_json(),
                    }),
                );
            }
        };
        let Ok(image) = std::fs::File::open(&candidate_path) else {
            return (
                409,
                json!({"ok": false, "message": "Could not open the installed lifecycle manager executable."}),
            );
        };
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", image.as_raw_fd()));
        let Ok(candidate_sha256) = crate::certification::sha256_file(&pinned) else {
            return (
                409,
                json!({"ok": false, "message": "Could not read the installed lifecycle manager executable."}),
            );
        };
        if expected == self.source_fingerprint && candidate_sha256 == self.binary_sha256 {
            return (
                200,
                json!({"ok": true, "reloading": false, "sourceFingerprint": expected,
                       "binarySha256": candidate_sha256}),
            );
        }
        // The selected image must ANSWER with the requested generation, and its
        // bytes must not have moved under us. A probe that could not run is a
        // refusal that NAMES the failure — never "it is built from another
        // source", which is a claim about bytes nobody read.
        match probe_source_fingerprint(&candidate_path) {
            CandidateProbe::Reported(reported) if reported == expected => {}
            CandidateProbe::Reported(reported) => {
                return (
                    409,
                    json!({
                        "ok":false,"reloading":false,
                        "message":"The installed manager must be built from the expected native source before reloading.",
                        "expectedFingerprint":expected,
                        "candidateFingerprint":reported,
                    }),
                )
            }
            CandidateProbe::NoExecutable => {
                return (
                    409,
                    json!({
                        "ok":false,"reloading":false,
                        "message":format!(
                            "Could not probe the selected manager image {}: there is no executable file at that path.",
                            candidate_path.display()
                        ),
                        "expectedFingerprint":expected,
                    }),
                )
            }
            CandidateProbe::Unprobed(detail) => {
                return (
                    409,
                    json!({
                        "ok":false,"reloading":false,
                        "message":format!(
                            "Could not read the source generation of the selected manager image {}: {detail}",
                            candidate_path.display()
                        ),
                        "expectedFingerprint":expected,
                    }),
                )
            }
        }
        if crate::certification::sha256_file(&candidate_path)
            .ok()
            .as_deref()
            != Some(candidate_sha256.as_str())
            || crate::certification::sha256_file(&pinned).ok().as_deref()
                != Some(candidate_sha256.as_str())
        {
            return (
                409,
                json!({
                    "ok":false,"reloading":false,
                    "message":"The installed manager executable changed before it could be re-exec'd.",
                    "expectedFingerprint":expected,
                }),
            );
        }
        let mut pending = self
            .reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.is_some() {
            return (
                409,
                json!({"ok": false, "reloading": false, "sourceFingerprint": expected, "message": "Supervisor reload is already in progress."}),
            );
        }
        // WHO asked, in a closed set. `source` stays as the caller's own
        // provenance text but never decides attribution: on 2026-12-13 the only
        // attribution a re-exec left behind was a free-text `source`, and after
        // the exec even that was gone. A request that names nothing in the set
        // is recorded as `unknown` — present, not absent.
        let requested_by = ReloadRequester::parse(body.get("requestedBy").and_then(Value::as_str));
        let accepted_at = now();
        let request_id = body
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| ReloadRecord::mint_request_id(requested_by, accepted_at));
        let candidate_mtime_ms = std::fs::metadata(&candidate_path)
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since_epoch| since_epoch.as_millis() as i64);
        let record = ReloadRecord {
            request_id: request_id.clone(),
            requested_by,
            candidate: candidate_path.to_string_lossy().into_owned(),
            candidate_sha256: candidate_sha256.clone(),
            candidate_mtime_ms,
            // How old the bytes being promoted were when somebody asked: the
            // measurement that makes "a build promoted bytes 26s after writing
            // them" checkable instead of deniable.
            candidate_age_s: candidate_mtime_ms
                .map(|millis| (accepted_at - (millis as f64) / 1000.0).max(0.0)),
            prev_path: self.executable.to_string_lossy().into_owned(),
            prev_sha256: self.binary_sha256.clone(),
            source: source.to_owned(),
            at: accepted_at,
        };
        // Journal BEFORE the exec: the image this reload creates reads this file
        // at startup, so `/health` can name the reload that created it even
        // though `/reload` re-execs in place and in-memory state cannot survive.
        //
        // Not a gate: a journal write that fails must not make a reload silent,
        // and must not block one either. The record is kept in memory for the
        // window between here and the exec, and the log line below says out loud
        // that the durable half is missing.
        {
            let mut journal = self
                .reload_journal
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Err(error) = journal.record(record.clone()) {
                slog!(
                    Warning,
                    "live reload attribution could not be journaled ({error}); it survives only until this process re-execs"
                );
            }
        }
        let request = json!({"projectPath": realpath(project), "expectedFingerprint": expected,
            "binarySha256": candidate_sha256, "source": source,
            "requestedBy": requested_by.as_str(), "requestId": request_id,
            "requestedAt": accepted_at});
        audit_log("supervisor_reload_requested", record.to_json());
        if requested_by == ReloadRequester::Unknown {
            slog!(
                Warning,
                "live reload requested with no requester in the closed set ({}): requestId={request_id} source={source:?} replaces {} with {}; attribution reads `unknown` because the caller named nothing",
                ReloadRequester::ALL
                    .iter()
                    .map(|requester| requester.as_str())
                    .collect::<Vec<_>>()
                    .join("|"),
                record.prev_path,
                record.candidate
            );
        }
        *pending = Some(PendingReload {
            request: request.as_object().unwrap().clone(),
            record,
            image,
        });
        drop(pending);
        // The accept loop exits after this response flushes; main re-execs.
        self.request_shutdown();
        (
            202,
            json!({"ok": true, "reloading": true, "sourceFingerprint": expected,
                   "binarySha256": candidate_sha256,
                   "requestedBy": requested_by.as_str(), "requestId": request_id}),
        )
    }

    fn schedule_deferred_restart(
        self: &Arc<Self>,
        project: &str,
        source: &str,
        requested_at: Option<f64>,
    ) -> bool {
        let project = realpath(project);
        let control_error = lifecycle_control_source_error(&project, Some(&json!(source)));
        if !control_error.is_empty() {
            slog!(Warning, "{control_error} project={project} source={source}");
            return false;
        }
        if !self
            .deferred
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project.clone())
        {
            return false;
        }
        let server = self.clone();
        let source = source.to_owned();
        let project_key = project.clone();
        let name = format!(
            "tofu-worker-restart-{}",
            Path::new(&project)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            // The caller can be the worker being replaced: let its client read the 202.
            sleep(0.35);
            let started = std::time::Instant::now();
            if let Some(manager) = server.manager(&project) {
                let wait_s = deferred_quiesce_max_wait_s(&source);
                slog!(Info, "deferred worker restart interruption policy project={project} source={source} maxWaitS={wait_s:.1}");
                // The same observation and the same rule as `POST /restart`
                // ([`Self::deferred_restart_gate`]). This door used to decide
                // quiescence from the front door's constant and approve
                // `application-restart` with zero probes; the decision now names
                // what the engine reported, and names the absence of a reading
                // just as loudly.
                let decision = Self::deferred_restart_gate(&manager, &source);
                let proceed = if decision.settles_quietly() {
                    slog!(
                        Info,
                        "deferred worker restart: nothing left to settle ({}) after {:.1}s, restarting project={project} source={source}",
                        decision.outcome,
                        decision.waited_s
                    );
                    true
                } else if !APPLICATION_RESTART_SOURCES.contains(&source.as_str()) {
                    slog!(
                        Warning,
                        "deferred worker restart cancelled: outcome={} settlement={} after {:.1}s project={project} source={source}; serving worker retained: {}",
                        decision.outcome,
                        decision.settlement(),
                        decision.waited_s,
                        decision.log_line()
                    );
                    false
                } else {
                    slog!(
                        Warning,
                        "deferred worker restart proceeding without observed quiescence: outcome={} settlement={} after {:.1}s project={project} source={source} (the requester already holds its 202; this line is the record of what the restart discarded)",
                        decision.outcome,
                        decision.settlement(),
                        decision.waited_s
                    );
                    true
                };
                if proceed {
                    let result = manager.restart(None, None, &source, requested_at, None);
                    let total = requested_at.map(|r| format!(" totalSinceRequest={:.1}s", now() - r)).unwrap_or_default();
                    if result.truthy("ok") {
                        slog!(
                            Info,
                            "deferred worker restart accepted project={project} source={source} managerElapsed={:.1}s{total}",
                            started.elapsed().as_secs_f64()
                        );
                    } else {
                        slog!(
                            Error,
                            "deferred worker restart refused project={project} managerElapsed={:.1}s{total}: {}",
                            started.elapsed().as_secs_f64(),
                            result.str_of("message")
                        );
                    }
                }
            }
            server
                .deferred
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&project);
        });
        if spawned.is_err() {
            self.deferred
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&project_key);
            return false;
        }
        true
    }

    /// Release process/port budget exactly once on ownership loss.
    fn retire_owned_workers(&self) {
        for (project, manager) in &self.managers {
            if !manager.worker_running() {
                continue;
            }
            let result = manager.stop("supervisor-ownership-lost");
            if !result.truthy("ok") {
                slog!(
                    Error,
                    "ownership-loss worker retirement failed project={project}: {}",
                    result.str_of("message")
                );
            }
        }
    }

    /// Bind, start monitors and serve until shutdown, reload or ownership loss.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) {
        for manager in self.managers.values() {
            let manager = manager.clone();
            let name = format!(
                "tofu-manager-{}",
                manager
                    .project
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            let _ = std::thread::Builder::new()
                .name(name)
                .spawn(move || manager.monitor_loop());
        }
        if self.config.allowlist.is_empty() {
            slog!(Warning, "TOFU_SUPERVISOR_PROJECTS is empty — no project is startable/stoppable until you allow-list one.");
        } else {
            slog!(
                Info,
                "Allow-listed projects: {}",
                self.config
                    .allowlist
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        slog!(
            Info,
            "Supervisor v{SUPERVISOR_VERSION} (rust tofu-manager) listening on {}:{}",
            self.config.host,
            self.config.port
        );
        let fd = listener.as_raw_fd();
        let mut ownership = crate::ownership::SupervisorOwnership::new(
            &self
                .config
                .source_root
                .join(crate::ownership::SENTINEL_RELATIVE),
            self.config.owner_pid,
        );
        let mut last_ownership_check = std::time::Instant::now();
        while !self.shutdown.load(Ordering::SeqCst) {
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut poll, 1, 100) };
            if ready > 0 {
                if let Ok((stream, _)) = listener.accept() {
                    // A reply is two sends (headers, then body); never hold the body for an ACK.
                    let _ = stream.set_nodelay(true);
                    let server = self.clone();
                    let _ = std::thread::Builder::new()
                        .name("tofu-manager-request".into())
                        .spawn(move || server.handle(stream));
                }
            }
            if last_ownership_check.elapsed().as_secs_f64() >= OWNERSHIP_POLL_SECONDS {
                last_ownership_check = std::time::Instant::now();
                let reason = ownership.lost();
                if !reason.is_empty() {
                    self.retire_owned_workers();
                    slog!(Warning, "{reason}; retiring detached manager.");
                    break;
                }
            }
        }
        // Let an in-flight reload response flush before the image is replaced.
        sleep(0.1);
        for manager in self.managers.values() {
            manager.close();
        }
    }

    /// Descriptors that must survive this manager's own exec.
    pub fn prepare_exec(&self) {
        for manager in self.managers.values() {
            for fd in manager.exec_retained_descriptors() {
                resident::retain_across_exec(fd);
            }
        }
    }
}

/// Candidate `tofu-manager` executables on disk for `source_root`, in
/// precedence order: explicit `TOFU_MANAGER_BINARY`, published release
/// `data/releases/manager-current/tofu-manager`, workspace release build
/// `target/release/tofu-manager`, and debug build `target/debug/tofu-manager`.
///
/// This is what EXISTS on the disk, not what may be selected: the debug rung is
/// listed (so a refusal can name it) but [`select_reload_candidate`] is the only
/// function that decides, and it never returns a `target/debug` image to a
/// serving release host.
pub fn manager_reload_candidates(source_root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if crate::server_binary::is_executable_file(&path) && !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if let Ok(explicit) = std::env::var("TOFU_MANAGER_BINARY") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            push_unique(PathBuf::from(trimmed));
        }
    }
    push_unique(source_root.join("data/releases/manager-current/tofu-manager"));
    push_unique(source_root.join("target/release/tofu-manager"));
    push_unique(source_root.join("target/debug/tofu-manager"));
    candidates
}

/// The explicit opt-in that lets a DEV HOST re-exec a `target/debug` image.
///
/// Unset — the only state a unit file, a deploy script or a shell inherits by
/// accident — refuses every `target/debug` candidate. A serving manager that is
/// not itself a dev host refuses them even with this variable set.
pub const DEV_RELOAD_OPT_IN_ENV: &str = "TOFU_ALLOW_DEV_RELOAD";

/// A rejected candidate's reason, as `/health` carries it.
pub const REFUSED_DEV_WITHOUT_OPT_IN: &str = "debug-build-without-opt-in";
pub const REFUSED_DEV_ON_SERVING_HOST: &str = "debug-build-never-serves-a-release-host";

/// Whether `candidate` is a workspace debug build (`target/debug/…`).
///
/// Decided by the path's STRUCTURE ([`crate::self_image::classify_path`]), so a
/// debug image copied to another name is still a debug image, and a candidate
/// under `target/debug/deps/` counts too.
pub fn is_dev_candidate(candidate: &Path) -> bool {
    crate::self_image::classify_path(&candidate.to_string_lossy())
        == crate::self_image::PATH_CLASS_WORKSPACE_DEBUG
}

/// Who is asking for a reload, and whether the operator opted in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReloadPolicy {
    /// The SERVING process is a dev host: a debug build, or an image mapped out
    /// of `target/debug/`. Measured by the process itself.
    pub serving_dev_host: bool,
    /// `TOFU_ALLOW_DEV_RELOAD` is set to a truthy value.
    pub allow_dev_reload: bool,
}

impl ReloadPolicy {
    /// The policy of the process asking: its own image, and the opt-in variable.
    pub fn from_environment() -> Self {
        Self::new(
            crate::self_image::SelfImage::current(),
            std::env::var(DEV_RELOAD_OPT_IN_ENV).ok().as_deref(),
        )
    }

    /// `opt_in` is the variable's raw value, or `None` when it is not set.
    pub fn new(image: &crate::self_image::SelfImage, opt_in: Option<&str>) -> Self {
        Self {
            serving_dev_host: image.is_debug()
                || image.path_class == crate::self_image::PATH_CLASS_WORKSPACE_DEBUG,
            allow_dev_reload: matches!(
                opt_in
                    .map(|value| value.trim().to_ascii_lowercase())
                    .as_deref(),
                Some("1" | "true" | "yes" | "on")
            ),
        }
    }

    /// A debug image may be re-exec'd only when BOTH hold: this process already
    /// is a dev host, and the operator asked for dev reloads explicitly. Neither
    /// alone is enough, so an unset variable is safe.
    pub fn may_select_dev(&self) -> bool {
        self.serving_dev_host && self.allow_dev_reload
    }
}

/// A candidate that was on disk but not selectable, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedCandidate {
    pub path: String,
    pub why: &'static str,
}

impl RejectedCandidate {
    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "why": self.why})
    }
}

/// A candidate whose `source-fingerprint` probe could not be completed.
///
/// Its generation is UNKNOWN: not absent, and not a different generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnprobedCandidate {
    pub path: String,
    /// What the attempt did instead of answering: the `exec` error, the exit
    /// status, or an answer that is not a generation.
    pub detail: String,
}

impl UnprobedCandidate {
    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "detail": self.detail})
    }
}

/// The clause a refusal appends when some rung could not be measured, so the
/// sentence never claims more than the ladder established.
fn unprobed_clause(unprobed: &[UnprobedCandidate]) -> String {
    if unprobed.is_empty() {
        return String::new();
    }
    format!("; could not probe {}", unprobed_names(unprobed))
}

/// Each unprobed candidate with what went wrong instead of an answer.
fn unprobed_names(unprobed: &[UnprobedCandidate]) -> String {
    unprobed
        .iter()
        .map(|candidate| format!("{} ({})", candidate.path, candidate.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Which fact a [`ReloadRefusal`] states.
///
/// Only [`ReloadRefusalKind::NoCandidate`] is an ABSENCE, and it is claimed only
/// when every candidate on the ladder was actually probed and none reported the
/// requested generation. The other two say something else, and neither may be
/// collapsed into "there is nothing to do": [`ReloadRefusal::is_absence`] is the
/// one predicate a caller may rest a quiet answer on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadRefusalKind {
    /// Every candidate answered, and none reports the generation.
    NoCandidate,
    /// A `target/debug` candidate reports the generation; the gate refuses to
    /// re-exec it. The generation's location is KNOWN.
    DevCandidateOnly,
    /// At least one candidate could not be probed, so the ladder cannot say
    /// whether the generation is published here. This is an unknown.
    Unprobed,
}

impl ReloadRefusalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoCandidate => "no-candidate",
            Self::DevCandidateOnly => "dev-candidate-only",
            Self::Unprobed => "unprobed",
        }
    }
}

/// The named refusal a reload answers with when no candidate may serve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadRefusal {
    /// Which fact this is. Only [`ReloadRefusalKind::NoCandidate`] is absence.
    pub kind: ReloadRefusalKind,
    /// The whole sentence, always starting `reload-refused: `. This is the
    /// name a log line, a `/health` reply and a `tofu ctl` error carry.
    pub reason: String,
    /// The source generation whose image was asked for.
    pub generation: String,
    /// Candidates the dev-host gate refused, with the reason each was refused.
    pub rejected: Vec<RejectedCandidate>,
    /// Candidates the ladder could not probe. Non-empty is the evidence that
    /// this refusal is NOT an absence.
    pub unprobed: Vec<UnprobedCandidate>,
}

impl ReloadRefusal {
    /// Whether this refusal positively established that nothing on the ladder
    /// holds the generation.
    ///
    /// Only this may license a quiet answer (the `200` `reloading: false`
    /// no-op). A dev-only refusal names where the generation IS, and an
    /// unprobed one says the ladder could not tell — reading either as "there
    /// is no candidate" is the same lie one layer below the requester verdict.
    pub fn is_absence(&self) -> bool {
        self.kind == ReloadRefusalKind::NoCandidate
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "reason": self.reason,
            "generation": self.generation,
            "rejected": self.rejected.iter().map(RejectedCandidate::to_json).collect::<Vec<_>>(),
            "unprobed": self.unprobed.iter().map(UnprobedCandidate::to_json).collect::<Vec<_>>(),
        })
    }
}

/// The outcome of asking the reload ladder for an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReloadSelection {
    Selected(PathBuf),
    Refused(ReloadRefusal),
}

impl ReloadSelection {
    pub fn selected(&self) -> Option<&Path> {
        match self {
            ReloadSelection::Selected(path) => Some(path),
            ReloadSelection::Refused(_) => None,
        }
    }

    pub fn refusal(&self) -> Option<&ReloadRefusal> {
        match self {
            ReloadSelection::Selected(_) => None,
            ReloadSelection::Refused(refusal) => Some(refusal),
        }
    }
}

/// Choose the image a reload may re-exec — or refuse by name.
///
/// Two rules, in this order:
///
/// 1. **A `target/debug` candidate is never selectable** unless
///    [`ReloadPolicy::may_select_dev`] says this is a dev host AND the operator
///    opted in. That is the fix for 2026-12-13: the ladder's third rung was a
///    debug build, the requested generation existed only there, and `execve`
///    preserved the pid so the release unit kept looking like a release launch.
/// 2. **No silent fallback.** A requested generation that no selectable
///    candidate reports is refused by name
///    (`reload-refused: no published candidate for generation <id>`), and a
///    generation that only a refused dev candidate reports names that path and
///    the opt-in that would allow it. The old code returned the first candidate
///    on the ladder instead, which is how a wrong image became the serving one
///    with no record of the choice.
///
/// Every candidate is PROBED — the only verb a candidate manager answers is
/// `source-fingerprint`, which means executing it — and each probe lands in one
/// of THREE states ([`CandidateProbe`]): it answered with the generation, it
/// answered with another one (or there is no executable file there), or it
/// could not be probed at all. The last one is an unknown ([`ReloadRefusalKind::
/// Unprobed`]): it never contributes to an absence, so an `exec` that failed
/// under load cannot be reported as "nothing on disk was built from this".
pub fn select_reload_candidate(
    source_root: &Path,
    expected_fingerprint: Option<&str>,
    serving_executable: Option<&Path>,
    policy: ReloadPolicy,
) -> ReloadSelection {
    let mut candidates = manager_reload_candidates(source_root);
    if let Some(serving) = serving_executable {
        if !candidates.iter().any(|candidate| candidate == serving) {
            candidates.push(serving.to_path_buf());
        }
    }
    let expected = expected_fingerprint
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let generation = expected.unwrap_or_default().to_owned();

    // Which rungs this host MAY exec is decided before anything is probed. A
    // refused candidate is still probed: the generation it reports is the fact
    // a dev-only refusal names.
    let mut rejected = Vec::new();
    let mut selectable = Vec::new();
    for candidate in candidates {
        if is_dev_candidate(&candidate) && !policy.may_select_dev() {
            rejected.push(RejectedCandidate {
                path: candidate.to_string_lossy().into_owned(),
                why: if policy.serving_dev_host {
                    REFUSED_DEV_WITHOUT_OPT_IN
                } else {
                    REFUSED_DEV_ON_SERVING_HOST
                },
            });
            continue;
        }
        selectable.push(candidate);
    }
    let refusal = |kind: ReloadRefusalKind, reason: String, unprobed: Vec<UnprobedCandidate>| {
        ReloadSelection::Refused(ReloadRefusal {
            kind,
            reason,
            generation: generation.clone(),
            rejected: rejected.clone(),
            unprobed,
        })
    };

    let Some(expected) = expected else {
        return match selectable.into_iter().next() {
            Some(path) => ReloadSelection::Selected(path),
            None => refusal(
                ReloadRefusalKind::NoCandidate,
                "reload-refused: no selectable manager candidate is installed for this source tree"
                    .to_owned(),
                Vec::new(),
            ),
        };
    };

    // State (c) is accumulated, never inferred: a candidate the ladder could not
    // measure is kept as evidence, so a refusal can name it instead of counting
    // it as a rung that "reported nothing".
    let mut unprobed: Vec<UnprobedCandidate> = Vec::new();
    let record =
        |candidate: &Path, probe: CandidateProbe, unprobed: &mut Vec<UnprobedCandidate>| {
            if let CandidateProbe::Unprobed(detail) = probe {
                unprobed.push(UnprobedCandidate {
                    path: candidate.to_string_lossy().into_owned(),
                    detail,
                });
            }
        };

    // State (a): a selectable candidate that ANSWERED with the generation. A
    // positive answer wins even when another rung could not be probed — we do
    // have an image built from the requested source.
    for candidate in &selectable {
        let probe = probe_source_fingerprint(candidate);
        if probe.reported() == Some(expected) {
            return ReloadSelection::Selected(candidate.clone());
        }
        record(candidate, probe, &mut unprobed);
    }
    // The same three states for the rungs the dev-host gate refused: a refused
    // candidate can still PROVE where the generation lives, or leave it unknown.
    let mut dev_reports = None;
    for candidate in &rejected {
        let probe = probe_source_fingerprint(Path::new(&candidate.path));
        if probe.reported() == Some(expected) && dev_reports.is_none() {
            dev_reports = Some(candidate.clone());
            continue;
        }
        record(Path::new(&candidate.path), probe, &mut unprobed);
    }
    // A generation the ladder DID locate on a refused dev candidate is refused
    // with the place named — the operator's next move is the opt-in, not a
    // search. It is not an absence either: something does report it.
    if let Some(candidate) = dev_reports {
        let clause = unprobed_clause(&unprobed);
        let reason = match candidate.why {
            REFUSED_DEV_WITHOUT_OPT_IN => format!(
                "reload-refused: generation {expected} is built at {} (debug build); \
                 set {DEV_RELOAD_OPT_IN_ENV}=1 to select it on this dev host{clause}",
                candidate.path
            ),
            _ => format!(
                "reload-refused: generation {expected} is built at {} (debug build); \
                 a serving manager never re-execs a target/debug image{clause}",
                candidate.path
            ),
        };
        return refusal(ReloadRefusalKind::DevCandidateOnly, reason, unprobed);
    }
    // State (c) decides the verdict: the ladder could not measure at least one
    // rung, so it cannot claim that nothing here is built from the generation.
    if !unprobed.is_empty() {
        let reason = format!(
            "reload-refused: could not probe {} for generation {expected}, \
             so whether it is published here is unknown",
            unprobed_names(&unprobed)
        );
        return refusal(ReloadRefusalKind::Unprobed, reason, unprobed);
    }
    // State (b) for every rung: an absence, and the only kind that is one.
    refusal(
        ReloadRefusalKind::NoCandidate,
        format!("reload-refused: no published candidate for generation {expected}"),
        unprobed,
    )
}

/// What ONE `source-fingerprint` probe established about one candidate.
///
/// The three states exist because the probe EXECUTES the candidate, and an
/// execution can fail: `execve` may be refused (a shebang whose interpreter is
/// gone, a lost permission, a fork that the kernel refused under load), the
/// candidate may exit non-zero, or it may print something that is not a
/// generation. All of those are [`CandidateProbe::Unprobed`] — the generation is
/// UNKNOWN. Only [`CandidateProbe::Reported`] of another generation and
/// [`CandidateProbe::NoExecutable`] may count towards an absence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidateProbe {
    /// The candidate ran and reported this generation.
    Reported(String),
    /// There is no executable file at this rung. A definite fact from `stat`:
    /// there is nothing here to probe and nothing here built from anything.
    NoExecutable,
    /// The probe was attempted and could not produce an answer.
    Unprobed(String),
}

impl CandidateProbe {
    /// The generation, when the probe actually produced one. `None` here is
    /// "no answer", which is why it is never an absence: callers must match
    /// [`CandidateProbe::Unprobed`] themselves to keep the failure's detail.
    pub fn reported(&self) -> Option<&str> {
        match self {
            Self::Reported(reported) => Some(reported),
            Self::NoExecutable | Self::Unprobed(_) => None,
        }
    }
}

/// Ask `candidate` for its compiled-in generation (`source-fingerprint`).
///
/// The answer is three-valued on purpose. This function used to return
/// `Option<String>`, which has only two: everything that prevented a
/// measurement was reported as [`CandidateProbe::NoExecutable`]-shaped `None`,
/// which the ladder then read as "this candidate reports no generation" and
/// [`Server::reload`] collapsed into `200` `"reloading": false`. A failed
/// measurement is not an absence; see [`CandidateProbe`].
pub fn probe_source_fingerprint(candidate: &Path) -> CandidateProbe {
    if !crate::server_binary::is_executable_file(candidate) {
        return CandidateProbe::NoExecutable;
    }
    let output = match std::process::Command::new(candidate)
        .arg("source-fingerprint")
        .output()
    {
        Ok(output) => output,
        Err(error) => return CandidateProbe::Unprobed(format!("executing it failed: {error}")),
    };
    if !output.status.success() {
        return CandidateProbe::Unprobed(format!(
            "`source-fingerprint` did not succeed ({})",
            output.status
        ));
    }
    match String::from_utf8(output.stdout) {
        Ok(text) if !text.trim().is_empty() => CandidateProbe::Reported(text.trim().to_owned()),
        Ok(_) => CandidateProbe::Unprobed("`source-fingerprint` printed no generation".to_owned()),
        Err(error) => CandidateProbe::Unprobed(format!(
            "`source-fingerprint` printed bytes that are not a generation: {error}"
        )),
    }
}

/// Whether the reload ladder may select an image reporting
/// `expected_fingerprint` for `source_root`.
///
/// Asks the same [`select_reload_candidate`] the manager asks, so a client that
/// uses this to skip a doomed reload also skips one the dev-host gate will
/// refuse: a `target/debug` candidate alone does not answer `true` on a host
/// that may not re-exec it.
///
/// A candidate whose probe could not run also answers `false`: this is a
/// precheck that decides whether to attempt a reload, never an assertion that no
/// candidate exists. The manager's own refusal is the authority on that (it
/// carries `kind` and the `unprobed[]` evidence).
pub fn has_reload_candidate_matching(source_root: &Path, expected_fingerprint: &str) -> bool {
    select_reload_candidate(
        source_root,
        Some(expected_fingerprint),
        None,
        ReloadPolicy::from_environment(),
    )
    .selected()
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_port_parses_the_effective_environment_value() {
        assert_eq!(parse_supervisor_port(None), DEFAULT_PORT);
        assert_eq!(parse_supervisor_port(Some("")), DEFAULT_PORT);
        assert_eq!(parse_supervisor_port(Some("0")), DEFAULT_PORT);
        assert_eq!(parse_supervisor_port(Some("not-a-port")), DEFAULT_PORT);
        assert_eq!(parse_supervisor_port(Some(" 18001 ")), 18001);
    }

    #[test]
    fn reload_notices_a_new_binary_even_when_source_fingerprint_is_unchanged() {
        let root =
            std::env::temp_dir().join(format!("tofu-manager-reload-image-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let config = Config {
            source_root: root.clone(),
            allowlist: BTreeSet::new(),
            host: "127.0.0.1".into(),
            port: 0,
            owner_pid: None,
        };
        let mut server = Server::new(config).unwrap();
        let instance = Arc::get_mut(&mut server).unwrap();
        instance.executable = root.join("tofu-manager");
        std::fs::write(&instance.executable, b"loaded image").unwrap();
        instance.binary_sha256 = crate::certification::sha256_file(&instance.executable).unwrap();
        let payload = json!({"expectedFingerprint": instance.source_fingerprint});
        let (status, unchanged) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 200);
        assert_eq!(unchanged["reloading"], false);
        let write_candidate = |digest: &str| {
            write_executable(
                &server.executable,
                &format!("#!/bin/sh\nprintf '%s\\n' '{digest}'\n"),
            );
        };
        write_candidate(&"0".repeat(64));
        let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 409, "{refused}");
        assert!(server.reload_request().is_none());
        write_candidate(&server.source_fingerprint);
        let (status, changed) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 202);
        assert_eq!(changed["reloading"], true);
        assert_ne!(changed["binarySha256"], unchanged["binarySha256"]);
        assert_eq!(
            server.reload_request().unwrap()["binarySha256"],
            changed["binarySha256"]
        );
        let replacement = root.join("other-image");
        std::fs::write(&replacement, b"another publication").unwrap();
        std::fs::rename(replacement, &server.executable).unwrap();
        let (_, pinned) = server.pending_exec().unwrap();
        assert_eq!(
            changed["binarySha256"],
            crate::certification::sha256_file(&pinned).unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reload_follows_rotated_manager_current_symlink() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!(
            "tofu-manager-reload-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let old_dir = root.join("data/releases/manager/old");
        let new_dir = root.join("data/releases/manager/new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_bin = old_dir.join("tofu-manager");
        let new_bin = new_dir.join("tofu-manager");
        write_executable(&old_bin, "#!/bin/sh\necho old\n");

        let config = Config {
            source_root: root.clone(),
            allowlist: BTreeSet::new(),
            host: "127.0.0.1".into(),
            port: 0,
            owner_pid: None,
        };
        let mut server = Server::new(config).unwrap();
        let instance = Arc::get_mut(&mut server).unwrap();
        // Simulate Linux /proc/self/exe having dereferenced the old symlink target.
        instance.executable = old_bin.clone();
        instance.binary_sha256 = crate::certification::sha256_file(&old_bin).unwrap();

        let fp = server.source_fingerprint.clone();
        write_candidate(&new_bin, &fp);
        symlink(&new_dir, root.join("data/releases/manager-current")).unwrap();

        let payload = json!({"expectedFingerprint": fp});
        let (status, resp) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 202, "{resp}");
        assert_eq!(resp["reloading"], true);
        assert_eq!(
            resp["binarySha256"],
            crate::certification::sha256_file(&new_bin).unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reload_selects_matching_target_release_when_manager_current_is_stale() {
        let root = std::env::temp_dir().join(format!(
            "tofu-manager-reload-stale-release-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let published_dir = root.join("data/releases/manager-current");
        let target_release = root.join("target/release");
        std::fs::create_dir_all(&published_dir).unwrap();
        std::fs::create_dir_all(&target_release).unwrap();

        let stale_fp = "a".repeat(64);
        let published_bin = published_dir.join("tofu-manager");
        write_candidate(&published_bin, &stale_fp);

        let config = Config {
            source_root: root.clone(),
            allowlist: BTreeSet::new(),
            host: "127.0.0.1".into(),
            port: 0,
            owner_pid: None,
        };
        let mut server = Server::new(config).unwrap();
        let instance = Arc::get_mut(&mut server).unwrap();
        let expected_fp = instance.source_fingerprint.clone();
        instance.executable = published_bin.clone();
        instance.binary_sha256 = crate::certification::sha256_file(&published_bin).unwrap();
        instance.source_fingerprint = stale_fp.clone();

        // With only a stale published release and a stale target/release binary,
        // POST /reload must still refuse with 409.
        let built_bin = target_release.join("tofu-manager");
        write_candidate(&built_bin, &"b".repeat(64));

        let payload = json!({"expectedFingerprint": expected_fp});
        let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 409, "{refused}");
        assert!(server.reload_request().is_none());

        // Once target/release/tofu-manager matches expectedFingerprint, reload
        // must pick it instead of failing 409 on the stale manager-current.
        write_candidate(&built_bin, &expected_fp);

        let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["reloading"], true);
        assert_eq!(
            accepted["binarySha256"],
            crate::certification::sha256_file(&built_bin).unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Write an executable `tofu-manager` stand-in whose `source-fingerprint`
    /// probe CANNOT RUN: `execve` fails because the interpreter its shebang
    /// names does not exist. Deterministic — no load, no timing, no retry.
    /// Write `content` to `path` as a `0700` executable — from a CHILD process.
    ///
    /// Not `std::fs::write`. This test binary is multi-threaded, and while one
    /// thread holds a descriptor open for writing, another thread's `clone`
    /// inherits that descriptor (its `CLOEXEC` close happens inside `execve`, and
    /// under load the cloned child can be preempted before it gets there). A
    /// later `execve` of the same file then fails with `ETXTBSY` ("Text file
    /// busy") although this process closed it long ago: measured as 543 of 4000
    /// write-then-exec rounds while other threads spawn, and as the
    /// 2-of-8-full-suite-runs probe failure the ladder used to report as "no
    /// published candidate". A writer that lives only in a child we `wait()` for
    /// cannot be inherited by anyone, so the probe that follows sees either an
    /// executable file or a definite absence: 0 of 4000 rounds with this helper.
    fn write_executable(path: &Path, content: &str) {
        use std::io::Write as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"cat > "$1" && chmod 700 "$1""#)
            .arg("sh")
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "could not write {path:?} as an executable"
        );
    }

    /// Write an executable `tofu-manager` stand-in whose `source-fingerprint`
    /// probe CANNOT RUN: `execve` fails because the interpreter its shebang
    /// names does not exist. Deterministic — no load, no timing, no retry.
    fn write_unprobeable_candidate(path: &Path) {
        write_executable(
            path,
            &format!(
                "#!/nonexistent/tofu-cannot-run-{}-interpreter\nprintf '%s\\n' '{f}'\n",
                std::process::id(),
                f = "f".repeat(64)
            ),
        );
    }

    /// Write an executable `tofu-manager` stand-in that reports `fingerprint`
    /// for `source-fingerprint` — the one verb the reload ladder asks.
    fn write_candidate(path: &Path, fingerprint: &str) {
        write_executable(
            path,
            &format!("#!/bin/sh\nprintf '%s\\n' '{fingerprint}'\n"),
        );
    }

    /// A release host: it may never re-exec a `target/debug` image.
    const RELEASE_HOST: ReloadPolicy = ReloadPolicy {
        serving_dev_host: false,
        allow_dev_reload: false,
    };
    const DEV_HOST_NO_OPT_IN: ReloadPolicy = ReloadPolicy {
        serving_dev_host: true,
        allow_dev_reload: false,
    };
    const DEV_HOST_OPTED_IN: ReloadPolicy = ReloadPolicy {
        serving_dev_host: true,
        allow_dev_reload: true,
    };

    fn scratch_server(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "tofu-manager-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// A server for `root` whose own image is `serving` and whose dev-host gate
    /// is `policy`.
    ///
    /// Production `Server::new` reads both from this process (`/proc/self/exe`
    /// and `TOFU_ALLOW_DEV_RELOAD`); a test names them so the decision never
    /// depends on whether the test binary itself is a debug build, and no test
    /// mutates process-global environment.
    fn server_with(root: &Path, serving: &Path, policy: ReloadPolicy) -> Arc<Server> {
        let mut server = Server::new(Config {
            source_root: root.to_path_buf(),
            allowlist: BTreeSet::new(),
            host: "127.0.0.1".into(),
            port: 0,
            owner_pid: None,
        })
        .unwrap();
        let instance = Arc::get_mut(&mut server).unwrap();
        instance.executable = serving.to_path_buf();
        instance.binary_sha256 = crate::certification::sha256_file(serving).unwrap_or_default();
        instance.reload_policy = policy;
        server
    }

    fn health_of(server: &Server) -> Value {
        let request = Request {
            method: "GET".into(),
            path: "/health".into(),
            query: BTreeMap::new(),
            body: Vec::new(),
            version: "HTTP/1.1".into(),
            raw_target: "/health".into(),
        };
        let (status, payload) = server.route_get(&request);
        assert_eq!(status, 200);
        payload
    }

    /// The ladder that put a debug image under a release unit's Main PID, now
    /// refused by name.
    ///
    /// The candidate list is the REAL [`manager_reload_candidates`] answer (not
    /// hand-built): published `manager-current`, then `target/release`, then
    /// `target/debug`. The published release and the workspace release build are
    /// both stale, and the requested generation exists only at
    /// `target/debug/tofu-manager` — the exact shape that let the third rung win
    /// on 2026-12-13.
    #[test]
    fn a_generation_only_the_debug_build_has_is_refused_by_name() {
        let root = scratch_server("reload-debug-rung");
        let generation = "c".repeat(64);
        let stale = "b".repeat(64);
        let published = root.join("data/releases/manager-current/tofu-manager");
        let release = root.join("target/release/tofu-manager");
        let debug = root.join("target/debug/tofu-manager");
        write_candidate(&published, &stale);
        write_candidate(&release, &stale);
        write_candidate(&debug, &generation);
        // The serving image is the release build that was launched; nothing
        // published or built from the new generation exists outside target/debug.
        let serving = root.join("data/releases/manager-current/tofu-manager");
        let server = server_with(&root, &serving, RELEASE_HOST);

        let candidates = manager_reload_candidates(&root);
        assert_eq!(
            candidates,
            vec![published.clone(), release, debug.clone()],
            "the real ladder, in precedence order: {candidates:?}"
        );

        let selection = server.reload_selection(Some(&generation));
        let refusal = selection.refusal().unwrap_or_else(|| {
            panic!("the ladder selected {selection:?} for a debug-only generation")
        });
        println!("REFUSED: {}", refusal.reason);
        assert!(
            refusal.reason.starts_with("reload-refused: "),
            "a refusal must be named: {}",
            refusal.reason
        );
        assert!(
            refusal.reason.contains(debug.to_string_lossy().as_ref()),
            "the refusal must name the debug image it refused: {}",
            refusal.reason
        );
        assert!(
            refusal.reason.contains("debug build"),
            "the refusal must say why: {}",
            refusal.reason
        );
        assert_eq!(refusal.generation, generation);
        assert_eq!(refusal.rejected.len(), 1, "{refusal:?}");
        assert_eq!(refusal.rejected[0].path, debug.to_string_lossy());
        assert_eq!(refusal.rejected[0].why, REFUSED_DEV_ON_SERVING_HOST);

        // End to end: POST /reload refuses, tells the caller the same sentence,
        // and starts no re-exec.
        let payload = json!({"expectedFingerprint": generation});
        let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 409, "{refused}");
        assert_eq!(refused["reloading"], json!(false));
        assert_eq!(refused["message"], json!(refusal.reason));
        assert_eq!(
            refused["refusal"]["rejected"][0]["why"],
            json!(REFUSED_DEV_ON_SERVING_HOST)
        );
        assert!(
            server.reload_request().is_none(),
            "a refusal must not queue an exec"
        );

        // ... and the refusal is on /health, not only in the 409 body.
        let health = health_of(&server);
        assert_eq!(
            health["reload"]["lastRefusal"]["reason"],
            json!(refusal.reason)
        );
        assert_eq!(health["reload"]["devHost"], json!(false));
        assert_eq!(health["reload"]["devCandidateSelectable"], json!(false));
        assert_eq!(health["reload"]["optIn"], json!(DEV_RELOAD_OPT_IN_ENV));
        assert!(health["reload"]["refusedAt"].as_f64().unwrap_or(0.0) > 0.0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The dev-host gate is a conjunction, and it is not a blanket deny: a
    /// release host refuses a debug image even when the operator opted in, a dev
    /// host refuses it while the opt-in is unset, and a dev host that opted in
    /// gets the debug image it asked for.
    #[test]
    fn only_a_dev_host_that_opted_in_may_select_a_debug_candidate() {
        let root = scratch_server("reload-dev-gate");
        let generation = "d".repeat(64);
        let debug = root.join("target/debug/tofu-manager");
        write_candidate(&debug, &generation);
        assert!(is_dev_candidate(&debug));
        // Published and workspace releases are both stale, as they were on
        // 2026-12-13: the requested generation exists ONLY at target/debug.
        let serving = root.join("data/releases/manager-current/tofu-manager");
        write_candidate(&serving, &"e".repeat(64));

        let select = |policy: ReloadPolicy| {
            select_reload_candidate(&root, Some(&generation), Some(&serving), policy)
        };

        // A serving RELEASE host never re-execs a debug image, opt-in or not.
        let never = select(ReloadPolicy {
            serving_dev_host: false,
            allow_dev_reload: true,
        });
        assert_eq!(
            never.refusal().map(|r| r.rejected[0].why),
            Some(REFUSED_DEV_ON_SERVING_HOST),
            "{never:?}"
        );

        // A dev host without the explicit opt-in refuses it too, and names the
        // variable rather than falling back to the debug build.
        let unset = select(DEV_HOST_NO_OPT_IN);
        let refusal = unset.refusal().expect("the debug rung must be refused");
        assert_eq!(refusal.rejected[0].why, REFUSED_DEV_WITHOUT_OPT_IN);
        assert!(
            refusal.reason.contains(DEV_RELOAD_OPT_IN_ENV),
            "the refusal must name the opt-in: {}",
            refusal.reason
        );

        // The opt-in is honoured only on a dev host: that is what makes it an
        // explicit development choice rather than a production bypass.
        assert_eq!(select(DEV_HOST_OPTED_IN).selected(), Some(debug.as_path()));

        // The variable's own reader: unset, empty and "0" are all OFF.
        let image = crate::self_image::SelfImage::current();
        assert!(!ReloadPolicy::new(image, None).allow_dev_reload);
        assert!(!ReloadPolicy::new(image, Some("")).allow_dev_reload);
        assert!(!ReloadPolicy::new(image, Some("0")).allow_dev_reload);
        assert!(ReloadPolicy::new(image, Some(" 1 ")).allow_dev_reload);
        assert!(ReloadPolicy::new(image, Some("true")).allow_dev_reload);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A generation that no selectable candidate reports is refused BY NAME —
    /// never satisfied with whatever image sits first on the ladder.
    #[test]
    fn a_generation_no_candidate_reports_is_refused_by_name() {
        let root = scratch_server("reload-no-candidate");
        let stale = "e".repeat(64);
        let published = root.join("data/releases/manager-current/tofu-manager");
        let release = root.join("target/release/tofu-manager");
        write_candidate(&published, &stale);
        write_candidate(&release, &stale);
        let server = server_with(&root, &published, RELEASE_HOST);

        let generation = "f".repeat(64);
        let payload = json!({"expectedFingerprint": generation});
        let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 409, "{refused}");
        let expected =
            format!("reload-refused: no published candidate for generation {generation}");
        assert_eq!(refused["message"], json!(expected));
        assert_eq!(refused["refusal"]["reason"], json!(expected));
        assert!(server.reload_request().is_none());

        let health = health_of(&server);
        assert_eq!(health["reload"]["lastRefusal"]["reason"], json!(expected));
        assert_eq!(
            health["reload"]["lastRefusal"]["generation"],
            json!(generation)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The ladder's three states, each pinned by a probe that cannot be argued
    /// with: an ANSWERED match, and ANSWERED non-match, and a probe that could
    /// not run. Only the middle one may ever be read as absent.
    #[test]
    fn only_a_probed_non_match_is_an_absence() {
        let root = scratch_server("reload-probe-states");
        let generation = "a".repeat(64);
        let other = "b".repeat(64);
        let published = root.join("data/releases/manager-current/tofu-manager");

        // (a) probed: this is the candidate.
        write_candidate(&published, &generation);
        let selected = select_reload_candidate(&root, Some(&generation), None, RELEASE_HOST);
        assert_eq!(selected.selected(), Some(published.as_path()));
        assert!(selected.refusal().is_none());

        // (b) probed: there is no candidate — the rung answered with another
        // generation, and every rung was actually measured, so this IS absence.
        let absent = select_reload_candidate(&root, Some(&other), None, RELEASE_HOST);
        let absent = absent.refusal().expect("no candidate reports it");
        assert_eq!(absent.kind, ReloadRefusalKind::NoCandidate);
        assert!(absent.is_absence());
        assert!(absent.unprobed.is_empty(), "{}", absent.reason);
        assert_eq!(
            absent.reason,
            format!("reload-refused: no published candidate for generation {other}")
        );

        // (c) I could not probe. Same directory layout, same request, only the
        // candidate's ability to RUN differs — and the verdict is not absence.
        write_unprobeable_candidate(&published);
        let unknown = select_reload_candidate(&root, Some(&other), None, RELEASE_HOST);
        let unknown = unknown
            .refusal()
            .expect("a failed probe is not a selection");
        assert_eq!(unknown.kind, ReloadRefusalKind::Unprobed);
        assert_eq!(unknown.kind.as_str(), "unprobed");
        assert!(!unknown.is_absence(), "{}", unknown.reason);
        assert_eq!(unknown.unprobed.len(), 1, "{}", unknown.reason);
        assert_eq!(unknown.unprobed[0].path, published.to_string_lossy());
        assert!(
            unknown
                .reason
                .contains(&published.to_string_lossy().into_owned()),
            "the unknown must name the path it could not measure: {}",
            unknown.reason
        );
        assert!(
            !unknown.reason.contains("no published candidate"),
            "a failed probe may never be worded as an absence: {}",
            unknown.reason
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A rung the ladder could not measure does not outrank a rung that
    /// ANSWERED: a candidate reporting the generation is still the image to
    /// re-exec, and the failed probe is not a reason to refuse it.
    #[test]
    fn a_probe_that_could_not_run_does_not_hide_the_candidate_that_answered() {
        let root = scratch_server("reload-unprobed-beside-match");
        let generation = "d".repeat(64);
        write_unprobeable_candidate(&root.join("data/releases/manager-current/tofu-manager"));
        let release = root.join("target/release/tofu-manager");
        write_candidate(&release, &generation);
        let selection = select_reload_candidate(&root, Some(&generation), None, RELEASE_HOST);
        assert_eq!(selection.selected(), Some(release.as_path()));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Nothing at a rung is a definite fact (`stat`), not a failed measurement:
    /// a ladder of paths that hold no executable file is a real absence, which
    /// is what keeps the `200` "already serving" no-op working.
    #[test]
    fn a_rung_with_no_executable_file_is_an_absence_never_an_unknown() {
        let root = scratch_server("reload-rung-empty");
        let not_executable = root.join("target/release/tofu-manager");
        std::fs::create_dir_all(not_executable.parent().unwrap()).unwrap();
        std::fs::write(&not_executable, b"a build that was never given +x").unwrap();
        let generation = "e".repeat(64);
        let selection = select_reload_candidate(&root, Some(&generation), None, RELEASE_HOST);
        let refusal = selection.refusal().expect("nothing here reports it");
        assert_eq!(refusal.kind, ReloadRefusalKind::NoCandidate);
        assert!(refusal.is_absence());
        assert!(refusal.unprobed.is_empty(), "{}", refusal.reason);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A dev-only refusal is not an absence either — it names where the
    /// generation IS — and it still carries the rungs it could not measure, so
    /// its "is built at" sentence is never read as "built only there".
    #[test]
    fn a_dev_only_refusal_names_both_the_place_and_what_it_could_not_probe() {
        let root = scratch_server("reload-dev-only-unprobed");
        let generation = "c".repeat(64);
        write_unprobeable_candidate(&root.join("target/release/tofu-manager"));
        let debug = root.join("target/debug/tofu-manager");
        write_candidate(&debug, &generation);
        let selection = select_reload_candidate(&root, Some(&generation), None, DEV_HOST_NO_OPT_IN);
        let refusal = selection.refusal().expect("a dev image is not selectable");
        assert_eq!(refusal.kind, ReloadRefusalKind::DevCandidateOnly);
        assert!(!refusal.is_absence());
        assert!(
            refusal.reason.contains(DEV_RELOAD_OPT_IN_ENV),
            "{}",
            refusal.reason
        );
        assert!(
            refusal
                .reason
                .contains(&debug.to_string_lossy().into_owned()),
            "{}",
            refusal.reason
        );
        assert!(
            refusal.reason.contains("could not probe"),
            "a rung that was not measured must be named in the sentence: {}",
            refusal.reason
        );
        assert_eq!(refusal.unprobed.len(), 1, "{}", refusal.reason);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The production wiring: `Server::new` reads the gate from THIS process —
    /// its own `/proc/self/exe` measurement and `TOFU_ALLOW_DEV_RELOAD` — and
    /// `/health` publishes that decision. `cargo test` always runs a debug
    /// build, so the serving process here IS a dev host; what the opt-in says is
    /// whatever the operator's environment says, and the report must agree.
    #[test]
    fn health_publishes_the_gate_this_process_applies() {
        let root = scratch_server("reload-health-gate");
        let serving = root.join("data/releases/manager-current/tofu-manager");
        write_candidate(&serving, &"b".repeat(64));
        let server = server_with(&root, &serving, ReloadPolicy::from_environment());
        let image = crate::self_image::SelfImage::current();
        let health = health_of(&server);
        let report = &health["reload"];
        assert_eq!(report["optIn"], json!(DEV_RELOAD_OPT_IN_ENV));
        assert_eq!(
            report["devHost"],
            json!(
                image.is_debug()
                    || image.path_class == crate::self_image::PATH_CLASS_WORKSPACE_DEBUG
            ),
            "{}",
            image.to_json()
        );
        assert_eq!(
            report["devCandidateSelectable"],
            json!(report["devHost"] == json!(true) && report["allowDevReload"] == json!(true))
        );
        assert_eq!(
            report["allowDevReload"],
            json!(
                ReloadPolicy::new(image, std::env::var(DEV_RELOAD_OPT_IN_ENV).ok().as_deref())
                    .allow_dev_reload
            )
        );
        assert_eq!(report["lastRefusal"], Value::Null);
        assert_eq!(report["refusedAt"], Value::Null);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The gate must not cost a working host its reload: when a release build
    /// matches the generation, a present debug build is not even considered.
    #[test]
    fn a_matching_release_candidate_beats_a_present_debug_build() {
        let root = scratch_server("reload-release-wins");
        let generation = "a".repeat(64);
        let published = root.join("data/releases/manager-current/tofu-manager");
        let debug = root.join("target/debug/tofu-manager");
        write_candidate(&published, &generation);
        write_candidate(&debug, &generation);
        let selection =
            select_reload_candidate(&root, Some(&generation), Some(&published), RELEASE_HOST);
        assert_eq!(selection.selected(), Some(published.as_path()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_sources_cannot_target_a_production_checkout() {
        assert!(
            !lifecycle_control_source_error("/srv/tofu", Some(&json!("pytest-restart"))).is_empty()
        );
        assert!(
            !lifecycle_control_source_error("/srv/tofu", Some(&json!("parity_test"))).is_empty()
        );
        assert!(lifecycle_control_source_error("/srv/tofu", Some(&json!("cli"))).is_empty());
        assert!(lifecycle_control_source_error(
            "/tmp/pytest-of-me/pytest-1/p",
            Some(&json!("test"))
        )
        .is_empty());
    }

    #[test]
    fn deferred_waits_follow_the_source() {
        assert_eq!(
            deferred_quiesce_max_wait_s("http-deferred"),
            DEFER_QUIESCE_DEFAULT_MAX_WAIT_S
        );
    }

    #[test]
    fn a_rust_checkout_is_allowed_and_a_bare_directory_is_not() {
        let root = std::env::temp_dir().join(format!("tofu-http-checkout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("packages/tofu-manager")).unwrap();
        std::fs::write(root.join("packages/tofu-manager/Cargo.toml"), "").unwrap();
        let mut allowlist = BTreeSet::new();
        allowlist.insert(realpath(&root.to_string_lossy()));
        let listed = root.to_string_lossy();
        assert!(is_allowed(&listed, &allowlist));
        std::fs::remove_file(root.join("packages/tofu-manager/Cargo.toml")).unwrap();
        assert!(!is_allowed(&listed, &allowlist));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn owner_pid_must_be_positive() {
        assert_eq!(parse_owner_pid(None).unwrap(), None);
        assert_eq!(parse_owner_pid(Some(" 12 ")).unwrap(), Some(12));
        assert!(parse_owner_pid(Some("0")).is_err());
        assert!(parse_owner_pid(Some("x")).is_err());
    }

    #[test]
    fn audit_details_render_like_python_dicts() {
        assert_eq!(
            py_repr(&json!({"a": "x'y", "b": null, "c": [true]})),
            "{'a': 'x\\'y', 'b': None, 'c': [True]}"
        );
    }

    #[test]
    fn query_strings_decode_like_parse_qs() {
        assert_eq!(percent_decode("%2Ftmp%2Fa+b"), "/tmp/a b");
        assert_eq!(percent_decode("100%"), "100%");
    }

    /// The 2026-12-13 22:16:03 shape, in the unit: pid 3683 re-exec'd from
    /// `77887130` onto a release image written 25.8s earlier, `/health` said
    /// `lastRefusal: null`, and nothing anywhere named the requester.
    ///
    /// Every assertion below is on the WIRE, not on this crate's types, so a
    /// prover can make the same checks against a live manager.
    #[test]
    fn a_live_reload_names_its_requester_and_the_image_it_creates_can_too() {
        let root = scratch_server("reload-attribution");
        let serving = root.join("target/debug/tofu-manager");
        write_candidate(&serving, &"a".repeat(64));
        let server = server_with(&root, &serving, RELEASE_HOST);
        let release = root.join("target/release/tofu-manager");
        write_candidate(&release, &server.source_fingerprint);

        // Before anything is promoted the report must still SAY there is
        // nothing — an absent key reads as "no reloads here", which is how the
        // measured defect hid.
        assert_eq!(health_of(&server)["reload"]["lastRequest"], Value::Null);

        let payload = json!({
            "expectedFingerprint": server.source_fingerprint,
            "requestedBy": "ctl_ensure",
            "requestId": "ctl-ensure-4242-1797171363000",
        });
        let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "tofu-ctl");
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["requestedBy"], json!("ctl_ensure"));
        assert_eq!(
            accepted["requestId"],
            json!("ctl-ensure-4242-1797171363000")
        );

        let release_sha = crate::certification::sha256_file(&release).unwrap();
        let serving_sha = crate::certification::sha256_file(&serving).unwrap();
        let health = health_of(&server);
        let last = &health["reload"]["lastRequest"];
        assert_eq!(last["requestedBy"], json!("ctl_ensure"), "{health}");
        assert_eq!(last["requestId"], json!("ctl-ensure-4242-1797171363000"));
        assert_eq!(last["candidate"], json!(release.to_string_lossy()));
        assert_eq!(last["candidateSha256"], json!(release_sha));
        // The two digests the measured incident could not name afterwards.
        assert_eq!(last["prevPath"], json!(serving.to_string_lossy()));
        assert_eq!(last["prevSha"], json!(serving_sha));
        assert!(last["at"].as_f64().unwrap() > 0.0, "{last}");
        assert!(
            last["candidateAgeS"].as_f64().unwrap() >= 0.0,
            "how old the promoted bytes were must be recorded: {last}"
        );

        // The journal is the durable half, written before the exec, private.
        let journal = crate::reload_request::ReloadJournal::path_for(&root);
        assert!(
            journal.exists(),
            "a reload must be journaled before it execs"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&journal).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the reload journal is private");
        }

        // The image a reload creates starts with empty memory: it can only name
        // the reload that created it by reading what was written down.
        drop(server);
        let reexeced = server_with(&root, &release, RELEASE_HOST);
        let inherited = &health_of(&reexeced)["reload"]["lastRequest"];
        assert_eq!(
            inherited["requestId"],
            json!("ctl-ensure-4242-1797171363000")
        );
        assert_eq!(inherited["requestedBy"], json!("ctl_ensure"));
        assert_eq!(inherited["prevSha"], json!(serving_sha));
        assert_eq!(inherited["candidateSha256"], json!(release_sha));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A probe that COULD NOT RUN is not a candidate that does not exist.
    ///
    /// The ladder learns a candidate's generation by executing it
    /// (`source-fingerprint`). When that attempt fails, the old code had one
    /// representation for the answer — `None` — so a failed measurement became
    /// "this candidate reports no generation", the ladder answered
    /// `reload-refused: no published candidate for generation <id>`, and
    /// [`Server::reload`] read that ABSENCE as the `200` no-op because the
    /// requested generation is the one this process already executes. Measured
    /// 2026-12-14: 2 of ~8 full-suite runs answered `200` with
    /// `"reloading": false` under parallel load, 0 of 30 isolated.
    ///
    /// Deterministic here: the only selectable rung is an executable whose
    /// shebang names an interpreter that does not exist, so `execve` fails every
    /// time. `unknown` must survive as a refusal that NAMES the failure.
    #[test]
    fn a_reload_whose_candidate_probe_cannot_run_reports_unknown_never_absent() {
        let root = scratch_server("reload-unprobed");
        let serving = root.join("target/debug/tofu-manager");
        write_candidate(&serving, &"b".repeat(64));
        let server = server_with(&root, &serving, RELEASE_HOST);
        let release = root.join("target/release/tofu-manager");
        write_unprobeable_candidate(&release);
        let release_path = release.to_string_lossy().into_owned();

        let payload = json!({"expectedFingerprint": server.source_fingerprint});
        let (status, reply) = server.reload("test", payload.as_object().unwrap(), "tofu-ctl");
        assert_ne!(
            status, 200,
            "a probe that could not run may not read as 'there is nothing to do': {reply}"
        );
        assert_eq!(status, 409, "{reply}");
        assert_eq!(reply["reloading"], json!(false));
        assert_eq!(reply["refusal"]["kind"], json!("unprobed"), "{reply}");
        let reason = reply["refusal"]["reason"].as_str().unwrap_or_default();
        assert!(
            reason.starts_with("reload-refused: ") && reason.contains(&release_path),
            "the refusal must name the candidate it could not probe: {reason}"
        );
        assert!(
            !reason.contains("no published candidate"),
            "a failed probe may never be worded as an absence: {reason}"
        );
        assert_eq!(
            reply["refusal"]["unprobed"][0]["path"],
            json!(release_path),
            "{reply}"
        );
        assert!(
            !reply["refusal"]["unprobed"][0]["detail"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "the unknown must say what went wrong: {reply}"
        );
        assert!(
            server.reload_request().is_none(),
            "nothing was reloaded, so nothing may be attributed"
        );

        // The same fact stays readable afterwards on `/health`, so a prover sees
        // it without reading logs.
        let health = health_of(&server);
        assert_eq!(
            health["reload"]["lastRefusal"]["kind"],
            json!("unprobed"),
            "{health}"
        );
        assert_eq!(
            health["reload"]["lastRefusal"]["unprobed"][0]["path"],
            json!(release_path),
            "{health}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_reload_that_names_no_requester_reports_unknown_never_absent() {
        for named in [None, Some("deploy-script-7"), Some("  ")] {
            let root = scratch_server(&format!("reload-unattributed-{named:?}"));
            let serving = root.join("target/debug/tofu-manager");
            write_candidate(&serving, &"b".repeat(64));
            let server = server_with(&root, &serving, RELEASE_HOST);
            write_candidate(
                &root.join("target/release/tofu-manager"),
                &server.source_fingerprint,
            );
            let mut payload = json!({"expectedFingerprint": server.source_fingerprint});
            if let Some(named) = named {
                payload["requestedBy"] = json!(named);
            }
            let (status, accepted) =
                server.reload("test", payload.as_object().unwrap(), "tofu-ctl");
            assert_eq!(status, 202, "{accepted}");
            let health = health_of(&server);
            let block = &health["reload"];
            assert!(
                block.get("lastRequest").is_some(),
                "a reload happened, so the report may not omit it: {health}"
            );
            assert_eq!(
                block["lastRequest"]["requestedBy"],
                json!("unknown"),
                "{named:?} is not a requester in the closed set, and must read as unknown rather than be echoed or dropped"
            );
            assert!(!block["lastRequest"]["requestId"]
                .as_str()
                .unwrap_or("")
                .is_empty());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn the_reload_report_publishes_the_closed_requester_set() {
        let root = scratch_server("reload-requesters");
        let serving = root.join("target/debug/tofu-manager");
        write_candidate(&serving, &"c".repeat(64));
        let server = server_with(&root, &serving, RELEASE_HOST);
        let health = health_of(&server);
        assert_eq!(
            health["reload"]["requesters"],
            json!(["api", "ctl_ensure", "supervisor_watch", "drain", "unknown"]),
            "{health}"
        );
        assert_eq!(health["reload"]["lastRequest"], Value::Null);
        assert!(health["reload"]["journal"]
            .as_str()
            .unwrap_or("")
            .ends_with("manager-reload-journal.json"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
