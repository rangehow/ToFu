//! Standalone pure-Rust CLI and persistent JSON-lines RPC daemon for
//! `tofu-scheduler` (zero CPython / `libpython` linkage when built with
//! `--no-default-features`).

use std::env;
use std::io::{self, BufRead, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_scheduler::contract::RpcError;
use tofu_scheduler::rpc::dispatch_op;

const USAGE: &str = "\
tofu-scheduler-cli — pure-Rust scheduler engine (zero libpython)

USAGE:
  tofu-scheduler-cli <OPERATION> [--json <PAYLOAD>]
  tofu-scheduler-cli jsonl

OPERATIONS:
  ping                              Health probe
  contract.snapshot                 Canonical scheduler contract constants
  cron.*                            validate, parse_field, matches, next_run, describe
  calendar.*                        validate, next_after, latest_between, due_slot
  authority.*                       row_scope, read_grant, encode_grant, owner_paused, attribution, creator_fields, project_grant, require_control, ...
  wake.* / watchdog.* / digest.*    Notices, subjects, command IDs, premises, outcomes, selectors
  proactive.*                       reconcile, condition_kind, predicates, fencing, prompts, status reports, auto-disable
  config.* / dispatch.*             Continuation policy, task config assembly, turn dispatch preparation
  manager.*                         Schedule validation, CRUD preparation, due-task batch evaluation, result formatters, built-ins
  tool_defs.*                       Canonical tool schemas and role/headless surface projections
  executor.*                        Owner/role tool validation and response rendering
  timer.*                           Timer creation, poll planning/prompts, continuation handling, formatting
  jsonl                             Persistent streaming JSON-lines RPC daemon
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), RpcError> {
    let raw = match inline_json {
        Some(s) => s.to_owned(),
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| RpcError::runtime(format!("failed to read stdin: {e}")))?;
            buf
        }
    };
    let trimmed = raw.trim();
    let payload: Value = if trimmed.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(trimmed)
            .map_err(|e| RpcError::json_decode(format!("invalid JSON payload: {e}")))?
    };
    let result = dispatch_op(op, &payload)?;
    let mut stdout = io::stdout().lock();
    let encoded = serde_json::to_string(&result)
        .map_err(|e| RpcError::runtime(format!("failed to encode output: {e}")))?;
    writeln!(stdout, "{encoded}")
        .map_err(|e| RpcError::runtime(format!("failed to write stdout: {e}")))?;
    Ok(())
}

fn run_jsonl() -> Result<(), RpcError> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| RpcError::runtime(format!("stdin read error: {e}")))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response: Value = match serde_json::from_str::<Value>(trimmed) {
            Err(err) => {
                RpcError::json_decode(format!("invalid JSON request: {err}")).to_error_json(None)
            }
            Ok(req) => {
                let id = req.get("id");
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                let default_payload = Value::Object(Map::new());
                let payload = req.get("payload").unwrap_or(&default_payload);
                match dispatch_op(op, payload) {
                    Ok(res) => {
                        let mut fields = Map::new();
                        fields.insert("ok".into(), Value::Bool(true));
                        fields.insert("result".into(), res);
                        if let Some(id_val) = id {
                            fields.insert("id".into(), id_val.clone());
                        }
                        Value::Object(fields)
                    }
                    Err(err) => err.to_error_json(id),
                }
            }
        };
        let encoded = serde_json::to_string(&response)
            .map_err(|e| RpcError::runtime(format!("stdout encode error: {e}")))?;
        writeln!(stdout, "{encoded}")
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
        println!("tofu-scheduler-cli {}", env!("CARGO_PKG_VERSION"));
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
                eprintln!(
                    "{}",
                    json!({"ok": false, "error": format!("unknown argument: {}", args[i]), "error_type": "ValueError"})
                );
                process::exit(2);
            }
        }
        run_single(op, inline)
    };

    if let Err(err) = res {
        eprintln!("{}", err.to_error_json(None));
        process::exit(1);
    }
}
