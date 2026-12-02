//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-orchestration`
//! (zero CPython / `libpython` linkage).

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};

use tofu_orchestration::rpc::{RpcEngine, RpcError};

const USAGE: &str = "\
tofu-orchestration-cli — pure-Rust orchestration domain engine CLI & JSON-lines RPC daemon

USAGE:
  tofu-orchestration-cli <OPERATION> [--json <PAYLOAD>]
  tofu-orchestration-cli jsonl

OPERATIONS:
  ping                      Health/version probe
  validate                  Shorthand for validate.definition (JSON definition on stdin/--json)
  inspect                   Shorthand for validate.inspect_definition
  plan                      Shorthand for graph.compile_plan
  layout                    Shorthand for graph.layout
  specs.*                   Role/control FieldSpecs, defaults, runtime params, builtins, composer
  io.*                      Typed-I/O contracts, validation, change manifests, dataflow
  graph.*                   GraphNavigator queries, canvas layout, subflow expansion, plan compiler
  validate.*                Whole-definition validation, inspection, role brief & phase projection
  contracts.*               OpenAPI/JSON Schema projections, CAS preconditions, HTTP/browser checks
  events.*                  Runtime event registry, human-gate events, header state, trace capture
  lifecycle.*               Terminal outcomes, mutation contracts/responses, run lifecycle policy
  adoption.*                Runtime orchestration adoption evidence & summary gate
  chat.*                    Chat-flow wire projections, tool rounds, modified files, extractors
  usage.*                   Flow child usage & cost accounting projection and ledger summary
  runtime.*                 Tool usage, runner normalization, transcript, progress, feedback, branch
  journal.*                 Canonical SHA-256 fingerprinting, tuple identity, locator validation
  jsonl                     Persistent JSON-lines RPC daemon: reads {\"op\":\"...\",\"payload\":{...}}
";

fn normalize_cli_op(op: &str) -> &str {
    match op {
        "validate" => "validate.definition",
        "inspect" => "validate.inspect_definition",
        "plan" => "graph.compile_plan",
        "layout" => "graph.layout",
        other => other,
    }
}

fn run_single(raw_op: &str, inline_json: Option<&str>) -> Result<(), RpcError> {
    let op = normalize_cli_op(raw_op);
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

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-orchestration-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
    } else {
        let mut inline: Option<&str> = None;
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--json" && i + 1 < args.len() {
                inline = Some(args[i + 1].as_str());
                i += 2;
            } else {
                eprintln!("unknown argument: {}", args[i]);
                process::exit(2);
            }
        }
        run_single(op, inline)
    };

    if let Err(err) = res {
        let out = json!({
            "ok": false,
            "error_kind": err.kind,
            "error": err.message,
            "field": err.field,
        });
        eprintln!("{out}");
        process::exit(1);
    }
}
