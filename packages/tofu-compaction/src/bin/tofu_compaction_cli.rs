//! Pure-Rust CLI & persistent JSON-lines RPC daemon for `tofu-compaction`
//! (zero CPython / libpython linkage).

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_compaction::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-compaction-cli — pure-Rust context compaction engine & RPC daemon (zero libpython)

USAGE:
  tofu-compaction-cli <OPERATION> [--json <PAYLOAD>]
  tofu-compaction-cli jsonl

KEY OPERATIONS:
  version / health                   Crate version and health check
  tokens_estimate_total              CJK/dense-aware token estimate for messages
  tokens_parse_overflow              Parse provider overflow error into (requested, statedMax)
  cache_evidence_warm_prefix         Compute current warm prefix tokens from observation
  cache_econ_proactive               Compute all-in proactive cache rewrite payback economics
  receipt_build                      Build bounded compaction receipt v1
  evidence_build_ledger              Extract chronological grounded evidence ledger
  continuity_attach                  Build/verify/attach SHA-256 continuity packet
  handoff_make                       Build compaction handoff carrier
  prompt_format_messages             Message-aware summary history formatter & elider
  anchor_plan_cross_turn_tail        Plan cross-turn hot-tail preservation & intra-turn fold
  step_plan_compact_tool_results     Plan L1 cold tool-result compaction
  reactive_plan_head_truncate        Plan pairing-safe emergency head truncation
  persist_plan_web_search            Plan format-aware web_search split persistence
  budget_clamp_text                  Hard-ceiling opaque-blob/text clamp
  manual_assemble_plan               Assemble manual /compact plan in raw index space
  admission_plan_dispatch_limit      Classify initial prompt pressure against ceiling
  jsonl                              Persistent JSON-lines RPC daemon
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
        println!("tofu-compaction-cli {}", tofu_compaction::VERSION);
        return;
    }
    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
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
