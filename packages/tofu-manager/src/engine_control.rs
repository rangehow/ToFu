//! The engine's own live attempt count, read from the engine.
//!
//! The restart hold gate ([`crate::http`]) must know what the *engine* still
//! runs. Its historic source was the front door's `GET /health/quiescence`,
//! which is structurally blind: the front host answers a constant
//! `quiet`/`inFlight` pair and never sees the engine's registry, so a supervisor
//! that stopped the worker on that answer released the restart after one poll
//! while the engine still held eight attempts (manager journal 16:13:
//! `outcome=quiet-now inFlightAtStart=0 inFlightAtRelease=0 waitedS=0.1` next to
//! the engine's `runningAtStart=8`).
//!
//! This module asks the process that actually owns the attempts. It reads the
//! `tofu.execution-service/v1` record the engine publishes with `--state-file`
//! (the manager already reads it as `ResidentService::record`) and issues one
//! resident control request using the existing `command_control_v1` `health`
//! method, whose `activeTurns` is the registry's live attempt count.
//!
//! It is not a new protocol, a new endpoint or a new file: the record fields,
//! the envelope, the `u32` big-endian frame and the loopback-only rule are the
//! ones `tofu_core_rs` already declares in `contracts/command_control_v1.json`,
//! `engine/resident/control_client.rs` (`CommandControlClient`) and
//! `engine/resident/control_server.rs` (`validate_request`). The supervisor
//! links this narrow reader instead of the engine crate on purpose: the manager
//! is the binary that supervises and restarts the engine, so it must not carry
//! it.
//!
//! Every failure is `None` — an unobservable engine is never "quiet".

use crate::json::{Object, ObjectExt};
use crate::procfs;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `format` of the record the engine publishes with `--state-file`.
pub const EXECUTION_SERVICE_FORMAT: &str = "tofu.execution-service/v1";
/// `format` of the resident control envelope (`contracts/command_control_v1.json`).
pub const CONTROL_FORMAT: &str = "tofu.execution-command-control/v1";
/// The resident control method this reader may use (owner-scoped, empty params).
const HEALTH_METHOD: &str = "health";
/// `acknowledgementMilliseconds` of the control contract.
const ACKNOWLEDGEMENT_MS: u64 = 2_000;
/// `requestFields` of the control contract, in contract order.
const REQUEST_FIELDS: [&str; 9] = [
    "format",
    "serviceId",
    "token",
    "requestId",
    "ownerId",
    "method",
    "taskId",
    "params",
    "deadlineUnixMs",
];
/// `responseFields` of the control contract, in contract order.
const RESPONSE_FIELDS: [&str; 4] = ["format", "requestId", "result", "error"];
/// Largest control frame this reader accepts (the contract's private ceiling).
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Wall clock one probe may take: one loopback round trip, never a hold of its
/// own. The hold itself is bounded by the gate.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(2_000);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The request owner. It only scopes owner data: `activeTurns` is the process's
/// whole registry, so this value never changes the count. It mirrors the
/// `TOFUDB_OWNER_ID` the manager already derives for the storage plan (default
/// `1`) instead of inventing a second identity.
fn request_owner_id() -> u64 {
    std::env::var("TOFUDB_OWNER_ID")
        .ok()
        .map(|raw| raw.trim().to_owned())
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|owner| *owner > 0)
        .unwrap_or(1)
}

/// What the engine's published record says about its own lifecycle.
///
/// This is the record's *own* word, not a count: a record in a pre-serving state
/// is proof that this engine incarnation has published zero attempts, which is
/// exactly the fact a restart gate needs to know before it holds for attempts
/// that cannot exist yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineRecordState {
    /// `state == "ready"`: the engine published a control endpoint and is
    /// serving attempts.
    Serving,
    /// `state == "starting"`: the manager published the record at spawn, before
    /// the engine binds its port (`packages/tofu-manager/src/resident.rs`).
    Starting,
    /// `state == "booting"`: a second spelling of the same pre-serving fact.
    Booting,
}

impl EngineRecordState {
    /// The state this record names, when the record describes the incarnation
    /// that is still alive and names a state the gate can act on.
    ///
    /// `None` is "the record says nothing this gate may act on": absent, another
    /// format, a dead incarnation (`pid`/`processStartTime` disagree with
    /// `/proc`), or a state outside this enum (`draining`, `stopped`, `failed`).
    /// None of those is evidence that zero attempts were published, so the caller
    /// keeps its other sources instead of shortening a hold on a guess.
    pub fn from_record(record: &Object) -> Option<Self> {
        live_incarnation(record)?;
        match record.str_of("state") {
            "ready" => Some(Self::Serving),
            "starting" => Some(Self::Starting),
            "booting" => Some(Self::Booting),
            _ => None,
        }
    }

    /// The record's literal `state` string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serving => "ready",
            Self::Starting => "starting",
            Self::Booting => "booting",
        }
    }

    /// This incarnation has not begun serving: it has published no attempt, so a
    /// restart has nothing to discard and nothing to settle.
    pub fn not_serving_yet(self) -> bool {
        matches!(self, Self::Starting | Self::Booting)
    }
}

/// The `pid` of the engine incarnation a record describes, proven alive: the same
/// `pid` + `processStartTime` pair the engine's own client verifies (a recycled
/// pid must not answer for a dead engine).
fn live_incarnation(record: &Object) -> Option<i64> {
    if record.str_of("format") != EXECUTION_SERVICE_FORMAT {
        return None;
    }
    let pid = record
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| i64::try_from(pid).ok())
        .filter(|pid| *pid > 0)?;
    let published = record
        .get("processStartTime")
        .and_then(Value::as_u64)
        .and_then(|ticks| i64::try_from(ticks).ok())
        .filter(|ticks| *ticks > 0)?;
    if procfs::start_ticks(pid) != Some(published) {
        return None;
    }
    Some(pid)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    service_id: String,
    token: String,
    host: String,
    port: u16,
}

impl Endpoint {
    /// The endpoint the *current* incarnation published, exactly as
    /// `ControlEndpoint::probe_current_service_state` reads it.
    fn from_record(record: &Object) -> Option<Self> {
        // Not ready (booting, draining, stopped, failed) is not an observation of
        // live work: the caller keeps whatever other source it has. The
        // pre-serving states are reported instead by
        // [`EngineRecordState::from_record`], which says *which* state it is.
        if EngineRecordState::from_record(record) != Some(EngineRecordState::Serving) {
            return None;
        }
        let service_id = record.str_of("serviceId");
        if service_id.is_empty() {
            return None;
        }
        let control = record.obj_of("commandControl");
        let format = control.str_of("format");
        if !(format == CONTROL_FORMAT || control.str_of("protocol") == CONTROL_FORMAT) {
            return None;
        }
        let token = control.str_of("token");
        let host = control.str_of("host");
        let port = control
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)?;
        // The control server is loopback-only; a remote host is a forged record.
        if token.is_empty() || host != "127.0.0.1" {
            return None;
        }
        if control.str_of("serviceId") != service_id {
            return None;
        }
        // The record already proved it describes a live incarnation (the `pid` +
        // `processStartTime` pair, above).
        Some(Self {
            service_id: service_id.to_owned(),
            token: token.to_owned(),
            host: host.to_owned(),
            port,
        })
    }

    /// One `command_control_v1` round trip: one loopback connection, one
    /// length-prefixed JSON request, one length-prefixed JSON reply, no retry.
    fn call_health(&self, timeout: Duration, requester_pid: Option<u32>) -> Option<Value> {
        let address: SocketAddr = format!("{}:{}", self.host, self.port).parse().ok()?;
        if !address.ip().is_loopback() {
            return None;
        }
        let mut stream = TcpStream::connect_timeout(&address, timeout).ok()?;
        stream.set_read_timeout(Some(timeout)).ok()?;
        stream.set_write_timeout(Some(timeout)).ok()?;
        let request_id = format!(
            "tofu-manager-health-{}-{}",
            std::process::id(),
            now_unix_ms()
        );
        let params = match requester_pid {
            Some(pid) => json!({"requesterPid": pid}),
            None => json!({}),
        };
        let payload = json!({
            "format": CONTROL_FORMAT,
            "serviceId": self.service_id,
            "token": self.token,
            "requestId": request_id,
            "ownerId": request_owner_id(),
            "method": HEALTH_METHOD,
            "taskId": "",
            "params": params,
            "deadlineUnixMs": now_unix_ms().saturating_add(ACKNOWLEDGEMENT_MS),
        });
        // Pin the envelope to the contract: the engine's `validate_request`
        // refuses a request with a missing or extra field, so a drifted reader
        // fails here instead of sending a frame the resident must reject.
        if payload.as_object().map(serde_json::Map::len) != Some(REQUEST_FIELDS.len())
            || !REQUEST_FIELDS
                .iter()
                .all(|field| payload.get(*field).is_some())
        {
            return None;
        }
        let encoded = payload.to_string();
        let len = u32::try_from(encoded.len()).ok()?;
        let mut request = Vec::with_capacity(4 + encoded.len());
        request.extend_from_slice(&len.to_be_bytes());
        request.extend_from_slice(encoded.as_bytes());
        stream.write_all(&request).ok()?;
        stream.flush().ok()?;

        let mut header = [0u8; 4];
        stream.read_exact(&mut header).ok()?;
        let len = usize::try_from(u32::from_be_bytes(header)).ok()?;
        if len == 0 || len > MAX_FRAME_BYTES {
            return None;
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).ok()?;
        let reply: Value = serde_json::from_slice(&body).ok()?;
        let obj = reply.as_object()?;
        if obj.len() != RESPONSE_FIELDS.len()
            || !RESPONSE_FIELDS.iter().all(|key| obj.contains_key(*key))
            || obj.get("format").and_then(Value::as_str) != Some(CONTROL_FORMAT)
            || obj.get("requestId").and_then(Value::as_str) != Some(request_id.as_str())
            || obj.get("error").and_then(Value::as_str).is_some()
        {
            return None;
        }
        obj.get("result").cloned()
    }
}

/// What the engine reported in flight for one restart-gate observation.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineLiveAttempts {
    /// Attempts in flight, excluding the requester's own active attempt when
    /// the engine resolved `requester_pid` against a tracked command session.
    pub active_turns: usize,
    /// The engine's `restartRequester` record when `requester_pid` matched a
    /// tracked command session/attempt/background command.
    pub requester: Option<Value>,
}

/// Attempts the engine reports in flight right now, or `None` when the engine
/// cannot be observed (no record, not ready, stale incarnation, connection or
/// framing failure, no `activeTurns`).
///
/// `record` is the engine's published `tofu.execution-service/v1` record
/// (`ResidentService::record`), so the caller decides which incarnation it asks.
pub fn live_attempts(record: &Object, timeout: Duration) -> Option<usize> {
    live_attempts_observation(record, timeout, None).map(|observed| observed.active_turns)
}

/// [`live_attempts`] with the restart requester's pid, so the engine can
/// resolve and exclude the requester's own active attempt from the hold count
/// and report the excluded session/attempt. An older engine that refuses the
/// optional `requesterPid` parameter falls back to the plain read (fail closed:
/// the count is then unfiltered and the requester stays unverified).
pub fn live_attempts_observation(
    record: &Object,
    timeout: Duration,
    requester_pid: Option<u32>,
) -> Option<EngineLiveAttempts> {
    let endpoint = Endpoint::from_record(record)?;
    let result = match requester_pid {
        Some(pid) => match endpoint.call_health(timeout, Some(pid)) {
            Some(result) => result,
            None => endpoint.call_health(timeout, None)?,
        },
        None => endpoint.call_health(timeout, None)?,
    };
    let turns = result.get("activeTurns").and_then(Value::as_u64)?;
    Some(EngineLiveAttempts {
        active_turns: usize::try_from(turns).unwrap_or(usize::MAX),
        requester: result
            .get("restartRequester")
            .filter(|value| value.is_object())
            .cloned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn own_identity() -> (u64, u64) {
        let pid = i64::from(std::process::id());
        let ticks = procfs::start_ticks(pid).expect("this test process has /proc start ticks");
        (u64::try_from(pid).unwrap(), u64::try_from(ticks).unwrap())
    }

    /// A record shaped exactly as `tofu-engine serve` publishes `--state-file`.
    fn record(pid: u64, ticks: u64, port: u16, state: &str) -> Object {
        json!({
            "format": EXECUTION_SERVICE_FORMAT,
            "state": state,
            "serviceId": "svc-test",
            "pid": pid,
            "processStartTime": ticks,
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

    /// One-connection stand-in for the resident control server: it validates the
    /// exact contract envelope the engine's `validate_request` requires and
    /// answers the `health` result with `active_turns` live attempts.
    fn fake_control_server(active_turns: u64) -> (u16, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut header = [0u8; 4];
            if stream.read_exact(&mut header).is_err() {
                return;
            }
            let len = u32::from_be_bytes(header) as usize;
            let mut body = vec![0u8; len];
            if stream.read_exact(&mut body).is_err() {
                return;
            }
            let Ok(request) = serde_json::from_slice::<Value>(&body) else {
                return;
            };
            let reply = json!({
                "format": CONTROL_FORMAT,
                "requestId": request["requestId"],
                "result": {
                    "ok": true,
                    "activeTurns": active_turns,
                    "activeConnections": 1,
                },
                "error": Value::Null,
            });
            let encoded = reply.to_string();
            let mut frame = Vec::new();
            frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
            frame.extend_from_slice(encoded.as_bytes());
            let _ = stream.write_all(&frame);
            let _ = tx.send(request);
        });
        (port, rx)
    }

    /// The gate's source of truth is the engine, and it is read over the existing
    /// `command_control_v1` `health` method: the request carries every contract
    /// field, and the reply's `activeTurns` is what the manager sees.
    #[test]
    fn live_attempts_read_the_engine_health_control_method() {
        let (port, requests) = fake_control_server(8);
        let (pid, ticks) = own_identity();
        let attempts = live_attempts(&record(pid, ticks, port, "ready"), PROBE_TIMEOUT);
        assert_eq!(
            attempts,
            Some(8),
            "the engine's own count must reach the supervisor, not a front-door constant"
        );

        let request = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("one request");
        assert_eq!(request["format"], json!(CONTROL_FORMAT));
        assert_eq!(request["serviceId"], json!("svc-test"));
        assert_eq!(request["token"], json!("bearer-token"));
        assert_eq!(request["method"], json!(HEALTH_METHOD));
        // An owner method: empty `taskId`, empty `params`.
        assert_eq!(request["taskId"], json!(""));
        assert_eq!(request["params"], json!({}));
        assert!(request["ownerId"].as_u64().is_some_and(|owner| owner > 0));
        assert!(request["deadlineUnixMs"].as_u64().is_some_and(|at| at > 0));
        for field in REQUEST_FIELDS {
            assert!(
                request.get(field).is_some(),
                "missing contract field {field}"
            );
        }
        assert_eq!(
            request.as_object().expect("object").len(),
            REQUEST_FIELDS.len(),
            "the engine refuses an envelope with extra fields"
        );
    }

    /// Unobservable is never "quiet": a record for another incarnation, a record
    /// that is not ready, and a dead endpoint all answer `None`, so the gate
    /// falls back instead of releasing on a guessed zero.
    #[test]
    fn an_unobservable_engine_answers_none_rather_than_zero() {
        let (pid, ticks) = own_identity();
        assert_eq!(
            live_attempts(&record(pid, ticks, 1, "draining"), PROBE_TIMEOUT),
            None,
            "a draining record is not an observation of live work"
        );
        assert_eq!(
            live_attempts(&record(pid, ticks + 1, 1, "ready"), PROBE_TIMEOUT),
            None,
            "a record whose process start ticks disagree is a stale incarnation"
        );
        // Nothing listens on port 1: the probe fails closed, it never waits out
        // the gate's budget and never claims quiet.
        assert_eq!(
            live_attempts(&record(pid, ticks, 1, "ready"), Duration::from_millis(200)),
            None
        );
        assert_eq!(live_attempts(&Object::new(), PROBE_TIMEOUT), None);
    }

    /// The record's own lifecycle word, and the pre-serving states that prove an
    /// incarnation has published zero attempts. A stale record (a `pid` /
    /// `processStartTime` pair that no longer matches `/proc`) proves nothing and
    /// says nothing.
    #[test]
    fn the_record_state_names_a_booting_engine_as_not_serving_yet() {
        let (pid, ticks) = own_identity();
        assert_eq!(
            EngineRecordState::from_record(&record(pid, ticks, 1, "starting")),
            Some(EngineRecordState::Starting),
            "the manager publishes `starting` before the engine binds (resident.rs), \
             so this record is proof the incarnation has published no attempt"
        );
        assert_eq!(
            EngineRecordState::from_record(&record(pid, ticks, 1, "booting")),
            Some(EngineRecordState::Booting)
        );
        assert_eq!(
            EngineRecordState::from_record(&record(pid, ticks, 1, "ready")),
            Some(EngineRecordState::Serving)
        );
        assert!(EngineRecordState::Starting.not_serving_yet());
        assert!(EngineRecordState::Booting.not_serving_yet());
        assert!(!EngineRecordState::Serving.not_serving_yet());
        assert_eq!(EngineRecordState::Starting.as_str(), "starting");

        // A record that says nothing the gate may act on: settled states, a stale
        // incarnation, another format, no record at all.
        for settled in ["draining", "stopped", "failed"] {
            assert_eq!(
                EngineRecordState::from_record(&record(pid, ticks, 1, settled)),
                None,
                "{settled} is not evidence of a pre-serving incarnation"
            );
        }
        assert_eq!(
            EngineRecordState::from_record(&record(pid, ticks + 1, 1, "starting")),
            None,
            "a stale record describes no engine, so it is not evidence of anything"
        );
        assert_eq!(EngineRecordState::from_record(&Object::new()), None);
    }

    fn write_reply(stream: &mut TcpStream, request_id: Value, result: Value, error: Value) {
        let reply = json!({
            "format": CONTROL_FORMAT,
            "requestId": request_id,
            "result": result,
            "error": error,
        });
        let encoded = reply.to_string();
        let mut frame = Vec::new();
        frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
        frame.extend_from_slice(encoded.as_bytes());
        let _ = stream.write_all(&frame);
        let _ = stream.flush();
    }

    fn read_request(stream: &mut TcpStream) -> Option<Value> {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).ok()?;
        let len = u32::from_be_bytes(header) as usize;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    }

    /// The gate asks the engine to resolve the requester's own attempt: the
    /// request carries `requesterPid`, the engine answers the reduced
    /// `activeTurns` plus `restartRequester`, and the manager parses both.
    #[test]
    fn live_attempts_observation_asks_the_engine_to_exclude_the_requester() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let Some(request) = read_request(&mut stream) else {
                return;
            };
            write_reply(
                &mut stream,
                request["requestId"].clone(),
                json!({
                    "ok": true,
                    "activeTurns": 1,
                    "activeConnections": 1,
                    "restartRequester": {
                        "pid": 4242u64,
                        "sessionId": 4243u64,
                        "taskId": "task-ship",
                        "attemptId": "attempt-ship",
                        "backgroundCommandId": "bg_ship",
                        "activeAttempt": true,
                    },
                }),
                Value::Null,
            );
            let _ = tx.send(request);
        });
        let (pid, ticks) = own_identity();
        let observed = live_attempts_observation(
            &record(pid, ticks, port, "ready"),
            PROBE_TIMEOUT,
            Some(4242),
        )
        .expect("the engine answered");
        assert_eq!(observed.active_turns, 1);
        assert_eq!(
            observed
                .requester
                .as_ref()
                .and_then(|r| r["attemptId"].as_str()),
            Some("attempt-ship")
        );
        let request = rx.recv_timeout(Duration::from_secs(2)).expect("request");
        assert_eq!(request["params"], json!({"requesterPid": 4242u64}));
    }

    /// An older engine that refuses the optional `requesterPid` parameter is
    /// read with the plain health request: the count stays unfiltered and the
    /// requester stays unverified (fail closed), never guessed.
    #[test]
    fn a_health_request_refused_for_requester_pid_falls_back_to_the_plain_read() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                if request["params"].get("requesterPid").is_some() {
                    write_reply(
                        &mut stream,
                        request["requestId"].clone(),
                        Value::Null,
                        json!("control_refused"),
                    );
                } else {
                    write_reply(
                        &mut stream,
                        request["requestId"].clone(),
                        json!({"ok": true, "activeTurns": 2, "activeConnections": 1}),
                        Value::Null,
                    );
                }
            }
        });
        let (pid, ticks) = own_identity();
        let observed = live_attempts_observation(
            &record(pid, ticks, port, "ready"),
            PROBE_TIMEOUT,
            Some(4242),
        )
        .expect("fallback health answered");
        assert_eq!(observed.active_turns, 2);
        assert!(observed.requester.is_none());
    }
}
