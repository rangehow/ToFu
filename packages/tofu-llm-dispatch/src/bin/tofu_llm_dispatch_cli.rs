//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-llm-dispatch`
//! (zero CPython / `libpython` linkage).

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_llm_dispatch::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-llm-dispatch-cli — pure-Rust LLM dispatch planning, scoring, contention, retry, cache-settle & discovery engine (zero libpython)

USAGE:
  tofu-llm-dispatch-cli <OPERATION> [--json <PAYLOAD>]
  tofu-llm-dispatch-cli jsonl

OPERATIONS:
  jsonl                              Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}} per line
  version                            Return crate version and supported capabilities
  url_normalize_base                 Normalize a provider base URL
  url_is_local_endpoint              Classify local/private/loopback/CIDR endpoint
  discovery_detect_brand             Detect provider brand & display name
  discovery_infer_capabilities       Infer model capabilities from id/metadata
  config_reevaluate_pricing_tags     Re-evaluate managed pricing tier tags
  face_resolve                       Resolve wire face for a model entry
  slot_score                         Compute composite slot routing score
  dispatcher_select_slot             Execute full slot selection & ranking pipeline
  contention_note                    Record a shared-contention strike
  quota_watch_minute_limit           Classify per-AppId per-minute limit messages
  <any rpc op>                       Invoke any registered RPC operation directly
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
        println!("tofu-llm-dispatch-cli {}", env!("CARGO_PKG_VERSION"));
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
        eprintln!("{err}");
        process::exit(1);
    }
}
