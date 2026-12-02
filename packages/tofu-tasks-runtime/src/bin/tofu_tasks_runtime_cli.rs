//! Pure-Rust `tofu-tasks-runtime-cli` single-shot CLI and persistent JSON-lines RPC daemon.
//! Zero `libpython` dependency.

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::ExitCode;

use serde_json::{Map, Value};
use tofu_tasks_runtime::{RpcEngine, RpcError};

const USAGE: &str = "\
tofu-tasks-runtime-cli — pure-Rust tasks runtime domain engine CLI & JSON-lines RPC daemon

USAGE:
  tofu-tasks-runtime-cli <OPERATION> [--json <PAYLOAD>]
  tofu-tasks-runtime-cli jsonl
  tofu-tasks-runtime-cli --version | --help

OPERATIONS:
  ping                      Health/version probe
  cache.*                   Prompt-cache policy, hashing, wire comparison, health, report, ROI, detection
  context.*                 Context composer registry, rendering, clock, policy prefix, snapshot compaction, checklist, allowance, task state, inspection
  dispatch.*                Tool dispatch approval metadata & receipts, argument parsing/repair, flags, unchanged projection, labels, ordering, prefetch, pipeline policy
  orchestrator.*            Tool loop breaker, resume state validation, programmatic tool calling, finalize/assembly/metadata/continuation/sanitization/receipt/timeout/abort policy
  jsonl                     Persistent JSON-lines RPC daemon: reads {\"op\":\"...\",\"payload\":{...}}
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), RpcError> {
    let raw = match inline_json {
        Some(s) => s.to_string(),
        None if op == "ping" || io::stdin().is_terminal() => String::new(),
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| RpcError::runtime(format!("failed to read stdin: {e}")))?;
            buf
        }
    };
    let trimmed = raw.trim();
    let payload = if trimmed.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str::<Value>(trimmed)
            .map_err(|e| RpcError::value(format!("invalid JSON payload: {e}")))?
    };
    let mut engine = RpcEngine::new();
    let result = engine.dispatch(op, &payload)?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{result}")
        .map_err(|e| RpcError::runtime(format!("failed to write stdout: {e}")))?;
    Ok(())
}

fn run_jsonl() -> Result<(), RpcError> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut engine = RpcEngine::new();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| RpcError::runtime(format!("stdin read error: {e}")))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Err(err) => {
                RpcError::value(format!("invalid JSON request: {err}")).to_response_json(None)
            }
            Ok(req) => {
                let id = req.get("id");
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                let default_payload = Value::Object(Map::new());
                let payload = req.get("payload").unwrap_or(&default_payload);
                match engine.dispatch(op, payload) {
                    Ok(res) => {
                        let mut obj = Map::new();
                        obj.insert("ok".into(), Value::Bool(true));
                        obj.insert("result".into(), res);
                        if let Some(id_val) = id {
                            obj.insert("id".into(), id_val.clone());
                        }
                        Value::Object(obj)
                    }
                    Err(err) => err.to_response_json(id),
                }
            }
        };
        writeln!(stdout, "{response}")
            .map_err(|e| RpcError::runtime(format!("stdout write error: {e}")))?;
        stdout
            .flush()
            .map_err(|e| RpcError::runtime(format!("stdout flush error: {e}")))?;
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
        println!("tofu-tasks-runtime-cli {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
    } else {
        let mut inline: Option<&str> = None;
        let mut idx = 1;
        while idx < args.len() {
            if args[idx] == "--json" && idx + 1 < args.len() {
                inline = Some(args[idx + 1].as_str());
                idx += 2;
            } else {
                idx += 1;
            }
        }
        run_single(op, inline)
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "{}: {}", err.error_type, err.message);
            ExitCode::FAILURE
        }
    }
}
