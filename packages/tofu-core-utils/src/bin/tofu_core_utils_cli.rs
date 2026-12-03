//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-core-utils`
//! (zero CPython / `libpython` linkage).

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_core_utils::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-core-utils-cli — pure-Rust 17-domain core utilities engine (zero libpython)

USAGE:
  tofu-core-utils-cli <OPERATION> [--json <PAYLOAD>]
  tofu-core-utils-cli call <OPERATION> [--json <PAYLOAD>]
  tofu-core-utils-cli jsonl

OPERATIONS:
  jsonl      Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}} per line
  ping       Health check returning daemon PID and crate version
  version    Return crate version and protocol version
  ops        Return all registered RPC operation names
  mc_*       model_catalog operations
  fh_*       file_history operations
  ks_*       key_stats operations
  exp_*      experiments operations
  su_*       self_update operations
  ds_*       design_sys operations
  ce_*       cost_experiments operations
  ls_*       llm_sanitize operations
  rm_*       repo_map operations
  dbp_*      database_panel operations
  art_*      artifacts operations
  fs_*       feishu operations
  ee_*       error_envelope operations
  pr_*       pricing operations
  dw_*       durable_worker operations
  va_*       video_analysis operations
  cmp_*      compat operations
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

fn parse_inline_json(args: &[String], mut i: usize) -> Option<&str> {
    let mut inline_json: Option<&str> = None;
    while i < args.len() {
        if args[i] == "--json" && i + 1 < args.len() {
            inline_json = Some(args[i + 1].as_str());
            i += 2;
        } else {
            inline_json = Some(args[i].as_str());
            i += 1;
        }
    }
    inline_json
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-core-utils-cli {}", tofu_core_utils::VERSION);
        return;
    }
    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
    } else if op == "call" {
        if args.len() < 2 {
            Err("usage: tofu-core-utils-cli call <op> [--json <payload>]".to_owned())
        } else {
            let sub_op = args[1].as_str();
            run_single(sub_op, parse_inline_json(&args, 2))
        }
    } else {
        run_single(op, parse_inline_json(&args, 1))
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
