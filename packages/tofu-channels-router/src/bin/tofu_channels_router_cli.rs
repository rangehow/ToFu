//! Pure-Rust `tofu-channels-router-cli` single-shot CLI and persistent JSON-lines RPC daemon.
//! Zero `libpython` dependency.
#![forbid(unsafe_code)]

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::ExitCode;

use serde_json::{Map, Value};
use tofu_channels_router::{RpcEngine, RpcError};

const USAGE: &str = "\
tofu-channels-router-cli — pure-Rust channels & router domain engine CLI & JSON-lines RPC daemon

USAGE:
  tofu-channels-router-cli <OPERATION> [--json <PAYLOAD>]
  tofu-channels-router-cli jsonl
  tofu-channels-router-cli --version | --help

OPERATIONS:
  ping                      Health/version probe
  channels.*                Channel models, policy, protocol codec/contract, outbox state machine, quotes, delivery, assistant, attachments, autoreply, tools, ingress, service, store, GitHub/WeCom/QQ/WeChat normalizers
  router.*                  Router digest messages & assembly, portfolio ranking/view/capacity/registry, relay, forwarding, owner settings & delegation, watchdog snapshot/signals/review/quota/patrol/tools, proactive questions/held, projects/lifecycle/repair/instructions/broadcast, office facts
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
        println!("tofu-channels-router-cli {}", env!("CARGO_PKG_VERSION"));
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
