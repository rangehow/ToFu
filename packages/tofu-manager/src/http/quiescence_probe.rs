use crate::engine_control::EngineRecordState;
use crate::json::{Object, ObjectExt};
use crate::manager::LifecycleManager;
use crate::probe;
use crate::slog;
use crate::timing::{sleep, Deadline};
use serde_json::Value;
use std::sync::Arc;

use super::quiescence_policy::*;
use super::Server;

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
/// * [`RestartProbe::Observed`] — use the live attempt count from the resident
///   or the verified single-process worker. Zero releases the hold, a positive
///   count waits for settlement, and an unreadable execution owner keeps the
///   hold until its budget expires. At the deadline, the drain
///   (`tofu_core_rs::engine::restart_drain`) settles the remainder.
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
pub(super) fn restart_quiescence_at_door<F>(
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
        requester: None,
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
                decision.requester = observation.requester.clone();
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
                    decision.outcome = if decision.in_flight_at_release.is_some() {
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

fn deadline_diagnostic(decision: &RestartTriggerDecision) -> String {
    format!(
        "restart trigger released at its deadline with {} live attempt(s) in the last gate snapshot; this is not a settlement count: the subsequent engine drain determines actual outcomes (legacy gate labels follow): {}",
        decision.in_flight_at_release.unwrap_or(0),
        decision.log_line()
    )
}

/// Write the hold decision where an operator can find it.
pub(super) fn log_restart_trigger(decision: &RestartTriggerDecision) {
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
            "{}",
            deadline_diagnostic(decision)
        ),
        "deadline-unobserved" => slog!(
            Warning,
            "restart trigger reached its deadline without a current attempt count; proceeding without an idle reading (proceedReason={}): {}",
            decision.proceed_reason(),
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
pub(super) fn py_repr(value: &Value) -> String {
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

pub(super) fn audit_log(event: &str, details: Value) {
    slog!(Info, "[audit] {event} {}", py_repr(&details));
}

impl Server {
    /// Prove the serving worker is quiet before the restart stops it.
    ///
    /// The restart record carries the outcome, so a forced restart is visible
    /// as forced: `outcome=deadline` with `inFlightAtRelease > 0`, next to the
    /// `planned_restart` settlement the drain publishes for every attempt it
    /// had to settle.
    pub(super) fn hold_restart_for_live_attempts(
        manager: &Arc<LifecycleManager>,
        source: &str,
        requester_pid: Option<u32>,
    ) -> RestartTriggerDecision {
        let decision = await_restart_quiescence(
            source,
            source,
            restart_quiesce_budget().requested_s,
            std::time::Duration::from_secs_f64(restart_quiesce_poll_s()),
            || Self::observe_worker_live_attempts(manager, requester_pid),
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
    pub(super) fn deferred_restart_gate(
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
            || Self::observe_worker_live_attempts(manager, None),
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
    pub fn observe_worker_live_attempts(
        manager: &Arc<LifecycleManager>,
        requester_pid: Option<u32>,
    ) -> RestartProbe {
        let status = manager.status(false);
        let port = status
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or(0);
        let engine_record = manager.execution.record();
        Self::observe_sources_with_registry(
            status.truthy("running"),
            port,
            &engine_record,
            requester_pid,
            || {
                // A missing or unreadable resident probe is different from a
                // single-process worker. Only the latter can own this registry.
                manager
                    .execution
                    .state_path
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    && worker_registry_listener_matches(&status, port)
            },
        )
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
        Self::observe_sources_with_requester(worker_running, front_door_port, engine_record, None)
    }

    /// [`Self::observe_sources`] with the restart caller's pid, so the engine
    /// can resolve and exclude the requester's own active attempt from the
    /// gate's count (and name the session the stop must preserve).
    pub fn observe_sources_with_requester(
        worker_running: bool,
        front_door_port: u16,
        engine_record: &Object,
        requester_pid: Option<u32>,
    ) -> RestartProbe {
        Self::observe_sources_with_registry(
            worker_running,
            front_door_port,
            engine_record,
            requester_pid,
            || false,
        )
    }

    fn observe_sources_with_registry(
        worker_running: bool,
        front_door_port: u16,
        engine_record: &Object,
        requester_pid: Option<u32>,
        verify_registry_owner: impl FnOnce() -> bool,
    ) -> RestartProbe {
        let front_door = Self::observe_front_door(front_door_port, || {
            worker_running && engine_record.is_empty() && verify_registry_owner()
        });
        // The record's own lifecycle word, beside the count it may or may not
        // answer with: `starting`/`booting` is the manager's pre-`bind` record and
        // proves this incarnation has published no attempt, while `ready` is an
        // engine that must be asked (and whose silence fails closed).
        let engine_state = EngineRecordState::from_record(engine_record);
        let observed = crate::engine_control::live_attempts_observation(
            engine_record,
            crate::engine_control::PROBE_TIMEOUT,
            requester_pid,
        );
        let engine = observed.as_ref().map(|observed| observed.active_turns);
        let requester = observed
            .as_ref()
            .and_then(|observed| observed.requester.as_ref())
            .and_then(RestartRequester::from_json);
        if !worker_running && engine.is_none() {
            // No worker process and no engine record: nothing this restart could
            // discard. This is the only release that does not rest on a hold, and
            // it rests on the worker lock, not on a quiet answer.
            return RestartProbe::NotServing;
        }
        RestartProbe::Observed(
            RestartTriggerObservation::combine_with_record_and_requester(
                front_door,
                engine,
                engine_state,
                requester,
            ),
        )
    }

    /// What the front door proved on one probe: a count, a refusal, or nothing.
    ///
    /// Only a verified local registry may supply the worker's attempt count:
    ///
    /// * A measured `engine_registry` count from the verified worker can decide
    ///   quiescence in a single-process layout.
    /// * Other HTTP 200 bodies carrying an integer count are diagnostic. The body's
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
    fn observe_front_door(
        front_door_port: u16,
        verify_registry_owner: impl FnOnce() -> bool,
    ) -> FrontDoorProof {
        if front_door_port == 0 {
            // The worker record names no port: nothing can be accepted there,
            // which is the same fact as a refused connect.
            return FrontDoorProof::Refused;
        }
        match probe::get_json_proof(front_door_port, "/health/quiescence", 2.0) {
            Ok((200, payload)) if payload.str_of("source") == "engine_registry" => {
                let count = payload.get("in_flight").and_then(Value::as_u64);
                match count {
                    Some(count)
                        if payload.str_of("state") == "measured"
                            && payload.get("ok") == Some(&Value::Bool(true))
                            && verify_registry_owner() =>
                    {
                        FrontDoorProof::WorkerRegistry(usize::try_from(count).unwrap_or(usize::MAX))
                    }
                    _ => FrontDoorProof::Unknown,
                }
            }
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
}

/// The manager has already checked the lock, command and project in its status
/// observation. Match that same incarnation to the port that answered.
fn worker_registry_listener_matches(status: &Object, port: u16) -> bool {
    let Some(pid) = status.i64_of("pid") else {
        return false;
    };
    status.str_of("observed") == "running"
        && status.get("sameHost") == Some(&Value::Bool(true))
        && status.get("projectMatches") == Some(&Value::Bool(true))
        && crate::lockstatus::worker_owns_listeners(pid, port)
        && crate::resident::process_matches(Some(pid), status.i64_of("processStartTime"))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    fn probe_registry(
        response: Value,
        resident: &Object,
        update_status: impl FnOnce(&mut Object),
    ) -> RestartTriggerObservation {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let sender = listener.try_clone().unwrap();
        let body = response.to_string();
        let task = std::thread::spawn(move || {
            let (mut stream, _) = sender.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let pid = i64::from(std::process::id());
        let mut status = json!({
            "observed": "running",
            "sameHost": true,
            "projectMatches": true,
            "pid": pid,
            "processStartTime": crate::procfs::start_ticks(pid),
        })
        .as_object()
        .unwrap()
        .clone();
        update_status(&mut status);
        let probe = Server::observe_sources_with_registry(true, port, resident, None, || {
            worker_registry_listener_matches(&status, port)
        });
        task.join().unwrap();
        let RestartProbe::Observed(observation) = probe else {
            panic!("the fixture worker is serving");
        };
        observation
    }

    fn measured_registry(count: usize) -> Value {
        json!({"ok": true, "state": "measured", "source": "engine_registry", "in_flight": count})
    }

    #[test]
    fn synthetic_gate_snapshot_is_not_a_terminal_settlement() {
        let busy = RestartTriggerObservation::combine(FrontDoorProof::Unknown, Some(3));
        let deadline =
            await_restart_quiescence("test", "manager", 0.01, Duration::from_millis(1), || {
                RestartProbe::Observed(busy.clone())
            });
        assert_eq!(deadline.outcome, "deadline");
        let message = deadline_diagnostic(&deadline);
        assert!(
            message.contains("3 live attempt(s) in the last gate snapshot"),
            "{message}"
        );
        assert!(message.contains("not a settlement count"), "{message}");
        assert!(!message.contains("explicitly force-settling"), "{message}");
        assert_eq!(
            deadline.to_json()["settlement"],
            "live_attempts_force_settled"
        );

        let mut observations = [
            busy,
            RestartTriggerObservation::combine(FrontDoorProof::Unknown, Some(0)),
        ]
        .into_iter();
        let quiet =
            await_restart_quiescence("test", "manager", 1.0, Duration::from_millis(1), || {
                RestartProbe::Observed(observations.next().unwrap())
            });
        assert_eq!(quiet.outcome, "quiet");
        assert_eq!(quiet.in_flight_at_release, Some(0));
        assert_eq!(quiet.to_json()["settlement"], "planned_restart");
    }

    #[test]
    fn the_owned_single_process_registry_releases_only_after_it_is_idle() {
        let absent = Object::new();
        let busy = probe_registry(measured_registry(3), &absent, |_| {});
        assert_eq!(busy.front_door, FrontDoorProof::WorkerRegistry(3));
        assert_eq!(busy.in_flight, Some(3));
        assert!(!busy.quiet);
        assert_eq!(busy.engine_in_flight, None);

        let deadline =
            await_restart_quiescence("test", "manager", 0.02, Duration::from_millis(1), || {
                RestartProbe::Observed(busy.clone())
            });
        assert_eq!(deadline.outcome, "deadline");
        assert_eq!(deadline.in_flight_at_release, Some(3));
        assert!(deadline.observed);

        let idle = probe_registry(measured_registry(0), &absent, |_| {});
        let mut observations = [busy, idle].into_iter();
        let settled = await_deferred_restart_quiescence(
            "test",
            "manager",
            2.0,
            Duration::from_millis(1),
            || RestartProbe::Observed(observations.next().unwrap()),
        );
        assert_eq!(settled.outcome, "quiet");
        assert_eq!(settled.in_flight_at_release, Some(0));
        assert_eq!(settled.probes, 2);
    }

    #[test]
    fn an_unverified_registry_cannot_release_the_restart() {
        let absent = Object::new();
        let wrong_incarnation = probe_registry(measured_registry(0), &absent, |status| {
            let start = status.i64_of("processStartTime").unwrap();
            status.insert("processStartTime".into(), json!(start + 1));
        });
        assert_eq!(wrong_incarnation.in_flight, None);
        assert!(!wrong_incarnation.quiet);

        let existing = json!({"state": "failed"});
        let resident = probe_registry(measured_registry(0), existing.as_object().unwrap(), |_| {});
        assert_eq!(resident.in_flight, None);
        assert!(!resident.quiet);

        let mut unknown = measured_registry(0);
        unknown["state"] = json!("unknown");
        let unmeasured = probe_registry(unknown, &absent, |_| {});
        assert_eq!(unmeasured.in_flight, None);
        assert!(!unmeasured.quiet);

        let legacy = probe_registry(json!({"quiet": true, "in_flight": 0}), &absent, |_| {});
        assert_eq!(legacy.front_door, FrontDoorProof::Counted(0));
        assert_eq!(legacy.in_flight, None);
        assert!(!legacy.quiet);
    }
}
