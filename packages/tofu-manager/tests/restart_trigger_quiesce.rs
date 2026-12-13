//! The restart trigger must not silently discard live work.
//!
//! A `POST /restart` is what stops the serving worker, and the worker's shutdown
//! is what decides the fate of every in-flight Turn. These tests drive the
//! trigger's hold decision against a scripted worker observation *and* against
//! the real observation function over real loopback sockets, so they prove the
//! behaviours that matter without starting a worker:
//!
//! 1. a live attempt makes the trigger wait instead of firing,
//! 2. the wait is bounded — a busy worker is released at the deadline and the
//!    restart still happens (with the drain settling the remainder under the
//!    explicit `planned_restart` cause),
//! 3. an **unobservable engine fails closed**: the gate holds for its whole
//!    budget and then says so (`outcome=deadline-unobserved`,
//!    `engineAtStart=unknown`, `settlement=planned_restart_engine_unobserved`),
//!    because the front door's `quiet` is a hardcoded constant and never
//!    evidence that the engine settled,
//! 4. a worker that is not serving costs one probe and no wait, and
//! 5. every outcome and settlement is derived from what was observed: cause,
//!    actor, per-source counts, waited time and the settlement label are never a
//!    constant and never silent.
//!
//! ### Replaced contract (named, not silently re-widened)
//!
//! This file used to carry `an_unobservable_worker_never_holds_the_restart`, which
//! asserted that an observation with no engine answer is "nothing to wait for" and
//! released the restart at the first probe. That verdict predates the discovery
//! that the front door's `/health/quiescence` answers a hardcoded
//! `{"quiet":true,"in_flight":0}` (`tofu-front-rs/host/src/routes/non_v4.rs`):
//! with that constant as the only surviving source, "unobservable" became the
//! common case and the restart discarded eight live attempts while reading
//! `quiet-now`. Its true part — *a worker that is not serving must not be waited
//! for* — survives as `a_worker_that_is_not_serving_is_never_held`, decided by the
//! worker lock instead of by a quiet answer; its false part is replaced by
//! `an_unobservable_engine_holds_the_restart_and_the_record_admits_it`.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};
use tofu_manager::engine_control::{CONTROL_FORMAT, EXECUTION_SERVICE_FORMAT};
use tofu_manager::http::{
    await_restart_quiescence, RestartProbe, RestartTriggerObservation, Server,
    RESTART_QUIESCE_MAX_WAIT_ENV,
};
use tofu_manager::json::Object;
use tofu_manager::procfs;

/// The engine's own count, with no front door answer at all (the engine is the
/// only source that may hold or release the restart).
fn engine_count(in_flight: usize) -> RestartTriggerObservation {
    RestartTriggerObservation::combine(None, Some(in_flight))
}

/// The front door's answer and the engine's own count side by side: what
/// `Server::observe_sources` combines into one observation.
fn sources(
    front_door_quiet: bool,
    front_door_in_flight: usize,
    engine_in_flight: Option<usize>,
) -> RestartTriggerObservation {
    RestartTriggerObservation::combine(
        Some((front_door_quiet, Some(front_door_in_flight))),
        engine_in_flight,
    )
}

/// The exact answer the front host gives `GET /health/quiescence`
/// (`packages/tofu-front-rs/host/src/routes/non_v4.rs`): a constant that never
/// looks at the engine's registry.
const FRONT_DOOR_CONSTANT: &str = r#"{"quiet":true,"quiescent":true,"in_flight":0}"#;

/// A loopback HTTP server answering one JSON body to every request, so the gate's
/// real probe (`probe::get_json`) — not a stub — is what reads it.
fn front_door(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            // Read the request head (the probe sends one GET and closes).
            let mut raw = Vec::new();
            let mut buffer = [0u8; 1024];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => raw.extend_from_slice(&buffer[..read]),
                    Err(_) => return,
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    port
}

/// A `tofu.execution-service/v1` record shaped exactly as `tofu-engine serve`
/// publishes `--state-file`, naming this live test process and the engine's
/// control port.
fn engine_record(port: u16) -> Object {
    let pid = i64::from(std::process::id());
    let ticks = procfs::start_ticks(pid).expect("this test process has /proc start ticks");
    object(serde_json::json!({
        "format": EXECUTION_SERVICE_FORMAT,
        "state": "ready",
        "serviceId": "svc-test",
        "pid": u64::try_from(pid).unwrap(),
        "processStartTime": u64::try_from(ticks).unwrap(),
        "commandControl": {
            "format": CONTROL_FORMAT,
            "serviceId": "svc-test",
            "token": "bearer-token",
            "host": "127.0.0.1",
            "port": port,
        },
    }))
}

fn object(value: serde_json::Value) -> Object {
    value.as_object().expect("object").clone()
}

/// The engine's resident control surface, answering `health` with `activeTurns`
/// exactly as `control_server.rs` does (one length-prefixed JSON frame each way),
/// for as many probes as the gate makes.
fn engine_control(active_turns: u64) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut header = [0u8; 4];
            if stream.read_exact(&mut header).is_err() {
                continue;
            }
            let len = u32::from_be_bytes(header) as usize;
            let mut body = vec![0u8; len];
            if stream.read_exact(&mut body).is_err() {
                continue;
            }
            let Ok(request) = serde_json::from_slice::<serde_json::Value>(&body) else {
                continue;
            };
            let reply = serde_json::json!({
                "format": CONTROL_FORMAT,
                "requestId": request["requestId"],
                "result": { "ok": true, "activeTurns": active_turns, "activeConnections": 1 },
                "error": serde_json::Value::Null,
            });
            let encoded = reply.to_string();
            let mut frame = Vec::new();
            frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
            frame.extend_from_slice(encoded.as_bytes());
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }
    });
    port
}

/// (1) A live in-flight attempt is not discarded: the trigger holds until the
/// worker reports it settled, then releases the restart.
#[test]
fn a_live_attempt_makes_the_restart_trigger_wait_until_it_settles() {
    let calls = RefCell::new(0usize);
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        10.0,
        Duration::from_millis(10),
        || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            // Two attempts in flight, settling on the fourth observation.
            let engine = if *calls < 4 { 2 } else { 0 };
            RestartProbe::Observed(engine_count(engine))
        },
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "quiet", "{decision:?}");
    assert!(decision.deferred, "the trigger had to wait: {decision:?}");
    assert_eq!(decision.cause, "release-server");
    assert_eq!(decision.actor, "release-server");
    assert_eq!(decision.in_flight_at_start, Some(2), "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.probes, 4, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(25), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    // The restart still happens: a held trigger is a delayed trigger, never a
    // cancelled one.
    assert!(decision.proceeds(), "{decision:?}");

    let record = decision.to_json();
    assert_eq!(record["outcome"], "quiet");
    assert_eq!(record["cause"], "release-server");
    assert_eq!(record["actor"], "release-server");
    assert_eq!(record["inFlightAtStart"], 2);
    // Derived from the engine having been read, not a constant.
    assert_eq!(record["settlement"], "planned_restart");
}

/// (2) The hold is bounded: a worker that never goes quiet is released at the
/// deadline, the restart proceeds, and the record says the release was forced.
#[test]
fn a_worker_that_never_settles_is_released_at_the_deadline_and_the_restart_proceeds() {
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || RestartProbe::Observed(engine_count(3)),
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert!(!decision.deferred, "{decision:?}");
    assert!(decision.proceeds(), "a forced restart must still restart");
    assert_eq!(decision.in_flight_at_start, Some(3), "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(3), "{decision:?}");
    assert!(decision.probes > 1, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(180), "{elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "the hold must never exceed its budget: {elapsed:?}"
    );

    // Nothing is silent: the operator sees how much work was released.
    let line = decision.log_line();
    assert!(line.contains("outcome=deadline"), "{line}");
    assert!(line.contains("cause=release-server"), "{line}");
    assert!(line.contains("inFlightAtRelease=3"), "{line}");
    assert!(line.contains("settlement=planned_restart"), "{line}");
}

/// (3) Fail closed when the engine cannot be observed. The front door answers its
/// constant `quiet` (what the incident looked like) and the engine answers
/// nothing: the gate must hold for its whole budget and then release with a
/// record that admits it never saw the engine — never `quiet-now`.
#[test]
fn an_unobservable_engine_holds_the_restart_and_the_record_admits_it() {
    let calls = RefCell::new(0usize);
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.25,
        Duration::from_millis(20),
        || {
            *calls.borrow_mut() += 1;
            RestartProbe::Observed(sources(true, 0, None))
        },
    );
    let elapsed = started.elapsed();

    assert_ne!(
        decision.outcome, "quiet-now",
        "an unobservable engine must never release at probe 1: {decision:?}"
    );
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert!(decision.probes > 1, "the gate held: {decision:?}");
    assert!(elapsed >= Duration::from_millis(220), "{elapsed:?}");
    assert!(decision.proceeds(), "the hold is bounded, never fatal");
    // Unknown is not zero: the front door's constant is recorded as forensics,
    // never as the attempt count the release rests on.
    assert_eq!(decision.in_flight_at_start, None, "{decision:?}");
    assert_eq!(decision.engine_at_start, None, "{decision:?}");
    assert_eq!(decision.in_flight_at_release, None, "{decision:?}");
    assert_eq!(decision.front_door_at_start, Some(0), "{decision:?}");

    let record = decision.to_json();
    assert_eq!(record["engineAtStart"], serde_json::Value::Null);
    assert_eq!(record["settlement"], "planned_restart_engine_unobserved");
    let line = decision.log_line();
    assert!(line.contains("engine=unknown"), "{line}");
    assert!(
        line.contains("settlement=planned_restart_engine_unobserved"),
        "{line}"
    );
    assert!(!line.contains("settlement=planned_restart,"), "{line}");
}

/// (3a) A worker that is not serving at all costs one probe and no wait: there is
/// nothing the restart could discard, and that is a named outcome — not
/// "cannot observe" and not a guess.
#[test]
fn a_worker_that_is_not_serving_is_never_held() {
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        60.0,
        Duration::from_millis(10),
        || RestartProbe::NotServing,
    );

    assert_eq!(decision.outcome, "not-serving", "{decision:?}");
    assert!(!decision.deferred, "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, None, "{decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "no hold");
    assert_eq!(decision.to_json()["settlement"], "nothing_to_settle");
}

/// (3b) An idle engine costs exactly one observation and no wait.
#[test]
fn an_idle_worker_restarts_with_a_single_observation() {
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        60.0,
        Duration::from_millis(10),
        || RestartProbe::Observed(engine_count(0)),
    );

    assert_eq!(decision.outcome, "quiet-now", "{decision:?}");
    assert!(!decision.deferred, "{decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(decision.waited_s < 0.05, "{decision:?}");
    assert!(decision.log_line().contains("inFlightAtStart=0"));
    assert_eq!(decision.to_json()["settlement"], "planned_restart");
}

/// (4) The gate must read the engine, not the front door. The front door's
/// `GET /health/quiescence` reported `quiet` with `inFlight: 0` while the engine
/// held its attempts (manager journal 16:13: `outcome=quiet-now
/// inFlightAtStart=0 inFlightAtRelease=0 waitedS=0.1` next to the engine's
/// `runningAtStart=8`), so the restart fired 0.1 s after the request and SIGTERMed
/// the engine mid-Turn. A front door that claims quiet is never enough on its
/// own: while the engine reports live attempts the trigger holds, and only a zero
/// from the engine releases it.
#[test]
fn a_blind_front_door_cannot_release_a_restart_the_engine_is_still_working() {
    let calls = RefCell::new(0usize);
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        10.0,
        Duration::from_millis(20),
        || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            // The front door lies for the whole hold; the engine settles on the
            // fourth observation.
            let engine = if *calls < 4 { Some(8) } else { Some(0) };
            RestartProbe::Observed(sources(true, 0, engine))
        },
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "quiet", "{decision:?}");
    assert!(
        decision.deferred,
        "the engine's attempts held it: {decision:?}"
    );
    assert_eq!(
        decision.in_flight_at_start,
        Some(8),
        "the engine's count, not the front door's zero: {decision:?}"
    );
    assert_eq!(decision.front_door_at_start, Some(0), "{decision:?}");
    assert_eq!(decision.engine_at_start, Some(8), "{decision:?}");
    assert_eq!(decision.engine_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.probes, 4, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(45), "{elapsed:?}");
    assert!(decision.proceeds(), "a held restart still restarts");

    // The record names which source said what, so the next audit does not have to
    // infer it from a journal line.
    let record = decision.to_json();
    assert_eq!(record["frontDoorAtStart"], 0);
    assert_eq!(record["engineAtStart"], 8);
    let line = decision.log_line();
    assert!(line.contains("frontDoor=0"), "{line}");
    assert!(line.contains("engine=8"), "{line}");
    assert!(line.contains("inFlightAtStart=8"), "{line}");
    assert!(line.contains("settlement=planned_restart"), "{line}");
}

/// (5) Fail closed at the deadline too: the front door's quiet never turns an
/// engine that is still working into a clean release — the trigger reports
/// `deadline` with the engine's count, and the restart proceeds.
#[test]
fn a_deadline_release_reports_the_engine_count_not_the_front_door_zero() {
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.15,
        Duration::from_millis(20),
        || RestartProbe::Observed(sources(true, 0, Some(3))),
    );

    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(3), "{decision:?}");
    assert_eq!(decision.front_door_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.engine_at_release, Some(3), "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    let line = decision.log_line();
    assert!(line.contains("engineAtRelease=3"), "{line}");
    assert!(line.contains("inFlightAtRelease=3"), "{line}");
}

/// (6) The asymmetry in the other direction: an idle engine is a measurement, so
/// a front door that answers `quiet:false` must not veto the restart for the
/// whole budget. Its `false` is about a registry it cannot see.
#[test]
fn a_front_door_that_never_reports_quiet_cannot_veto_an_idle_engine() {
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        10.0,
        Duration::from_millis(10),
        || RestartProbe::Observed(sources(false, 0, Some(0))),
    );

    assert_eq!(decision.outcome, "quiet-now", "{decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "no hold");
    assert_eq!(decision.engine_at_start, Some(0), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, Some(0), "{decision:?}");
    assert_eq!(decision.to_json()["frontDoorAtStart"], 0);
}

/// (7) The wiring that the audit could delete without any test noticing: the gate
/// must read the engine over its resident control surface, through the real
/// loopback probes, while the front door answers its hardcoded `quiet`.
///
/// `Server::observe_sources` is the production observation; this test drives it
/// against a front door serving the front host's constant and an engine serving
/// `activeTurns: 8`. Delete the `engine_control::live_attempts` read and the
/// engine's eight attempts vanish from the record — the assertions below fail.
#[test]
fn the_gate_reads_the_engines_own_count_through_the_real_probes() {
    let front = front_door(FRONT_DOOR_CONSTANT);
    let engine = engine_control(8);
    let record = engine_record(engine);

    // The single observation the restart is released or held on.
    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a serving worker is observed, never skipped");
    };
    assert_eq!(
        observation.front_door_in_flight,
        Some(0),
        "the front door's constant, read over the real probe"
    );
    assert_eq!(
        observation.engine_in_flight,
        Some(8),
        "the engine's own count, read over its control surface"
    );
    assert!(!observation.quiet, "8 live attempts are not quiet");
    assert_eq!(observation.in_flight, Some(8));

    // The whole gate, on the same real sources.
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.25,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );

    assert_ne!(
        decision.outcome, "quiet-now",
        "the incident: released after one poll while the engine held 8: {decision:?}"
    );
    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert_eq!(decision.engine_at_start, Some(8), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, Some(8), "{decision:?}");
    assert_eq!(decision.engine_at_release, Some(8), "{decision:?}");
    assert!(decision.probes > 1, "{decision:?}");
    assert!(started.elapsed() >= Duration::from_millis(220));

    let line = decision.log_line();
    assert!(line.contains("engine=8"), "{line}");
    assert!(line.contains("frontDoor=0"), "{line}");
}

/// (8) A serving worker whose engine does not answer is not quiet: the real
/// probes must hold, and the decision must say it never saw the engine. Delete
/// the fail-closed row of `RestartTriggerObservation::combine` (the front door's
/// `quiet` standing in for the engine) and this test releases at probe 1.
#[test]
fn a_serving_worker_with_a_silent_engine_is_never_released_as_quiet() {
    let front = front_door(FRONT_DOOR_CONSTANT);
    // Nothing listens on port 1: the engine's endpoint refuses the probe.
    let record = engine_record(1);

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("the worker is serving, so this is an observation");
    };
    assert_eq!(observation.front_door_in_flight, Some(0));
    assert_eq!(
        observation.engine_in_flight, None,
        "a refused probe is not a count"
    );
    assert!(!observation.quiet, "unknown is never quiet");
    assert_eq!(
        observation.in_flight, None,
        "the front door's constant is not the attempt count"
    );

    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    assert_ne!(decision.outcome, "quiet-now", "{decision:?}");
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert_eq!(decision.engine_at_start, None, "{decision:?}");
    assert_eq!(
        decision.to_json()["settlement"],
        "planned_restart_engine_unobserved"
    );

    // And a worker that is not running is skipped, not held: the worker lock,
    // not the front door's quiet, is what says there is nothing to lose.
    assert_eq!(
        Server::observe_sources(false, front, &Object::new()),
        RestartProbe::NotServing
    );
    // ... but a stopped worker with a live engine is still observed.
    let engine = engine_control(2);
    let live = engine_record(engine);
    assert_eq!(
        Server::observe_sources(false, front, &live),
        RestartProbe::Observed(RestartTriggerObservation {
            quiet: false,
            in_flight: Some(2),
            front_door_in_flight: Some(0),
            engine_in_flight: Some(2),
        })
    );
}

/// (3c) The owner override restores the unconditional restart exactly.
#[test]
fn a_zero_budget_disables_the_hold_without_touching_the_restart() {
    let calls = RefCell::new(0usize);
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.0,
        Duration::from_millis(10),
        || {
            *calls.borrow_mut() += 1;
            RestartProbe::Observed(engine_count(4))
        },
    );

    assert_eq!(*calls.borrow(), 0, "a disabled hold never observes");
    assert_eq!(decision.outcome, "disabled", "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    assert!(decision.log_line().contains("outcome=disabled"));
    // Even the disabled hold names its settlement honestly.
    assert_eq!(decision.to_json()["settlement"], "hold_disabled");
}

/// The override is a real, documented environment variable name.
#[test]
fn the_hold_budget_is_owner_overridable_by_name() {
    assert_eq!(
        RESTART_QUIESCE_MAX_WAIT_ENV,
        "TOFU_SUPERVISOR_RESTART_QUIESCE_MAX_WAIT_S"
    );
}
