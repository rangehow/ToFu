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
//! 4. a worker that is not serving costs one probe and no wait,
//! 5. every outcome and settlement is derived from what was observed: cause,
//!    actor, per-source counts, waited time and the settlement label are never a
//!    constant and never silent,
//! 6. the hold fits inside the caller's patience: a budget past
//!    `RESTART_QUIESCE_CEILING_MAX_WAIT_S` is clamped *and reported*
//!    (`maxWaitS` is the number spent, `maxWaitClampedFromS` the number asked
//!    for), so no override can make the gate outlive the `curl -m 600` that
//!    requested the restart,
//! 7. a **booting** engine is not an unreadable one: its own record says
//!    `starting`, so it has published nothing to discard, and the gate pays one
//!    short grace and releases as `engine-not-ready`
//!    (`settlement=engine_booting_nothing_to_settle`) instead of burning the
//!    budget and calling it `deadline-unobserved` — or worse, claiming `quiet`,
//!    which the engine never said, and
//! 8. neither of those shortcuts may ever shorten a hold over work some source
//!    can see: a front-door count above zero outranks a pre-serving record, and
//! 9. an **unmeasurable** front door is never a quiet one: `counted(0)` and
//!    `refused` carry a release, `unknown` (non-`2xx`, timeout, or a `2xx` body
//!    with no integer `in_flight`) holds the budget and is recorded as
//!    `frontDoorProof=unknown` — never as a zero the boot hold could release on.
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
use tofu_manager::engine_control::{EngineRecordState, CONTROL_FORMAT, EXECUTION_SERVICE_FORMAT};
use tofu_manager::http::{
    await_restart_quiescence, restart_quiesce_budget, restart_quiesce_max_wait_s, FrontDoorProof,
    RestartProbe, RestartQuiesceBudget, RestartTriggerObservation, Server,
    RESTART_QUIESCE_BOOTING_GRACE_S, RESTART_QUIESCE_CALLER_PATIENCE_S,
    RESTART_QUIESCE_CEILING_MAX_WAIT_S, RESTART_QUIESCE_MAX_WAIT_ENV,
};
use tofu_manager::json::Object;
use tofu_manager::procfs;

/// The engine's own count, with no front door count at all (the engine is the
/// only source that may hold or release the restart).
fn engine_count(in_flight: usize) -> RestartTriggerObservation {
    RestartTriggerObservation::combine(FrontDoorProof::Unknown, Some(in_flight))
}

/// The front door's count and the engine's own count side by side: what
/// `Server::observe_sources` combines into one observation.
fn sources(
    front_door_in_flight: usize,
    engine_in_flight: Option<usize>,
) -> RestartTriggerObservation {
    RestartTriggerObservation::combine(
        FrontDoorProof::Counted(front_door_in_flight),
        engine_in_flight,
    )
}

/// An observation whose front door could not be measured: `unknown`, which is
/// not zero.
fn unmeasured_front_door(engine_in_flight: Option<usize>) -> RestartTriggerObservation {
    RestartTriggerObservation::combine(FrontDoorProof::Unknown, engine_in_flight)
}

/// The exact answer the front host gives `GET /health/quiescence`
/// (`packages/tofu-front-rs/host/src/routes/non_v4.rs`): a constant that never
/// looks at the engine's registry.
const FRONT_DOOR_CONSTANT: &str = r#"{"quiet":true,"quiescent":true,"in_flight":0}"#;

/// A loopback HTTP server answering one JSON body to every request, so the gate's
/// real probe (`probe::get_json_proof`) — not a stub — is what reads it.
fn front_door(body: &'static str) -> u16 {
    front_door_answering(200, body)
}

/// The same loopback server, answering a status of the test's choosing: the
/// audit's shape (ii), where the front door is up and *failing* — a `500` whose
/// body claims `in_flight:3` — and its real count may be anything.
fn front_door_answering(status: u16, body: &'static str) -> u16 {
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
            let reason = match status {
                200 => "OK",
                500 => "Internal Server Error",
                _ => "Status",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    port
}

/// A port nothing listens on: the listener is dropped before it is returned, so a
/// connect to it is refused — the audit's shape (i), and the signature of a
/// worker that has written its lock but has not bound yet.
fn unbound_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    port
}

/// The audit's shape (iii): a front door that accepts the connection and never
/// answers. The probe's 2 s read times out, which is *unknown* — the front door
/// is up and its real count may be above zero.
fn front_door_that_never_answers() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        // Hold every accepted connection open, unanswered, for the life of the
        // test process: silence is the fixture.
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            held.push(stream);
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
    // A deadline with live attempts is an explicit force-settlement, never the
    // generic planned-restart word: the record names how many attempts the
    // drain is overriding and why it was allowed to proceed.
    assert!(
        line.contains("settlement=live_attempts_force_settled"),
        "{line}"
    );
    assert!(
        line.contains("proceedReason=deadline-live-attempts-force-settled"),
        "{line}"
    );
    let record = decision.to_json();
    assert_eq!(record["settlement"], "live_attempts_force_settled");
    assert_eq!(
        record["proceedReason"],
        "deadline-live-attempts-force-settled"
    );
}

/// (2a) The deadline-with-attempts decision carries an explicit settlement and
/// reason, not `planned_restart`: every live attempt that is cancelled is named
/// together with the count observed at release.
#[test]
fn a_deadline_with_live_attempts_records_its_explicit_settlement_reason() {
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.15,
        Duration::from_millis(20),
        || RestartProbe::Observed(sources(2, Some(4))),
    );
    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(4), "{decision:?}");
    assert_eq!(decision.settlement(), "live_attempts_force_settled");
    assert_eq!(
        decision.proceed_reason(),
        "deadline-live-attempts-force-settled"
    );
    let record = decision.to_json();
    assert_eq!(record["settlement"], "live_attempts_force_settled");
    assert_eq!(
        record["proceedReason"],
        "deadline-live-attempts-force-settled"
    );
    assert_eq!(record["inFlightAtRelease"], 4);
    let line = decision.log_line();
    assert!(
        line.contains("settlement=live_attempts_force_settled"),
        "{line}"
    );
    assert!(!line.contains("settlement=planned_restart,"), "{line}");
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
            RestartProbe::Observed(sources(0, None))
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
    assert_eq!(
        decision.front_door_at_start,
        FrontDoorProof::Counted(0),
        "{decision:?}"
    );

    let record = decision.to_json();
    assert_eq!(record["engineAtStart"], serde_json::Value::Null);
    assert_eq!(record["frontDoorProof"], "counted");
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
            RestartProbe::Observed(sources(0, engine))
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
    assert_eq!(
        decision.front_door_at_start,
        FrontDoorProof::Counted(0),
        "{decision:?}"
    );
    assert_eq!(decision.engine_at_start, Some(8), "{decision:?}");
    assert_eq!(decision.engine_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.probes, 4, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(45), "{elapsed:?}");
    assert!(decision.proceeds(), "a held restart still restarts");

    // The record names which source said what, so the next audit does not have to
    // infer it from a journal line.
    let record = decision.to_json();
    assert_eq!(record["frontDoorAtStart"], 0);
    assert_eq!(record["frontDoorProof"], "counted");
    assert_eq!(record["engineAtStart"], 8);
    let line = decision.log_line();
    assert!(line.contains("frontDoor=0"), "{line}");
    assert!(line.contains("frontDoorProof=counted"), "{line}");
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
        || RestartProbe::Observed(sources(0, Some(3))),
    );

    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(3), "{decision:?}");
    assert_eq!(
        decision.front_door_at_release,
        FrontDoorProof::Counted(0),
        "{decision:?}"
    );
    assert_eq!(decision.engine_at_release, Some(3), "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    let line = decision.log_line();
    assert!(line.contains("engineAtRelease=3"), "{line}");
    assert!(line.contains("inFlightAtRelease=3"), "{line}");
}

/// (6) The asymmetry in the other direction: an idle engine is a measurement, so
/// a front door that answers `quiet:false` must not veto the restart for the
/// whole budget. Its `false` is about a registry it cannot see, and the gate does
/// not read that boolean at all — only the integer, and only as forensics. Driven
/// through the real probe, because the boolean is what the front host actually
/// serves.
#[test]
fn a_front_door_that_never_reports_quiet_cannot_veto_an_idle_engine() {
    let front = front_door(r#"{"quiet": false, "quiescent": false, "in_flight": 0}"#);
    let record = engine_record(engine_control(0));
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        10.0,
        Duration::from_millis(10),
        || Server::observe_sources(true, front, &record),
    );

    assert_eq!(decision.outcome, "quiet-now", "{decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "no hold");
    assert_eq!(decision.engine_at_start, Some(0), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, Some(0), "{decision:?}");
    assert_eq!(decision.to_json()["frontDoorAtStart"], 0);
    assert_eq!(decision.to_json()["frontDoorProof"], "counted");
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
        observation.front_door,
        FrontDoorProof::Counted(0),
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
    assert_eq!(observation.front_door, FrontDoorProof::Counted(0));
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
            front_door: FrontDoorProof::Counted(0),
            engine_in_flight: Some(2),
            engine_record: Some(EngineRecordState::Serving),
            requester: None,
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

// ---------------------------------------------------------------------------
// The hold must fit inside the patience of whoever asked for the restart.
// ---------------------------------------------------------------------------

/// A `tofu.execution-service/v1` record in the state the manager publishes at
/// spawn, before the engine binds its port
/// (`packages/tofu-manager/src/resident.rs`: `"state": "starting"`, no
/// `commandControl` yet). The `pid`/`processStartTime` pair is this test process,
/// so the record describes a live incarnation — the only kind the gate may read.
fn booting_engine_record() -> Object {
    let pid = i64::from(std::process::id());
    let ticks = procfs::start_ticks(pid).expect("this test process has /proc start ticks");
    object(serde_json::json!({
        "format": EXECUTION_SERVICE_FORMAT,
        "state": "starting",
        "serviceId": "svc-booting",
        "pid": u64::try_from(pid).expect("pid fits"),
        "processStartTime": u64::try_from(ticks).expect("ticks fit"),
    }))
}

/// (9) The ceiling is a name, and it sits below the callers' patience: a hold
/// longer than `curl -m 600` is a hold the caller never saw — it dies with
/// "the restart is unconfirmed" while the restart happens anyway. Raising the
/// ceiling is only honest together with raising the callers' patience, so the
/// numbers are pinned here.
#[test]
fn the_hold_budget_ceiling_stays_below_the_callers_patience() {
    assert_eq!(RESTART_QUIESCE_CALLER_PATIENCE_S, 600.0);
    assert_eq!(RESTART_QUIESCE_CEILING_MAX_WAIT_S, 300.0);
    // The property, over every request a caller could name and over the largest
    // one possible: nothing the gate is ever handed reaches the caller's patience.
    for request in [0.0, 1.0, 120.0, 300.0, 599.0, 600.0, 3600.0, f64::MAX] {
        let budget = RestartQuiesceBudget::for_request(request);
        assert!(
            budget.effective_s < RESTART_QUIESCE_CALLER_PATIENCE_S,
            "request {request} must stay inside the callers' patience, got {}",
            budget.effective_s
        );
    }
    // The booting grace is shorter than the budget it shortens, so it can never
    // become a second, hidden deadline.
    assert_eq!(
        RESTART_QUIESCE_BOOTING_GRACE_S.min(RESTART_QUIESCE_CEILING_MAX_WAIT_S),
        RESTART_QUIESCE_BOOTING_GRACE_S,
    );

    // A request under the ceiling is honoured exactly, and `0` still disables the
    // hold: the ceiling only ever shortens, it never invents a budget.
    let honoured = RestartQuiesceBudget::for_request(120.0);
    assert_eq!(honoured.requested_s, 120.0);
    assert_eq!(honoured.effective_s, 120.0);
    assert!(!honoured.clamped());
    let disabled = RestartQuiesceBudget::for_request(0.0);
    assert_eq!(disabled.effective_s, 0.0);
    assert!(!disabled.clamped());

    // An absurd request keeps its provenance and is clamped to the ceiling.
    let clamped = RestartQuiesceBudget::for_request(3600.0);
    assert_eq!(clamped.requested_s, 3600.0);
    assert_eq!(clamped.effective_s, RESTART_QUIESCE_CEILING_MAX_WAIT_S);
    assert!(clamped.clamped());
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// (10) `TOFU_SUPERVISOR_RESTART_QUIESCE_MAX_WAIT_S=3600` is neither obeyed nor
/// ignored: the budget spent is the ceiling, and the record and the log carry the
/// number the owner asked for beside the number the gate used. Delete the clamp in
/// `RestartQuiesceBudget::for_request` and `maxWaitS` reports 3600 while the
/// caller times out at 600 — the failure this test exists to catch.
#[test]
fn an_absurd_override_is_clamped_and_the_record_says_so() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    std::env::set_var(RESTART_QUIESCE_MAX_WAIT_ENV, "3600");
    let budget = restart_quiesce_budget();
    let effective = restart_quiesce_max_wait_s();
    std::env::remove_var(RESTART_QUIESCE_MAX_WAIT_ENV);

    assert_eq!(budget.requested_s, 3600.0);
    assert_eq!(
        effective, RESTART_QUIESCE_CEILING_MAX_WAIT_S,
        "the environment cannot buy a hold the callers cannot wait for"
    );
    assert!(budget.clamped());

    // The gate applies the ceiling to whatever budget it is handed, so no caller
    // (and no future env plumbing) can route around it. An idle engine releases at
    // once, so the clamped budget itself is never spent.
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        3600.0,
        Duration::from_millis(10),
        || RestartProbe::Observed(engine_count(0)),
    );
    assert!(started.elapsed() < Duration::from_secs(2), "no hold");
    assert_eq!(decision.outcome, "quiet-now", "{decision:?}");
    assert_eq!(decision.max_wait_s, RESTART_QUIESCE_CEILING_MAX_WAIT_S);
    assert_eq!(decision.max_wait_clamped_from, Some(3600.0));

    let record = decision.to_json();
    assert_eq!(record["maxWaitS"], 300.0);
    assert_eq!(record["maxWaitClampedFromS"], 3600.0);
    assert_eq!(record["maxWaitCeilingS"], 300.0);
    assert_eq!(record["callerPatienceS"], 600.0);
    let line = decision.log_line();
    assert!(line.contains("maxWaitS=300.0"), "{line}");
    assert!(line.contains("maxWaitClampedFromS=3600.0"), "{line}");
    assert!(line.contains("maxWaitCeilingS=300.0"), "{line}");

    // A request under the ceiling reports no clamp at all.
    let honoured = await_restart_quiescence(
        "release-server",
        "release-server",
        60.0,
        Duration::from_millis(10),
        || RestartProbe::Observed(engine_count(0)),
    );
    assert_eq!(honoured.max_wait_s, 60.0, "{honoured:?}");
    assert_eq!(honoured.max_wait_clamped_from, None, "{honoured:?}");
    assert_eq!(
        honoured.to_json()["maxWaitClampedFromS"],
        serde_json::Value::Null
    );
}

// ---------------------------------------------------------------------------
// A booting engine is not an unreadable one.
// ---------------------------------------------------------------------------

/// (11) The worker writes its lock before it binds, so a restart that arrives
/// while it boots sees `worker_running` with an engine that has published
/// nothing. Its record says `state == "starting"`: no attempt exists to discard,
/// so paying the whole budget is a hold nobody needed, and releasing it as
/// `deadline-unobserved` (or as `quiet-now`) is a record that does not admit what
/// happened. The gate pays one short grace and names the record instead.
///
/// Sensitivity: delete the `engine-not-ready` arm of `await_restart_quiescence`
/// and this release becomes `deadline-unobserved` after the whole budget — the
/// assertions on the outcome and on the elapsed time both fail.
#[test]
fn a_booting_engine_is_released_under_a_name_that_says_nothing_could_be_settled() {
    let record = booting_engine_record();
    // The worker lock says running (it is written before `bind`) and nothing
    // listens on port 0: this is what a restart during a boot sees.
    let RestartProbe::Observed(observation) = Server::observe_sources(true, 0, &record) else {
        panic!("a running worker is observed, even while it boots");
    };
    assert_eq!(
        observation.engine_record,
        Some(EngineRecordState::Starting),
        "the record's own word, read through the real observation"
    );
    assert_eq!(
        observation.engine_in_flight, None,
        "a pre-serving record answers no count, and None is not zero"
    );
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Refused,
        "the record names no port: refused, which is proof, not a zero"
    );
    assert!(
        !observation.quiet,
        "a booting engine said nothing: not quiet"
    );

    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.4,
        Duration::from_millis(20),
        || Server::observe_sources(true, 0, &record),
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "engine-not-ready", "{decision:?}");
    assert_ne!(decision.outcome, "quiet-now", "{decision:?}");
    assert_ne!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert!(
        decision.proceeds(),
        "the restart still happens: {decision:?}"
    );
    assert!(
        decision.probes >= 2,
        "the grace is one poll, paid before the release: {decision:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(10),
        "the grace is real: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "a booting engine must not pay the 400ms budget: {elapsed:?}"
    );
    // Nothing is invented: the engine published no count, so no count is claimed.
    assert_eq!(decision.in_flight_at_start, None, "{decision:?}");
    assert_eq!(decision.engine_at_start, None, "{decision:?}");
    assert_eq!(decision.engine_at_release, None, "{decision:?}");

    let record_json = decision.to_json();
    assert_eq!(record_json["engineAtStart"], "not-ready");
    assert_eq!(record_json["engineAtRelease"], "not-ready");
    assert_eq!(record_json["engineRecordState"], "starting");
    assert_eq!(
        record_json["settlement"],
        "engine_booting_nothing_to_settle"
    );
    let line = decision.log_line();
    assert!(line.contains("outcome=engine-not-ready"), "{line}");
    assert!(line.contains("engine=not-ready"), "{line}");
    assert!(line.contains("engineRecordState=starting"), "{line}");
    assert!(
        line.contains("settlement=engine_booting_nothing_to_settle"),
        "{line}"
    );
    assert!(!line.contains("outcome=quiet"), "{line}");
}

/// (11a) A pre-serving record never shortens a hold over attempts another source
/// can see. Drop the `front_door` proof guard in
/// `RestartTriggerObservation::is_booting_with_nothing_to_settle` and this
/// release lands on three front-door attempts' worth of nothing.
#[test]
fn a_booting_record_never_shortens_a_hold_over_attempts_a_source_can_see() {
    let front = front_door(r#"{"quiet": false, "quiescent": false, "in_flight": 3}"#);
    let record = booting_engine_record();

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a running worker is observed");
    };
    assert_eq!(observation.engine_record, Some(EngineRecordState::Starting));
    assert_eq!(observation.front_door, FrontDoorProof::Counted(3));

    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    assert_ne!(
        decision.outcome, "engine-not-ready",
        "work a source can see outranks a pre-serving record: {decision:?}"
    );
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert_eq!(
        decision.to_json()["settlement"],
        "planned_restart_engine_unobserved"
    );
}

// ---------------------------------------------------------------------------
// An unmeasurable front door is not a quiet one.
// ---------------------------------------------------------------------------
//
// The boot-release guard (`is_booting_with_nothing_to_settle`) used to read
// `front_door_in_flight.unwrap_or(0) == 0`, so *no count* became *zero* and the
// hold released on "could not measure". The engine already follows "unknown is
// never quiet"; these tests hold the front door to the same doctrine, in the
// three shapes the audit measured:
//
//   (i)   the port is unbound          -> `refused`: proof, releases the hold;
//   (ii)  it answers `500` with a body claiming `in_flight:3`
//                                      -> `unknown`: the front door is up and its
//                                         real count may be above zero;
//   (iii) it accepts and never answers -> `unknown`: no proof either way.
//
// The positive control (`a_counted_zero_front_door_releases_the_boot_hold`) keeps
// the fix from degenerating into "never release": a measured zero still releases.
//
// ### Sensitivity (each revert applied alone, then restored)
//
// * (a) `is_booting_with_nothing_to_settle` back to
//   `self.front_door.count().unwrap_or(0) == 0` — "could not measure" is zero
//   again: the `500` case releases at probe 2 as `engine-not-ready`
//   (`front_door_at_start: Unknown`, `waited_s: 0.0208` of a 0.2 s budget), and
//   `a_front_door_answering_500_never_releases_a_boot_hold`,
//   `a_front_door_that_accepts_and_never_answers_is_unknown_and_never_releases`
//   and `a_2xx_body_without_an_in_flight_integer_is_unknown_not_zero` all fail
//   (18 passed / 3 failed).
// * (b) `FrontDoorProof::proves_nothing_in_flight` back to
//   `matches!(self, Counted(0))` — a refusal no longer proves anything: the
//   unbound-port worker wedges its whole budget (`outcome: "deadline-unobserved"`,
//   `probes: 21`, `front_door_at_start: Refused`) and
//   `an_unbound_front_door_is_refused_and_releases_the_boot_hold` plus
//   `a_booting_engine_is_released_under_a_name_that_says_nothing_could_be_settled`
//   fail (19 passed / 2 failed).
// * (c) `observe_front_door`'s missing-key arm back to
//   `unwrap_or(FrontDoorProof::Counted(0))` — a `2xx` `{}` is a measured zero
//   again: `a_2xx_body_without_an_in_flight_integer_is_unknown_not_zero` fails
//   with `left: Counted(0) right: Unknown` (20 passed / 1 failed).
//
// All three are single-line reverts of the fix, and each one makes its own test
// fail while the rest stay green — the change is load-bearing, not decoration.

/// (12) The audit's shape (ii). A front door answering `500` is up and failing;
/// its body's `in_flight:3` is not a measurement, and its real count may be above
/// zero. Restore `front_door.proves_nothing_in_flight()`'s `unwrap_or(0)` (treat
/// `unknown` as zero) and the boot hold releases at probe 2 as `engine-not-ready`.
#[test]
fn a_front_door_answering_500_never_releases_a_boot_hold() {
    let front = front_door_answering(500, r#"{"quiet": false, "in_flight": 3}"#);
    let record = booting_engine_record();

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a running worker is observed");
    };
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Unknown,
        "a 500 is not a count, whatever its body claims"
    );

    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    let elapsed = started.elapsed();

    assert_ne!(
        decision.outcome, "engine-not-ready",
        "an unmeasurable front door may hide attempts: {decision:?}"
    );
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert!(
        elapsed >= Duration::from_millis(180),
        "unknown holds the budget: {elapsed:?}"
    );
    assert_eq!(
        decision.front_door_at_start,
        FrontDoorProof::Unknown,
        "{decision:?}"
    );
    assert_eq!(
        decision.to_json()["settlement"],
        "planned_restart_engine_unobserved"
    );

    // The record separates "I looked and it was zero" from "I could not look".
    let record_json = decision.to_json();
    assert_eq!(record_json["frontDoorProof"], "unknown");
    assert_eq!(record_json["frontDoorAtStart"], serde_json::Value::Null);
    let line = decision.log_line();
    assert!(line.contains("frontDoorProof=unknown"), "{line}");
    assert!(!line.contains("frontDoor=0"), "{line}");
}

/// (13) The audit's shape (iii). The front door accepts the connection and never
/// answers, so the 2 s probe times out: `unknown`, never zero. Driven through the
/// real probe, and then through the real boot hold with that same observation.
#[test]
fn a_front_door_that_accepts_and_never_answers_is_unknown_and_never_releases() {
    let front = front_door_that_never_answers();
    let record = booting_engine_record();

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a running worker is observed");
    };
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Unknown,
        "silence after an accepted connect is not a count of zero"
    );

    // The same `unknown` proof through the hold: it must spend the whole budget
    // rather than take the booting grace.
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || {
            RestartProbe::Observed(RestartTriggerObservation::combine_with_record(
                FrontDoorProof::Unknown,
                None,
                Some(EngineRecordState::Starting),
            ))
        },
    );
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert!(
        started.elapsed() >= Duration::from_millis(180),
        "unknown holds the budget: {decision:?}"
    );
    assert_eq!(decision.to_json()["frontDoorProof"], "unknown");
}

/// (14) The audit's shape (ii) in its other form: a `2xx` body with no integer
/// `in_flight` (`{}`) is not a count of zero. Delete the integer check in
/// `Server::observe_front_door` (fold the missing key into `Counted(0)`) and the
/// boot hold releases at probe 2 as `engine-not-ready`.
#[test]
fn a_2xx_body_without_an_in_flight_integer_is_unknown_not_zero() {
    let front = front_door("{}");
    let record = booting_engine_record();

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a running worker is observed");
    };
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Unknown,
        "a body with no `in_flight` measured nothing"
    );

    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
    assert_eq!(
        decision.to_json()["frontDoorProof"],
        "unknown",
        "the record says it could not look"
    );

    // The hand-fed equivalent, so the claim is about the guard and not only about
    // the probe: `unknown` beside a pre-serving record still holds.
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || RestartProbe::Observed(unmeasured_front_door(None)),
    );
    assert_eq!(decision.outcome, "deadline-unobserved", "{decision:?}");
}

/// (15) The positive control: a front door that *measured* zero still releases the
/// boot hold, under a name that says which proof carried it. Without this test the
/// fix could satisfy everything above by never releasing at all.
#[test]
fn a_counted_zero_front_door_releases_the_boot_hold() {
    let front = front_door(FRONT_DOOR_CONSTANT);
    let record = booting_engine_record();

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a running worker is observed");
    };
    assert_eq!(observation.front_door, FrontDoorProof::Counted(0));

    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.4,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "engine-not-ready", "{decision:?}");
    assert!(
        elapsed < Duration::from_millis(300),
        "a measured zero costs the grace, not the budget: {elapsed:?}"
    );
    let record_json = decision.to_json();
    assert_eq!(record_json["frontDoorProof"], "counted");
    assert_eq!(record_json["frontDoorAtStart"], 0);
    assert_eq!(
        record_json["settlement"],
        "engine_booting_nothing_to_settle"
    );
}

/// (16) The audit's shape (i), with a real refusal rather than a `0` port: nothing
/// listens on the port the record names, so no attempt can be accepted there and
/// the boot hold releases immediately — and says `refused`. Make `refused` hold the
/// full budget (drop it from `proves_nothing_in_flight`) and this test wedges for
/// the whole 0.4 s and reports `deadline-unobserved`: the opposite failure, a gate
/// that waits forever on a port that cannot exist yet.
#[test]
fn an_unbound_front_door_is_refused_and_releases_the_boot_hold() {
    let front = unbound_port();
    let record = booting_engine_record();

    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("a running worker is observed");
    };
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Refused,
        "nothing listens: positive proof, not a guessed zero"
    );

    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.4,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    let elapsed = started.elapsed();

    assert_eq!(
        decision.outcome, "engine-not-ready",
        "a port that cannot accept an attempt cannot hold the restart: {decision:?}"
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "refused releases without paying the budget: {elapsed:?}"
    );
    let record_json = decision.to_json();
    assert_eq!(record_json["frontDoorProof"], "refused");
    assert_eq!(
        record_json["frontDoorAtStart"],
        serde_json::Value::Null,
        "no count is invented for a refusal"
    );
    let line = decision.log_line();
    assert!(line.contains("frontDoor=refused"), "{line}");
    assert!(line.contains("frontDoorProof=refused"), "{line}");
}
