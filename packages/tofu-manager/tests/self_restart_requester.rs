//! A restart requested from inside one of the serving engine's own command
//! sessions (the 2026-12-20 `ship` incident) must not deadlock on its own
//! attempt, while real in-flight work keeps its protection.
//!
//! The manager asks the engine's resident control surface (`health` with the
//! optional `requesterPid` parameter) to resolve the requester against its
//! tracked command sessions. The engine excludes the requester's own active
//! attempt from `activeTurns` and names the session/attempt/background command
//! in `restartRequester`; the manager records that exclusion and still holds
//! the restart for every other live attempt.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;
use tofu_manager::engine_control::{CONTROL_FORMAT, EXECUTION_SERVICE_FORMAT};
use tofu_manager::http::{await_restart_quiescence, FrontDoorProof, RestartProbe, Server};
use tofu_manager::json::Object;
use tofu_manager::procfs;

fn front_door(in_flight: u64) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        let body = serde_json::json!({"in_flight": in_flight}).to_string();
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

/// The engine control surface: `activeTurns` is the unfiltered count for a
/// plain health read and the requester-excluded count when the request carries
/// `requesterPid`, exactly as `control_server.rs` answers.
fn engine_control(unfiltered: u64, requester_excluded: u64) -> u16 {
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
            let requester = request["params"].get("requesterPid").is_some();
            let mut result = serde_json::json!({
                "ok": true,
                "activeTurns": if requester { requester_excluded } else { unfiltered },
                "activeConnections": 1,
            });
            if requester {
                result["restartRequester"] = serde_json::json!({
                    "pid": 4242u64,
                    "sessionId": 4243u64,
                    "taskId": "conversation-attempt:attempt-ship",
                    "attemptId": "attempt-ship",
                    "backgroundCommandId": "bg_ship",
                    "activeAttempt": true,
                });
            }
            let reply = serde_json::json!({
                "format": CONTROL_FORMAT,
                "requestId": request["requestId"],
                "result": result,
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

fn engine_record(port: u16) -> Object {
    let pid = i64::from(std::process::id());
    let ticks = procfs::start_ticks(pid).expect("this test process has /proc start ticks");
    serde_json::json!({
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
    })
    .as_object()
    .expect("object")
    .clone()
}

/// When the only live attempt is the requester's own, the engine's excluded
/// count is zero and the gate releases on its first probe instead of holding
/// the full 120 s and force-settling the attempt that asked for the restart.
#[test]
fn a_requester_only_attempt_releases_the_gate_without_waiting_for_itself() {
    let front = front_door(1);
    let engine = engine_control(1, 0);
    let record = engine_record(engine);

    let RestartProbe::Observed(observation) =
        Server::observe_sources_with_requester(true, front, &record, Some(4242))
    else {
        panic!("the worker is serving");
    };
    assert!(observation.quiet, "{observation:?}");
    assert_eq!(observation.in_flight, Some(0), "{observation:?}");
    assert_eq!(observation.engine_in_flight, Some(0), "{observation:?}");
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Counted(1),
        "the front door still sees the raw count; the engine's resolved count decides"
    );
    let requester = observation
        .requester
        .as_ref()
        .expect("the engine resolved the requester");
    assert_eq!(requester.attempt_id.as_deref(), Some("attempt-ship"));
    assert_eq!(requester.background_command_id.as_deref(), Some("bg_ship"));
    assert!(requester.excluded_from_hold());

    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        120.0,
        Duration::from_millis(5),
        || Server::observe_sources_with_requester(true, front, &record, Some(4242)),
    );
    assert_eq!(decision.outcome, "quiet-now", "{decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(decision.waited_s < 1.0, "{decision:?}");
    let json = decision.to_json();
    assert_eq!(json["inFlightAtStart"], 0, "{json}");
    assert_eq!(json["requester"]["attemptId"], "attempt-ship", "{json}");
    assert_eq!(json["requester"]["activeAttempt"], true, "{json}");
    let line = decision.log_line();
    assert!(line.contains("requesterPid=4242"), "{line}");
    assert!(line.contains("requesterAttempt=attempt-ship"), "{line}");
    assert!(line.contains("requesterExcluded=true"), "{line}");
}

/// The requester's own attempt is excluded, but a real user attempt still
/// holds the gate and keeps the ordinary deadline/force-settle record.
#[test]
fn real_in_flight_work_still_holds_the_gate_while_the_requester_is_excluded() {
    let front = front_door(2);
    let engine = engine_control(2, 1);
    let record = engine_record(engine);

    let RestartProbe::Observed(observation) =
        Server::observe_sources_with_requester(true, front, &record, Some(4242))
    else {
        panic!("the worker is serving");
    };
    assert!(!observation.quiet, "{observation:?}");
    assert_eq!(observation.in_flight, Some(1), "{observation:?}");
    assert!(observation
        .requester
        .as_ref()
        .is_some_and(|requester| requester.active_attempt));

    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.05,
        Duration::from_millis(5),
        || Server::observe_sources_with_requester(true, front, &record, Some(4242)),
    );
    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert_eq!(decision.in_flight_at_start, Some(1), "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(1), "{decision:?}");
    assert_eq!(decision.settlement(), "live_attempts_force_settled");
    assert_eq!(
        decision.proceed_reason(),
        "deadline-live-attempts-force-settled"
    );
    assert!(
        decision.probes > 1,
        "the gate polled for the remaining real work: {decision:?}"
    );
    assert_eq!(
        decision
            .requester
            .as_ref()
            .and_then(|r| r.attempt_id.as_deref()),
        Some("attempt-ship")
    );
}

/// Without a `requesterPid` (an operator shell or unrelated client), the
/// observation is the raw count and names no requester.
#[test]
fn a_plain_restart_observation_keeps_the_unfiltered_count() {
    let front = front_door(2);
    let engine = engine_control(2, 1);
    let record = engine_record(engine);
    let RestartProbe::Observed(observation) = Server::observe_sources(true, front, &record) else {
        panic!("the worker is serving");
    };
    assert_eq!(observation.in_flight, Some(2), "{observation:?}");
    assert!(observation.requester.is_none(), "{observation:?}");
    assert_eq!(observation.engine_in_flight, Some(2), "{observation:?}");
    assert_eq!(
        observation.front_door,
        FrontDoorProof::Counted(2),
        "{observation:?}"
    );
}
