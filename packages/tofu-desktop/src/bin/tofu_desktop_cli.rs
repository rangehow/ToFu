//! Pure-Rust `tofu-desktop-cli` single-shot CLI and persistent JSON-lines RPC daemon.
//! Zero `libpython` dependency.
#![forbid(unsafe_code)]

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::ExitCode;

use serde_json::{Map, Value};
use tofu_desktop::{DesktopError, RpcEngine};

const USAGE: &str = "\
tofu-desktop-cli — pure-Rust desktop bridge state authority CLI & JSON-lines RPC daemon

USAGE:
  tofu-desktop-cli <OPERATION> [--json <PAYLOAD>]
  tofu-desktop-cli jsonl
  tofu-desktop-cli --version | --help

OPERATIONS:
  ping                                      Health/version probe
  desktop.config                            Contract-derived protocol/window/TTL/batch values
  desktop.state.reset                       Clear every stateful bridge map
  desktop.state.clear_agents                Clear the in-memory device registry
  desktop.time.last_poll                    Last agent poll timestamp
  desktop.time.record_poll                  Record a poll timestamp
  desktop.time.connected                    Whether the last poll is inside the liveness window
  desktop.agent.*                           Register/get/list/online/devices, manifest resync,
                                            liveness sweep and restart settlement
  desktop.command.*                         Enqueue/attach/detach/retire/get, pending batch,
                                            consume/release, results, stream frames, addressing
  desktop.stream.*                          Raw frame read, snapshot, reassembly, stale sweep
  desktop.credential.disconnect             Revoke one bridge credential and settle its devices
  desktop.device.*                          Summary/listing/matching/target resolution/refusal
  desktop.result.format                     Render one desktop tool result for the model
  desktop.system.facts                      Validate/project agent system facts
  desktop.protocol_features.sanitize        Normalize negotiated protocol feature counters
  desktop.validate.timeout                  Validate a wait timeout
  desktop.validate.stream_limits            Validate bounded transfer limits
  jsonl                                     Persistent JSON-lines RPC daemon: reads {\"op\":\"...\",\"payload\":{...}}
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), DesktopError> {
    let raw = match inline_json {
        Some(value) => value.to_string(),
        None if op == "ping" || io::stdin().is_terminal() => String::new(),
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|error| DesktopError::runtime(format!("failed to read stdin: {error}")))?;
            buf
        }
    };
    let trimmed = raw.trim();
    let payload = if trimmed.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str::<Value>(trimmed)
            .map_err(|error| DesktopError::value(format!("invalid JSON payload: {error}")))?
    };
    let mut engine = RpcEngine::new();
    let result = engine.dispatch(op, &payload)?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{result}")
        .map_err(|error| DesktopError::runtime(format!("failed to write stdout: {error}")))?;
    Ok(())
}

fn run_jsonl() -> Result<(), DesktopError> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut engine = RpcEngine::new();
    for line_result in stdin.lock().lines() {
        let line = line_result
            .map_err(|error| DesktopError::runtime(format!("stdin read error: {error}")))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Err(error) => {
                DesktopError::value(format!("invalid JSON request: {error}")).to_response_json(None)
            }
            Ok(request) => {
                let id = request.get("id");
                let op = request.get("op").and_then(Value::as_str).unwrap_or("");
                let default_payload = Value::Object(Map::new());
                let payload = request.get("payload").unwrap_or(&default_payload);
                match engine.dispatch(op, payload) {
                    Ok(result) => {
                        let mut obj = Map::new();
                        obj.insert("ok".into(), Value::Bool(true));
                        obj.insert("result".into(), result);
                        if let Some(id_value) = id {
                            obj.insert("id".into(), id_value.clone());
                        }
                        Value::Object(obj)
                    }
                    Err(error) => error.to_response_json(id),
                }
            }
        };
        writeln!(stdout, "{response}")
            .map_err(|error| DesktopError::runtime(format!("stdout write error: {error}")))?;
        stdout
            .flush()
            .map_err(|error| DesktopError::runtime(format!("stdout flush error: {error}")))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version" | "version") {
        println!("tofu-desktop-cli {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let op = args[0].as_str();
    let result = if op == "jsonl" {
        run_jsonl()
    } else {
        let mut inline: Option<&str> = None;
        let mut index = 1;
        while index < args.len() {
            if args[index] == "--json" && index + 1 < args.len() {
                inline = Some(args[index + 1].as_str());
                index += 2;
            } else {
                index += 1;
            }
        }
        run_single(op, inline)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "{}: {}", error.error_type, error.message);
            ExitCode::FAILURE
        }
    }
}
