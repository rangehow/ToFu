//! Pure-Rust CLI & persistent JSON-lines RPC daemon for `tofu-swarm`
//! (zero CPython / libpython linkage).

use std::env;
use std::io::{self, BufRead, Read, Write};
use std::process;

use serde_json::{json, Value};
use tofu_swarm::rpc::RpcState;

const USAGE: &str = "\
tofu-swarm-cli — pure-Rust multi-agent swarm engine & RPC daemon (zero libpython)

USAGE:
  tofu-swarm-cli <OPERATION> [--json <PAYLOAD>]
  tofu-swarm-cli jsonl

OPERATIONS:
  dag             DAG topological wave planner, dedup, blocked-descendant propagation & scheduler DAG state
  contracts       Spawn template expansion, Draft 2020-12 output schema validation, structured answer parsing, worker message & persistence contracts
  presentation    Browser snapshot bounding, byte-budget timeline fitting, flow public-value sanitization & image URI sniffing
  result_format   Result compression, master-context formatting, SubTaskSpec validation & SwarmEvent serialization
  registry        Role catalogue, control/artifact tool schemas, tool scoping & multi-agent wire routing
  snapshot        Round stamping, snapshot filtering, checkpoint/driver outcome & await/status projections
  artifact_store  Stateful TTL + oldest-first evicted artifact store & summary formatting
  messages        Mailbox validation/decode/transitions, XML rendering, resident receipts & retained-agent coordination
  recovery        Restart recovery settlement, autocontinue continuation IDs/chains, delivery hints & workspace validation
  execution       Design Principle 3 execution accounting gate, ProgressBeacon, child limit planning & spawn normalization
  orchestrator    Master/agent/scheduler/tool-dispatch planners, event builders, outcome reducers & typed error envelopes
  lifecycle       Session registry, rehydration, persistence payloads, turn-page snapshot stamping & messaging/delivery helpers
  health          Health check
  jsonl           Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}}
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), String> {
    let raw = match inline_json {
        Some(s) => s.to_owned(),
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read stdin: {e}"))?;
            buf
        }
    };
    let trimmed = raw.trim();
    let payload = if trimmed.is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(trimmed).map_err(|e| format!("invalid JSON payload: {e}"))?
    };
    let mut state = RpcState::new();
    let result = state.dispatch_op(op, &payload)?;
    let mut stdout = io::stdout().lock();
    let encoded = serde_json::to_string(&result).map_err(|e| format!("encode error: {e}"))?;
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
        let response = match serde_json::from_str::<Value>(trimmed) {
            Err(err) => json!({"ok": false, "error": format!("invalid JSON: {err}")}),
            Ok(req) => {
                let id = req.get("id").cloned();
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                let default_payload = json!({});
                let payload = req.get("payload").unwrap_or(&default_payload);
                match state.dispatch_op(op, payload) {
                    Ok(res) => {
                        let mut obj = serde_json::Map::new();
                        obj.insert("ok".to_owned(), Value::Bool(true));
                        obj.insert("result".to_owned(), res);
                        if let Some(id_val) = id {
                            obj.insert("id".to_owned(), id_val);
                        }
                        Value::Object(obj)
                    }
                    Err(err) => {
                        let mut obj = serde_json::Map::new();
                        obj.insert("ok".to_owned(), Value::Bool(false));
                        obj.insert("error".to_owned(), Value::String(err));
                        if let Some(id_val) = id {
                            obj.insert("id".to_owned(), id_val);
                        }
                        Value::Object(obj)
                    }
                }
            }
        };
        let encoded = serde_json::to_string(&response).map_err(|e| format!("encode error: {e}"))?;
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
        println!("tofu-swarm-cli {}", env!("CARGO_PKG_VERSION"));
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
        let encoded = serde_json::to_string(&json!({"ok": false, "error": err}))
            .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"internal error\"}".to_owned());
        eprintln!("{encoded}");
        process::exit(1);
    }
}
