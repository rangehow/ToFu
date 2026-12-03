//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-turn-lifecycle`
//! (zero CPython / `libpython` linkage).

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{Map, Value};

use tofu_turn_lifecycle::rpc::{RpcEngine, RpcError};

const USAGE: &str = "\
tofu-turn-lifecycle-cli — pure-Rust Turn lifecycle & conversation domain CLI & JSON-lines RPC daemon (no CPython)

USAGE:
  tofu-turn-lifecycle-cli <OPERATION> [--json <PAYLOAD>]
  tofu-turn-lifecycle-cli jsonl

OPERATIONS:
  ping              Health/version probe
  text              Line splitting, previews, clipping, UTF-8 bounding & project path normalization
  projection        Turn projection state, steer merge, provenance, file changes & batch progress
  batch             Turn event batch classification, result validation, bisection & durability comparison
  search_title      Conversation search text indexing, fallback titles & title generation prompts
  folders           Conversation folder validation, views & immutable CRUD mutations
  secrets           Attachment secret-shape detection and refusal messages
  diagnostic        Diagnostic payload validation, cursor pagination, list/catalog validation & compaction keys
  commitments       Coordinator commitment due-date parsing, validation, merging & due notices
  progress          Coordinator progress board validation, rebase conflict checks & translations
  task_history      Task history SequenceMatcher diffing, board folding, query & pagination
  deliverables      Lead deliverable report/artifact/completion projection, summarization & pagination
  continuation      Coordinator continuation lines, wake replay, ownership & work evidence phases
  review_loops      Review loop spec validation, verdict extraction, briefs & round evaluation
  restart_session   Restart recovery state, session control cursors/commands, session model & workers
  project_domain    Project brain projections/context, project mailbox, report keys & coordination identity
  turn_ops          Turn lifecycle command builders, validators, paging, event & abort planners
  mailbox_progress_ops Project mailbox, coordinator progress, evidence & witness domain ops
  domain_batch2_ops Brain, coordination, reports, workers, continuation, control, loops, catalog ops
  jsonl             Persistent JSON-lines RPC daemon: reads {\"op\":\"...\",\"payload\":{...}}
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), RpcError> {
    let raw = match inline_json {
        Some(s) => s.to_owned(),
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
                        obj.insert("ok".to_owned(), Value::Bool(true));
                        obj.insert("result".to_owned(), res);
                        if let Some(id_val) = id {
                            obj.insert("id".to_owned(), id_val.clone());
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
        println!("tofu-turn-lifecycle-cli {}", env!("CARGO_PKG_VERSION"));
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
        eprintln!("{}", err.to_cli_json());
        process::exit(1);
    }
}
