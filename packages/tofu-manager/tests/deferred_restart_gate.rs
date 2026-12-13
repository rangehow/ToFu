//! The `/restart-deferred` door must observe the engine, not the front-door
//! constant.
//!
//! `6ec30c30d` + `a14d53991` gated `POST /restart` only. The deferred door still
//! decided quiescence from `GET /health/quiescence` — which the front host answers
//! with a hardcoded `{"quiet":true,"in_flight":0}` — and approved
//! `application-restart` (`wait_s == 0`) with **zero probes**, so the one restart
//! the application itself asks for could still stop a worker mid-Turn and cancel
//! live attempts without ever looking. That is the incident, one door over.
//!
//! These tests drive the real gate over real loopback sockets: a front door
//! serving exactly the constant the front host serves, and an engine control
//! surface answering `activeTurns` as `control_server.rs` does. What they pin:
//!
//! 1. live attempts the *engine* reports hold the deferred restart even while the
//!    front door says quiet — the door is measured by the engine, not the constant;
//! 2. an engine that cannot be read is named (`outcome=unobserved`,
//!    `settlement=engine_unobservable_restart_proceeded`, `engineAtStart=unknown`)
//!    and never reads as quiet, and it does not hold a budget nobody is waiting for;
//! 3. a `0`s budget (the `application-restart` default) stops being a silent
//!    `approved`: it takes exactly one observation and records `observed: false`
//!    with the reason, so "we did not look for settlement" is distinguishable from
//!    "we looked and it was clear";
//! 4. the deferred budget keeps its own meaning (`3600`s, unclamped) while the
//!    blocking door stays clamped below its callers' patience — one rule, two
//!    policies, both recorded.
//!
//! ### Sensitivity (each of these tests was checked against its own revert)
//!
//! * (1) reverting the observation to the front-door constant (the pre-audit
//!   `worker_quiescence`) makes the deferred gate release `quiet-now` on the first
//!   probe while four attempts are live — test 1 red.
//! * (2) reverting the named-null (an unreadable engine counted as quiet) makes the
//!   deferred gate release `quiet-now` — test 2 red.
//! * (3) reverting the `observed: false` record makes the deliberate skip
//!   indistinguishable from a clear look — test 3 red.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};
use tofu_manager::engine_control::{CONTROL_FORMAT, EXECUTION_SERVICE_FORMAT};
use tofu_manager::http::{
    await_deferred_restart_quiescence, await_restart_quiescence, deferred_quiesce_max_wait_s,
    FrontDoorProof, RestartProbe, RestartTriggerDoor, Server, RESTART_QUIESCE_CEILING_MAX_WAIT_S,
};
use tofu_manager::json::Object;
use tofu_manager::procfs;

/// The exact answer the front host gives `GET /health/quiescence`
/// (`packages/tofu-front-rs/host/src/routes/non_v4.rs`): a constant that never
/// looks at the engine's registry.
const FRONT_DOOR_CONSTANT: &str = r#"{"quiet":true,"quiescent":true,"in_flight":0}"#;

/// The default defer budget for a non-application source
/// (`DEFER_QUIESCE_DEFAULT_MAX_WAIT_S`).
const DEFER_DEFAULT_MAX_WAIT_S: f64 = 3600.0;

/// A loopback HTTP server answering one JSON body to every request, so the gate's
/// real probe (`probe::get_json`) — not a stub — is what reads it.
fn front_door(body: &'static str) -> u16 {
    front_door_answering(200, body)
}

/// The same door, answering with an explicit status: a `500` whose body still
/// claims a count is the audit's second shape of an unmeasurable front door.
fn front_door_answering(status: u16, body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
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
                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                if status == 200 { "OK" } else { "Internal Server Error" },
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    port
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

/// A port nothing listens on: the engine record points there and the probe fails
/// exactly as it does for a dead or reshuffled engine.
fn dead_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.local_addr().expect("addr").port()
}

/// (1) The incident, through the deferred door: the front door says quiet while
/// the engine reports four live attempts, so the deferred restart is held for them
/// — it is not approved on the strength of a constant it cannot see past.
#[test]
fn a_deferred_restart_over_live_attempts_is_not_released_by_the_front_door_constant() {
    let front = front_door(FRONT_DOOR_CONSTANT);
    let engine = engine_control(4);
    let record = engine_record(engine);

    let started = Instant::now();
    let decision = await_deferred_restart_quiescence(
        "http-deferred",
        "http-deferred",
        0.4,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    let elapsed = started.elapsed();

    // The engine's count is what the gate saw, and the front door's constant is
    // reported next to it as the blind source it is.
    assert_eq!(decision.engine_at_start, Some(4), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, Some(4), "{decision:?}");
    assert_eq!(
        decision.front_door_at_start,
        FrontDoorProof::Counted(0),
        "{decision:?}"
    );
    // Held for the whole budget instead of releasing at the first probe, and it
    // says it released with the attempts still there.
    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert!(
        decision.probes > 1,
        "the gate must poll, not glance: {decision:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(300),
        "held for its budget: {decision:?}"
    );
    assert!(decision.observed, "a read count is evidence: {decision:?}");
    assert!(!decision.settles_quietly(), "{decision:?}");
    assert_eq!(decision.settlement(), "planned_restart", "{decision:?}");
    assert_eq!(decision.door, RestartTriggerDoor::Deferred);

    let json = decision.to_json();
    assert_eq!(json["door"], "deferred");
    assert_eq!(json["engineAtStart"], 4);
    assert_eq!(json["settlement"], "planned_restart");
    let line = decision.log_line();
    assert!(line.contains("outcome=deadline"), "{line}");
    assert!(line.contains("engine=4"), "{line}");
}

/// (2) An engine the deferred door cannot read is *named*, never counted as quiet,
/// and it does not burn a budget nobody is waiting for.
#[test]
fn an_unreadable_engine_is_named_by_the_deferred_door_and_never_reads_as_quiet() {
    let front = front_door(FRONT_DOOR_CONSTANT);
    let record = engine_record(dead_port());

    let started = Instant::now();
    let decision = await_deferred_restart_quiescence(
        "http-deferred",
        "http-deferred",
        DEFER_DEFAULT_MAX_WAIT_S,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "unobserved", "{decision:?}");
    assert_eq!(decision.engine_at_start, None, "{decision:?}");
    assert_eq!(
        decision.front_door_at_start,
        FrontDoorProof::Counted(0),
        "{decision:?}"
    );
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(!decision.observed, "nothing was observed: {decision:?}");
    assert!(!decision.settles_quietly(), "{decision:?}");
    assert_eq!(
        decision.settlement(),
        "engine_unobservable_restart_proceeded",
        "{decision:?}"
    );
    // The budget is 3600s; the requester already has its 202, so the gate names the
    // absence of a reading instead of holding for an hour to proceed anyway.
    assert!(
        elapsed < Duration::from_secs(5),
        "did not block: {elapsed:?}"
    );
    assert_eq!(
        decision.max_wait_s, DEFER_DEFAULT_MAX_WAIT_S,
        "{decision:?}"
    );

    let json = decision.to_json();
    assert_eq!(json["outcome"], "unobserved");
    assert_eq!(json["engineAtStart"], "unknown");
    assert_eq!(json["engineAtRelease"], "unknown");
    assert_eq!(json["settlement"], "engine_unobservable_restart_proceeded");
    assert_eq!(json["observed"], false);
    assert!(
        decision.log_line().contains("engine=unknown"),
        "{}",
        decision.log_line()
    );
}

/// (3) The `application-restart` default budget is `0`s. That is no longer a
/// silent `approved`: the gate takes the one observation it owes and says, on the
/// record, that it did not wait for settlement.
#[test]
fn a_zero_budget_deferred_restart_records_that_it_did_not_wait() {
    // The real default for the source the application itself asks for.
    assert_eq!(deferred_quiesce_max_wait_s("application-restart"), 0.0);

    let front = front_door(FRONT_DOOR_CONSTANT);
    let engine = engine_control(3);
    let record = engine_record(engine);

    let decision = await_deferred_restart_quiescence(
        "application-restart",
        "application-restart",
        0.0,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );

    // Exactly one observation: the skip is about waiting, never about looking.
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert_eq!(decision.outcome, "not-waited", "{decision:?}");
    // What it saw is on the record — the three attempts the restart will discard.
    assert_eq!(decision.engine_at_start, Some(3), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, Some(3), "{decision:?}");
    // And what it did *not* do is on the record too.
    assert!(!decision.observed, "{decision:?}");
    assert!(!decision.settles_quietly(), "{decision:?}");
    assert_eq!(
        decision.settlement(),
        "planned_restart_without_waiting",
        "{decision:?}"
    );
    let reason = decision
        .observed_skip_reason
        .as_deref()
        .expect("the skip carries its reason");
    assert!(reason.contains("skipped"), "{reason}");
    assert!(reason.contains("application-restart"), "{reason}");

    let json = decision.to_json();
    assert_eq!(json["observed"], false);
    assert_eq!(json["outcome"], "not-waited");
    assert_eq!(json["inFlightAtStart"], 3);
    assert_eq!(json["settlement"], "planned_restart_without_waiting");
    assert!(json["observedSkipReason"].is_string());
    // The old word must be gone: nothing about this release was "approved".
    assert_ne!(json["outcome"], "approved");
    let line = decision.log_line();
    assert!(line.contains("observed=false"), "{line}");
    assert!(
        line.contains("settlement=planned_restart_without_waiting"),
        "{line}"
    );
}

/// (4) One rule, two budget policies: the deferred door keeps `3600`s (nobody is
/// waiting on a `202`, so nothing may shorten it) while the blocking door is still
/// clamped below its callers' patience — and each record names only its own bound.
#[test]
fn the_deferred_budget_is_not_clamped_and_the_record_says_only_its_own_bound() {
    assert_eq!(
        deferred_quiesce_max_wait_s("http-deferred"),
        DEFER_DEFAULT_MAX_WAIT_S
    );

    // A worker that is not serving releases on the first probe, so a `3600`s request
    // costs nothing to make: only the *recorded* budget differs between the doors.
    let decision = await_deferred_restart_quiescence(
        "http-deferred",
        "http-deferred",
        DEFER_DEFAULT_MAX_WAIT_S,
        Duration::from_millis(20),
        || RestartProbe::NotServing,
    );
    assert_eq!(decision.outcome, "not-serving", "{decision:?}");
    assert_eq!(decision.settlement(), "nothing_to_settle", "{decision:?}");
    assert!(decision.observed, "the worker lock was read: {decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert_eq!(
        decision.max_wait_s, DEFER_DEFAULT_MAX_WAIT_S,
        "{decision:?}"
    );
    assert_eq!(decision.max_wait_clamped_from, None, "{decision:?}");

    let json = decision.to_json();
    assert_eq!(json["maxWaitS"], DEFER_DEFAULT_MAX_WAIT_S);
    assert_eq!(json["maxWaitClampedFromS"], serde_json::Value::Null);
    assert_eq!(json["requesterAnswered"], true);
    assert_eq!(json["maxWaitCeilingS"], serde_json::Value::Null);
    assert!(
        decision.log_line().contains("maxWaitCeilingS=none"),
        "{}",
        decision.log_line()
    );

    let blocking = await_restart_quiescence(
        "http",
        "http",
        DEFER_DEFAULT_MAX_WAIT_S,
        Duration::from_millis(20),
        || RestartProbe::NotServing,
    );
    assert_eq!(blocking.door, RestartTriggerDoor::Blocking);
    assert_eq!(blocking.max_wait_s, RESTART_QUIESCE_CEILING_MAX_WAIT_S);
    assert_eq!(
        blocking.max_wait_clamped_from,
        Some(DEFER_DEFAULT_MAX_WAIT_S)
    );
    assert_eq!(
        blocking.to_json()["maxWaitCeilingS"],
        RESTART_QUIESCE_CEILING_MAX_WAIT_S
    );
}

/// (5) The two doors are one rule: for the same observation they reach the same
/// verdict, so the deferred path cannot drift into a looser one. The only verdict
/// that differs by name is the unreadable engine, which the deferred door names on
/// the spot (`unobserved`) instead of holding out a budget for a requester that is
/// already gone — and both of those are admissions, never `quiet`.
#[test]
fn both_doors_reach_the_same_verdict_for_the_same_observation() {
    // `(label, engine count, blocking verdict, deferred verdict)`; `None` is an
    // engine that cannot be read.
    let cases: [(&str, Option<u64>, &str, &str); 3] = [
        ("quiet", Some(0), "quiet-now", "quiet-now"),
        ("live", Some(2), "deadline", "deadline"),
        ("unreadable", None, "deadline-unobserved", "unobserved"),
    ];
    for (label, engine, blocking_expected, deferred_expected) in cases {
        let front = front_door(FRONT_DOOR_CONSTANT);
        let record = engine_record(match engine {
            Some(count) => engine_control(count),
            None => dead_port(),
        });
        // A 0.05s budget with a 10ms poll keeps the "live" case to a handful of
        // probes; the blocking door's ceiling does not bite at this size.
        let blocking =
            await_restart_quiescence("http", "http", 0.05, Duration::from_millis(10), || {
                Server::observe_sources(true, front, &record)
            });
        assert_eq!(
            blocking.outcome, blocking_expected,
            "blocking/{label}: {blocking:?}"
        );

        let deferred = await_deferred_restart_quiescence(
            "http",
            "http",
            0.05,
            Duration::from_millis(10),
            || Server::observe_sources(true, front, &record),
        );
        assert_eq!(
            deferred.outcome, deferred_expected,
            "deferred/{label}: {deferred:?}"
        );
        // Neither door may call an unreadable engine quiet, and both name the
        // absence of a reading as the absence of evidence.
        assert!(
            !deferred.settles_quietly() || engine.is_some(),
            "{deferred:?}"
        );
        if engine.is_some() {
            assert_eq!(
                blocking.engine_at_start, deferred.engine_at_start,
                "door drift on {label}"
            );
            assert_eq!(blocking.settlement(), deferred.settlement(), "{label}");
        }
    }
}

/// (6) The deferred door's reading is the engine's, not the front door's: whether
/// the front door cannot be read at all (the pre-audit `None` that used to be
/// treated as approval), answers a `500` whose body still claims a count, or
/// answers its quiet constant, the engine's own count still decides.
///
/// The three front-door outcomes are named apart on the record
/// (`FrontDoorProof`: `counted`/`refused`/`unknown`) precisely so this test can
/// assert *which* one it saw instead of the old `Option`, where `None` meant both
/// "nothing listens" and "I could not look".
#[test]
fn a_front_door_that_cannot_be_read_does_not_hide_the_engines_count() {
    let front = front_door(FRONT_DOOR_CONSTANT);
    let unreachable_front = dead_port();
    let engine = engine_control(5);
    let record = engine_record(engine);

    let decision = await_deferred_restart_quiescence(
        "http-deferred",
        "http-deferred",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, unreachable_front, &record),
    );
    // An unbound port is a *refusal*, which is positive proof and still not a
    // count: the engine's five attempts outrank it either way.
    assert_eq!(
        decision.front_door_at_start,
        FrontDoorProof::Refused,
        "{decision:?}"
    );
    assert_eq!(decision.engine_at_start, Some(5), "{decision:?}");
    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert!(!decision.settles_quietly(), "{decision:?}");

    // A `500` whose body claims a count is `unknown`, never that count: the front
    // door is up and the number it printed is not a measurement.
    let broken_front = front_door_answering(500, r#"{"quiet": true, "in_flight": 0}"#);
    let broken = await_deferred_restart_quiescence(
        "http-deferred",
        "http-deferred",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, broken_front, &record),
    );
    assert_eq!(
        broken.front_door_at_start,
        FrontDoorProof::Unknown,
        "{broken:?}"
    );
    assert_eq!(broken.engine_at_start, Some(5), "{broken:?}");
    assert_eq!(broken.outcome, "deadline", "{broken:?}");
    assert!(!broken.settles_quietly(), "{broken:?}");

    // And the readable front door changes nothing: it never outranks the engine.
    let quiet_looking = await_deferred_restart_quiescence(
        "http-deferred",
        "http-deferred",
        0.2,
        Duration::from_millis(20),
        || Server::observe_sources(true, front, &record),
    );
    assert_eq!(
        quiet_looking.front_door_at_start,
        FrontDoorProof::Counted(0)
    );
    assert_eq!(quiet_looking.outcome, "deadline", "{quiet_looking:?}");
}

/// (7) The wiring itself: the deferred door has no second, looser rule to fall back
/// to. Tests 1-6 prove the rule the gate *runs*; this one proves the deferred
/// scheduler is wired to that rule and that the front-door-only decider the audit
/// found (`worker_quiescence`) is gone rather than merely unused.
///
/// It is a source guard on purpose: a revert of the wiring (re-inlining a
/// `/health/quiescence` read into the deferred thread) would leave every
/// behavioural test above green while restoring the incident, and that is exactly
/// the class of change no compiler and no unit test can see.
#[test]
fn the_deferred_scheduler_observes_through_the_shared_gate_and_has_no_second_rule() {
    let source = include_str!("../src/http.rs");

    // The front door's `/health/quiescence` is read in exactly one place: the single
    // observation both doors share.
    assert_eq!(
        source.matches("\"/health/quiescence\"").count(),
        1,
        "the front door's quiescence probe must live only in the shared observation"
    );
    // The front-door-only decider must stay deleted.
    assert!(
        !source.contains("fn worker_quiescence"),
        "the deferred door's front-door-only decider is back"
    );

    // The deferred thread decides through the shared gate ...
    let scheduler = source
        .split("fn schedule_deferred_restart")
        .nth(1)
        .expect("schedule_deferred_restart is the deferred door");
    assert!(
        scheduler.contains("Self::deferred_restart_gate("),
        "the deferred door does not run the shared gate"
    );
    assert!(
        !scheduler.contains("/health/quiescence"),
        "the deferred door reads the front-door constant directly again"
    );

    // ... and the shared gate is the same observation the blocking door uses.
    let gate = source
        .split("fn deferred_restart_gate")
        .nth(1)
        .expect("deferred_restart_gate is the deferred door's hold");
    assert!(
        gate.contains("await_deferred_restart_quiescence("),
        "the deferred door does not run the shared rule"
    );
    assert!(
        gate.contains("Self::observe_worker_live_attempts(manager)"),
        "the deferred door does not observe the engine"
    );
}
