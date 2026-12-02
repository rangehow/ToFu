//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-business-domains`
//! (zero CPython / `libpython` linkage).

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_business_domains::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-business-domains-cli — pure-Rust engine for pdf_parser, billing, goal_runs, tofu_agent, automations, conv_ref, and myday (zero libpython)

USAGE:
  tofu-business-domains-cli <OPERATION> [--json <PAYLOAD>]
  tofu-business-domains-cli call <OPERATION> [--json <PAYLOAD>]
  tofu-business-domains-cli jsonl

OPERATIONS:
  jsonl                              Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}} per line
  version                            Return crate version and protocol version
  ops                                Return all registered RPC operation names
  ping                               Health check returning daemon PID and crate version
  pdf_*                              PDF parser domain (layout, structure, math, postprocess, ocr, page_source, render, images, vlm, policy)
  bill_*                             Billing domain (cost, pricing, wallet, ledger, users, redeem, payments, native cost/fees/settlement)
  goal_*                             Goal runs domain (contract, journal codec, account frontier, closeout, objective, pending recovery, pins, worker context)
  agent_*                            tofu_agent domain (capabilities, harness profile, models, provider store/setup, CLI/server/runtime planners)
  auto_*                             Automations domain (contract, approval, conditions, definitions, registry, events, publication, transitions, presentation, projects)
  convref_*                          Conv ref domain (query, detail renderer, transcript export, portable archive codec/planner/import)
  myday_*                            MyDay domain (contract, decompose, evidence, goals, progress, views)
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), String> {
    let raw = match inline_json {
        Some(s) => s.to_owned(),
        None => {
            if io::stdin().is_terminal() {
                "{}".to_owned()
            } else {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("failed to read stdin: {e}"))?;
                buf
            }
        }
    };
    let trimmed = raw.trim();
    let payload: Value = if trimmed.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(trimmed).map_err(|e| format!("invalid json payload: {e}"))?
    };
    let mut state = RpcState::new();
    let result = dispatch_op(&mut state, op, &payload).map_err(|e| e.to_json_string())?;
    let mut stdout = io::stdout().lock();
    let encoded =
        serde_json::to_string(&result).map_err(|e| format!("failed to serialize output: {e}"))?;
    writeln!(stdout, "{encoded}").map_err(|e| format!("failed to write stdout: {e}"))?;
    Ok(())
}

fn run_jsonl() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut state = RpcState::new();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response: Value = match serde_json::from_str::<Value>(trimmed) {
            Err(err) => json!({
                "ok": false,
                "error": format!("invalid json: {err}"),
                "error_type": "ValueError",
            }),
            Ok(req) => {
                let id = req.get("id").cloned();
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                let default_payload = Value::Object(Map::new());
                let payload = req.get("payload").unwrap_or(&default_payload);
                match dispatch_op(&mut state, op, payload) {
                    Ok(res) => {
                        let mut obj = Map::new();
                        obj.insert("ok".into(), Value::Bool(true));
                        obj.insert("result".into(), res);
                        if let Some(id_val) = id {
                            obj.insert("id".into(), id_val);
                        }
                        Value::Object(obj)
                    }
                    Err(err) => {
                        let mut obj = err.to_response_map();
                        if let Some(id_val) = id {
                            obj.insert("id".into(), id_val);
                        }
                        Value::Object(obj)
                    }
                }
            }
        };
        let encoded = serde_json::to_string(&response)
            .map_err(|e| format!("response serialize error: {e}"))?;
        writeln!(stdout, "{encoded}").map_err(|e| format!("stdout write error: {e}"))?;
        stdout
            .flush()
            .map_err(|e| format!("stdout flush error: {e}"))?;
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
        println!(
            "tofu-business-domains-cli {}",
            tofu_business_domains::VERSION
        );
        return;
    }
    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
    } else if op == "call" {
        if args.len() < 2 {
            Err("usage: tofu-business-domains-cli call <op> [--json <payload>]".to_owned())
        } else {
            let sub_op = args[1].as_str();
            let mut inline_json: Option<&str> = None;
            let mut i = 2;
            while i < args.len() {
                if args[i] == "--json" && i + 1 < args.len() {
                    inline_json = Some(args[i + 1].as_str());
                    i += 2;
                } else {
                    inline_json = Some(args[i].as_str());
                    i += 1;
                }
            }
            run_single(sub_op, inline_json)
        }
    } else {
        let mut inline_json: Option<&str> = None;
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--json" && i + 1 < args.len() {
                inline_json = Some(args[i + 1].as_str());
                i += 2;
            } else {
                inline_json = Some(args[i].as_str());
                i += 1;
            }
        }
        run_single(op, inline_json)
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
