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
    ///   `quiet` is a hardcoded constant (`GET /health/quiescence` in
    ///   `packages/tofu-front-rs/host/src/routes/non_v4.rs` answers
    ///   `{"quiet":true,"quiescent":true,"in_flight":0}`), so it is not evidence
    ///   that anything settled. Treating it as evidence is what made every `None`
    ///   return of [`crate::engine_control::live_attempts`] release the restart at
    ///   probe 1. The caller's budget bounds the hold, so failing closed costs
    ///   time, never work.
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
    reload_request: Mutex<Option<PendingReload>>,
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
        Ok(Arc::new(Server {
            config,
            managers,
            started_at: now(),
            source_fingerprint,
            executable,
            binary_sha256: crate::self_image::SelfImage::current().sha256.clone(),
            reload_request: Mutex::new(None),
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
            "/health" => (
                200,
                json!({
                    "ok": true, "version": SUPERVISOR_VERSION, "protocolVersion": SUPERVISOR_PROTOCOL_VERSION,
                    "managerPid": std::process::id(), "projects": self.config.allowlist,
                    "sourceFingerprint": self.source_fingerprint,
                    "sourceProjectPath": self.config.source_root.to_string_lossy(),
                    "startedAt": self.started_at, "implementation": "rust",
                    "binarySha256": self.binary_sha256,
                    // WHICH binary: the digest above only says "some bytes". The
                    // manager hashes its own `/proc/self/exe`, so it is the one
                    // component that can name the executing image (path, build
                    // profile, flavour, mtime) even when it is non-dumpable and
                    // every external reader gets EACCES on `/proc/<pid>/exe`.
                    "executable": crate::self_image::SelfImage::current().to_json(),
                }),
            ),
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
                });
                for (key, value) in manager.status(probe) {
                    payload[key] = value;
                }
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
    ///   own `quiet`/`quiescent` booleans are not read: the front host answers them
    ///   as constants (`{"quiet":true,"quiescent":true,"in_flight":0}`), so only
    ///   the integer is evidence.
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

    fn reload_candidate_executable(&self, expected_fingerprint: Option<&str>) -> PathBuf {
        let mut candidates = manager_reload_candidates(&self.config.source_root);
        if !candidates.contains(&self.executable) {
            candidates.push(self.executable.clone());
        }
        if let Some(expected) = expected_fingerprint.filter(|v| !v.is_empty()) {
            if let Some(matched) = candidates.iter().find(|candidate| {
                executable_source_fingerprint(candidate).as_deref() == Some(expected)
            }) {
                return matched.clone();
            }
        }
        candidates
            .into_iter()
            .next()
            .unwrap_or_else(|| self.executable.clone())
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
        let candidate_path = self.reload_candidate_executable(Some(&expected));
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
        let candidate_source = std::process::Command::new(&candidate_path)
            .arg("source-fingerprint")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok());
        if candidate_source.as_deref().map(str::trim) != Some(expected.as_str())
            || crate::certification::sha256_file(&candidate_path)
                .ok()
                .as_deref()
                != Some(candidate_sha256.as_str())
            || crate::certification::sha256_file(&pinned).ok().as_deref()
                != Some(candidate_sha256.as_str())
        {
            return (
                409,
                json!({
                    "ok":false,"message":"The installed manager must be built from the expected native source before reloading.",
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
        let request = json!({"projectPath": realpath(project), "expectedFingerprint": expected,
            "binarySha256": candidate_sha256, "source": source, "requestedAt": now()});
        audit_log("supervisor_reload_requested", request.clone());
        *pending = Some(PendingReload {
            request: request.as_object().unwrap().clone(),
            image,
        });
        drop(pending);
        // The accept loop exits after this response flushes; main re-execs.
        self.request_shutdown();
        (
            202,
            json!({"ok": true, "reloading": true, "sourceFingerprint": expected,
                   "binarySha256": candidate_sha256}),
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
            if !manager.worker_running() && !manager.front_door_running() {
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

/// Probe `candidate source-fingerprint` when `candidate` is an executable file.
pub fn executable_source_fingerprint(candidate: &Path) -> Option<String> {
    if !crate::server_binary::is_executable_file(candidate) {
        return None;
    }
    std::process::Command::new(candidate)
        .arg("source-fingerprint")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Whether any installed or built `tofu-manager` candidate on disk reports
/// `expected_fingerprint` via `source-fingerprint`.
pub fn has_reload_candidate_matching(source_root: &Path, expected_fingerprint: &str) -> bool {
    manager_reload_candidates(source_root)
        .into_iter()
        .any(|candidate| {
            executable_source_fingerprint(&candidate).as_deref() == Some(expected_fingerprint)
        })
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
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &server.executable,
                format!("#!/bin/sh\nprintf '%s\\n' '{digest}'\n"),
            )
            .unwrap();
            std::fs::set_permissions(&server.executable, std::fs::Permissions::from_mode(0o700))
                .unwrap();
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
        use std::os::unix::fs::{symlink, PermissionsExt};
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
        std::fs::write(&old_bin, b"#!/bin/sh\necho old\n").unwrap();
        std::fs::set_permissions(&old_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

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
        std::fs::write(&new_bin, format!("#!/bin/sh\nprintf '%s\\n' '{fp}'\n")).unwrap();
        std::fs::set_permissions(&new_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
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
        use std::os::unix::fs::PermissionsExt;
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
        std::fs::write(
            &published_bin,
            format!("#!/bin/sh\nprintf '%s\\n' '{stale_fp}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&published_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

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
        std::fs::write(
            &built_bin,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", "b".repeat(64)),
        )
        .unwrap();
        std::fs::set_permissions(&built_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        let payload = json!({"expectedFingerprint": expected_fp});
        let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 409, "{refused}");
        assert!(server.reload_request().is_none());

        // Once target/release/tofu-manager matches expectedFingerprint, reload
        // must pick it instead of failing 409 on the stale manager-current.
        std::fs::write(
            &built_bin,
            format!("#!/bin/sh\nprintf '%s\\n' '{expected_fp}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&built_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["reloading"], true);
        assert_eq!(
            accepted["binarySha256"],
            crate::certification::sha256_file(&built_bin).unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Write an executable `tofu-manager` stand-in that reports `fingerprint`
    /// for `source-fingerprint` — the one verb the reload ladder asks.
    fn write_candidate(path: &Path, fingerprint: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' '{fingerprint}'\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The ladder that put a debug image under a release unit's Main PID.
    ///
    /// The candidate list is the REAL [`manager_reload_candidates`] answer (not
    /// hand-built): published `manager-current`, then `target/release`, then
    /// `target/debug`. The published release and the workspace release build are
    /// both stale, and the requested generation exists only at
    /// `target/debug/tofu-manager` — so the third rung wins and `POST /reload`
    /// re-execs the SERVING manager out of the debug tree. `execve` keeps the
    /// pid (and the kernel start time `ps` prints), so the unit keeps reading as
    /// a release launch while a development image serves.
    #[test]
    fn a_generation_only_the_debug_build_has_selects_the_debug_image() {
        let root = std::env::temp_dir().join(format!(
            "tofu-manager-reload-debug-rung-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config {
            source_root: root.clone(),
            allowlist: BTreeSet::new(),
            host: "127.0.0.1".into(),
            port: 0,
            owner_pid: None,
        };
        let mut server = Server::new(config).unwrap();
        let instance = Arc::get_mut(&mut server).unwrap();
        let generation = instance.source_fingerprint.clone();
        let stale = "b".repeat(64);
        let published = root.join("data/releases/manager-current/tofu-manager");
        let release = root.join("target/release/tofu-manager");
        let debug = root.join("target/debug/tofu-manager");
        write_candidate(&published, &stale);
        write_candidate(&release, &stale);
        write_candidate(&debug, &generation);
        // The serving image is the release build that was launched; nothing
        // published or built from the new generation exists outside target/debug.
        let serving = root.join("serving/tofu-manager");
        write_candidate(&serving, &stale);
        instance.executable = serving.clone();
        instance.binary_sha256 = crate::certification::sha256_file(&serving).unwrap();

        let candidates = manager_reload_candidates(&root);
        assert_eq!(
            candidates,
            vec![published, release, debug.clone()],
            "the real ladder, in precedence order: {candidates:?}"
        );

        let selected = server.reload_candidate_executable(Some(&generation));
        println!(
            "RED: generation {generation} selected {}",
            selected.display()
        );
        assert_eq!(
            selected,
            debug,
            "RED: a generation only the debug build has was selected from {}",
            selected.display()
        );

        let payload = json!({"expectedFingerprint": generation});
        let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "test");
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(
            accepted["binarySha256"],
            crate::certification::sha256_file(&debug).unwrap(),
            "the accepted reload re-execs the debug image: {accepted}"
        );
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
}
