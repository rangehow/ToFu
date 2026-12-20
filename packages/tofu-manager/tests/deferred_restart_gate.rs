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
            if stream.write_all(response.as_bytes()).is_ok() {
                drop(stream.flush());
            }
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
    assert_eq!(decision.outcome, "cooperative-handoff", "{decision:?}");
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
    assert_eq!(
        decision.settlement(),
        "planned_restart_cooperative_handoff",
        "{decision:?}"
    );
    assert_eq!(decision.door, RestartTriggerDoor::Deferred);

    let json = decision.to_json();
    assert_eq!(json["door"], "deferred");
    assert_eq!(json["engineAtStart"], 4);
    assert_eq!(json["settlement"], "planned_restart_cooperative_handoff");
    assert_eq!(json["proceedReason"], "cooperative-restart-handoff");
    let line = decision.log_line();
    assert!(line.contains("outcome=cooperative-handoff"), "{line}");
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
        (
            "live",
            Some(2),
            "cooperative-handoff",
            "cooperative-handoff",
        ),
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
    assert_eq!(decision.outcome, "cooperative-handoff", "{decision:?}");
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
    assert_eq!(broken.outcome, "cooperative-handoff", "{broken:?}");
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
    assert_eq!(
        quiet_looking.outcome, "cooperative-handoff",
        "{quiet_looking:?}"
    );
}

/// (7) Real HTTP end-to-end wiring for `POST /restart-deferred`: drives the live
/// supervisor `Server` over loopback sockets against a front door serving the
/// quiet constant and an engine control surface whose `activeTurns` starts live
/// (`4`) and later drains to `0`.
///
/// Proves behaviorally (without grepping source):
/// - `POST /restart-deferred` returns `202` advertising engine observation and
///   quiescence wait, and its background scheduler actually probes the engine
///   control surface (not just `/health/quiescence`);
/// - while the engine still reports `4` active turns and the front door reports
///   `{"quiet":true,"in_flight":0}`, the deferred restart stays HELD (a second
///   `POST /restart-deferred` receives `409` "already pending" and `GET /status`
///   shows no `lastRestart` settled yet);
/// - once the engine drains to `0`, the deferred gate releases and proceeds to
///   `manager.restart`, settling `lastRestart.source == "http-deferred"`.
#[test]
fn the_deferred_http_route_holds_for_engine_attempts_and_releases_when_quiet() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use tofu_manager::http::Config;

    let scratch = std::env::temp_dir().join(format!(
        "tofu-deferred-http-live-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if scratch.exists() {
        std::fs::remove_dir_all(&scratch).expect("clean prior scratch");
    }
    std::fs::create_dir_all(scratch.join("packages/tofu-manager")).expect("create sentinel dir");
    std::fs::write(
        scratch.join("packages/tofu-manager/Cargo.toml"),
        "[package]\nname = \"tofu-manager\"\n",
    )
    .expect("write sentinel");

    // Loopback front door answering the quiet constant and counting hits.
    let front_hits = Arc::new(AtomicUsize::new(0));
    let front_stop = Arc::new(AtomicBool::new(false));
    let front_listener = TcpListener::bind("127.0.0.1:0").expect("bind front door");
    let front_port = front_listener.local_addr().expect("front addr").port();
    let front_hits_bg = front_hits.clone();
    let front_stop_bg = front_stop.clone();
    std::thread::spawn(move || {
        for stream in front_listener.incoming() {
            if front_stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { break };
            let mut raw = Vec::new();
            let mut buffer = [0u8; 1024];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => raw.extend_from_slice(&buffer[..read]),
                }
            }
            front_hits_bg.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                FRONT_DOOR_CONSTANT.len(),
                FRONT_DOOR_CONSTANT
            );
            if stream.write_all(response.as_bytes()).is_ok() {
                drop(stream.flush());
            }
        }
    });

    // Loopback fake engine control surface whose activeTurns is mutated live and
    // notifies the test on every probe received.
    let active_turns = Arc::new(AtomicU64::new(4));
    let engine_stop = Arc::new(AtomicBool::new(false));
    let (probe_tx, probe_rx) = mpsc::channel::<u64>();
    let engine_listener = TcpListener::bind("127.0.0.1:0").expect("bind engine");
    let engine_port = engine_listener.local_addr().expect("engine addr").port();
    let turns_bg = active_turns.clone();
    let engine_stop_bg = engine_stop.clone();
    std::thread::spawn(move || {
        for stream in engine_listener.incoming() {
            if engine_stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { break };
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
            let current = turns_bg.load(Ordering::SeqCst);
            let reply = serde_json::json!({
                "format": CONTROL_FORMAT,
                "requestId": request["requestId"],
                "result": { "ok": true, "activeTurns": current, "activeConnections": 1 },
                "error": serde_json::Value::Null,
            });
            let encoded = reply.to_string();
            let mut frame = Vec::with_capacity(4 + encoded.len());
            frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
            frame.extend_from_slice(encoded.as_bytes());
            if stream.write_all(&frame).is_ok() && stream.flush().is_ok() {
                probe_tx.send(current).ok();
            }
        }
    });

    // Point manager at the fake front door port; once manager.restart runs, the
    // scratch project has no built `tofu-server` binary so it refuses instantly
    // at server preparation (zero cargo builds).
    std::fs::write(scratch.join(".env"), format!("PORT={front_port}\n")).expect("write .env");

    let canonical = std::fs::canonicalize(&scratch).expect("canonicalize scratch");
    let canonical_str = canonical.to_string_lossy().into_owned();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind supervisor");
    let sup_port = listener.local_addr().expect("supervisor addr").port();
    let mut allowlist = BTreeSet::new();
    allowlist.insert(canonical_str.clone());
    let server = Server::new(Config {
        host: "127.0.0.1".into(),
        port: sup_port,
        allowlist,
        source_root: canonical.clone(),
        owner_pid: None,
    })
    .expect("create supervisor server");

    // Publish the live engine service record directly where the manager reads it.
    let manager = server
        .managers
        .get(&canonical_str)
        .expect("allowlisted manager")
        .clone();
    std::fs::create_dir_all(
        manager
            .execution
            .state_path
            .parent()
            .expect("execution state parent"),
    )
    .expect("create execution state dir");
    let mut record = engine_record(engine_port);
    record.insert("projectPath".into(), serde_json::json!(canonical_str));
    tofu_manager::json::write_private_atomic(
        &manager.execution.state_path,
        &serde_json::Value::Object(record),
    )
    .expect("write private execution record");

    let serve_server = server.clone();
    let serve_thread = std::thread::spawn(move || serve_server.serve(listener));

    let http_json = |method: &str,
                     target: &str,
                     body: Option<&serde_json::Value>|
     -> (u16, serde_json::Value) {
        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", sup_port)).expect("connect supervisor");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let payload = body.map(|v| v.to_string()).unwrap_or_default();
        let req = if body.is_some() {
            format!(
                "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
        } else {
            format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        };
        stream.write_all(req.as_bytes()).expect("write request");
        stream.flush().expect("flush request");
        let mut raw = String::new();
        stream.read_to_string(&mut raw).expect("read response");
        let (head, body_text) = raw.split_once("\r\n\r\n").expect("http response split");
        let status: u16 = head
            .lines()
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("parse status code");
        let json: serde_json::Value =
            serde_json::from_str(body_text).expect("parse json response body");
        (status, json)
    };

    // 1. Trigger POST /restart-deferred while engine reports 4 active turns.
    let (status, accepted) = http_json(
        "POST",
        "/restart-deferred",
        Some(&serde_json::json!({
            "projectPath": canonical_str,
            "source": "http-deferred",
        })),
    );
    assert_eq!(status, 202, "expected 202 Accepted: {accepted}");
    assert_eq!(accepted["ok"], true);
    assert_eq!(accepted["accepted"], true);
    assert_eq!(accepted["waitsForQuiescence"], true);
    assert_eq!(accepted["observesEngine"], true);
    assert_eq!(accepted["maxWaitS"], DEFER_DEFAULT_MAX_WAIT_S);

    // 2. Deterministically wait for the deferred scheduler to probe the fake engine.
    let observed_turns = probe_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("deferred scheduler must probe the engine control surface");
    assert_eq!(observed_turns, 4);
    assert!(
        front_hits.load(Ordering::SeqCst) >= 1,
        "shared observation must also have read the front door"
    );

    // 3. While the engine still reports 4 live attempts (and front door said quiet),
    //    the deferred restart must remain held: a second request gets 409 Conflict
    //    and no restart has been executed yet.
    let (dup_status, dup_body) = http_json(
        "POST",
        "/restart-deferred",
        Some(&serde_json::json!({
            "projectPath": canonical_str,
            "source": "http-deferred",
        })),
    );
    assert_eq!(
        dup_status, 409,
        "deferred restart must remain held: {dup_body}"
    );
    assert_eq!(dup_body["ok"], false);
    assert_eq!(dup_body["accepted"], false);
    assert_eq!(
        dup_body["message"],
        "A deferred worker restart is already pending."
    );
    assert!(
        manager.state_snapshot().get("lastRestart").is_none(),
        "restart must not fire while engine reports live attempts: {:?}",
        manager.state_snapshot()
    );

    // 4. Quiesce the engine to 0 active turns and wait for the probe observing 0.
    active_turns.store(0, Ordering::SeqCst);
    let mut saw_zero = false;
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < wait_deadline {
        let remaining = wait_deadline.saturating_duration_since(Instant::now());
        if let Ok(turns) = probe_rx.recv_timeout(remaining) {
            if turns == 0 {
                saw_zero = true;
                break;
            }
        }
    }
    assert!(
        saw_zero,
        "deferred gate never observed engine quiescing to 0"
    );

    // 5. Wait for manager.restart to settle lastRestart after release.
    let settle_deadline = Instant::now() + Duration::from_secs(10);
    let last_restart = loop {
        let snap = manager.state_snapshot();
        if let Some(record) = snap.get("lastRestart") {
            if record.get("outcome").and_then(serde_json::Value::as_str) == Some("refused") {
                break record.clone();
            }
        }
        assert!(
            Instant::now() < settle_deadline,
            "deferred restart did not invoke manager.restart after quiescence: {snap:?}"
        );
        std::thread::yield_now();
    };
    assert_eq!(last_restart["source"], "http-deferred");
    assert_eq!(last_restart["stage"], "server preparation");

    // 6. Clean shutdown of server and loopback listeners.
    server.request_shutdown();
    serve_thread.join().expect("server thread exits cleanly");
    front_stop.store(true, Ordering::SeqCst);
    engine_stop.store(true, Ordering::SeqCst);
    drop(std::net::TcpStream::connect(("127.0.0.1", front_port)));
    drop(std::net::TcpStream::connect(("127.0.0.1", engine_port)));
    std::fs::remove_dir_all(&scratch).expect("remove scratch dir");
}

/// (8) Even for `application-restart` (`maxWaitS == 0`), the live HTTP
/// `/restart-deferred` route still probes the engine once before proceeding to
/// `manager.restart` and advertises `waitsForQuiescence: false, observesEngine: true`.
#[test]
fn the_deferred_http_route_with_zero_budget_still_probes_the_engine_once() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use tofu_manager::http::Config;

    let scratch = std::env::temp_dir().join(format!(
        "tofu-deferred-http-zero-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if scratch.exists() {
        std::fs::remove_dir_all(&scratch).expect("clean prior scratch");
    }
    std::fs::create_dir_all(scratch.join("packages/tofu-manager")).expect("create sentinel dir");
    std::fs::write(
        scratch.join("packages/tofu-manager/Cargo.toml"),
        "[package]\nname = \"tofu-manager\"\n",
    )
    .expect("write sentinel");

    let front_port = front_door(FRONT_DOOR_CONSTANT);
    let engine_stop = Arc::new(AtomicBool::new(false));
    let (probe_tx, probe_rx) = mpsc::channel::<u64>();
    let engine_listener = TcpListener::bind("127.0.0.1:0").expect("bind engine");
    let engine_port = engine_listener.local_addr().expect("engine addr").port();
    let engine_stop_bg = engine_stop.clone();
    std::thread::spawn(move || {
        for stream in engine_listener.incoming() {
            if engine_stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { break };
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
                "result": { "ok": true, "activeTurns": 3, "activeConnections": 1 },
                "error": serde_json::Value::Null,
            });
            let encoded = reply.to_string();
            let mut frame = Vec::with_capacity(4 + encoded.len());
            frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
            frame.extend_from_slice(encoded.as_bytes());
            if stream.write_all(&frame).is_ok() && stream.flush().is_ok() {
                probe_tx.send(3).ok();
            }
        }
    });

    std::fs::write(
        scratch.join(".env"),
        format!("PORT={front_port}\nTOFU_FRONT_LISTEN=not-a-valid-listen-addr\n"),
    )
    .expect("write .env");

    let canonical = std::fs::canonicalize(&scratch).expect("canonicalize scratch");
    let canonical_str = canonical.to_string_lossy().into_owned();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind supervisor");
    let sup_port = listener.local_addr().expect("supervisor addr").port();
    let mut allowlist = BTreeSet::new();
    allowlist.insert(canonical_str.clone());
    let server = Server::new(Config {
        host: "127.0.0.1".into(),
        port: sup_port,
        allowlist,
        source_root: canonical.clone(),
        owner_pid: None,
    })
    .expect("create supervisor server");
    let manager = server
        .managers
        .get(&canonical_str)
        .expect("allowlisted manager")
        .clone();
    std::fs::create_dir_all(
        manager
            .execution
            .state_path
            .parent()
            .expect("execution state parent"),
    )
    .expect("create execution state dir");
    let mut record = engine_record(engine_port);
    record.insert("projectPath".into(), serde_json::json!(canonical_str));
    tofu_manager::json::write_private_atomic(
        &manager.execution.state_path,
        &serde_json::Value::Object(record),
    )
    .expect("write private execution record");

    let serve_server = server.clone();
    let serve_thread = std::thread::spawn(move || serve_server.serve(listener));

    let mut stream =
        std::net::TcpStream::connect(("127.0.0.1", sup_port)).expect("connect supervisor");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let payload = serde_json::json!({
        "projectPath": canonical_str,
        "source": "application-restart",
    })
    .to_string();
    let req = format!(
        "POST /restart-deferred HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    stream.flush().expect("flush request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, body_text) = raw.split_once("\r\n\r\n").expect("http response split");
    let status: u16 = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("parse status");
    let body: serde_json::Value = serde_json::from_str(body_text).expect("parse body");
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["accepted"], true);
    assert_eq!(body["waitsForQuiescence"], false);
    assert_eq!(body["observesEngine"], true);
    assert_eq!(body["maxWaitS"], 0.0);

    // Must take exactly one observation against the engine before restarting.
    let turns = probe_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("zero-budget deferred restart must still probe engine once");
    assert_eq!(turns, 3);

    let settle_deadline = Instant::now() + Duration::from_secs(10);
    let last_restart = loop {
        let snap = manager.state_snapshot();
        if let Some(record) = snap.get("lastRestart") {
            if record.get("outcome").and_then(serde_json::Value::as_str) == Some("refused") {
                break record.clone();
            }
        }
        assert!(
            Instant::now() < settle_deadline,
            "zero-budget deferred restart did not proceed to manager.restart: {snap:?}"
        );
        std::thread::yield_now();
    };
    assert_eq!(last_restart["source"], "application-restart");
    assert_eq!(
        probe_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty),
        "zero-budget deferred restart must take exactly one observation, not poll repeatedly"
    );

    server.request_shutdown();
    serve_thread.join().expect("server thread exits cleanly");
    engine_stop.store(true, Ordering::SeqCst);
    drop(std::net::TcpStream::connect(("127.0.0.1", engine_port)));
    std::fs::remove_dir_all(&scratch).expect("remove scratch dir");
}
