//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-oauth`
//! (zero CPython / `libpython` linkage).

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_oauth::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-oauth-cli — pure-Rust OAuth protocol, PKCE, JWT, cloaking, subscription, account & usage engine (zero libpython)

USAGE:
  tofu-oauth-cli <OPERATION> [--json <PAYLOAD>]
  tofu-oauth-cli jsonl

OPERATIONS:
  jsonl                        Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}} per line
  version                      Return crate version and capabilities
  pkce                         Generate RFC 7636 PKCE verifier + S256 challenge
  jwt-decode                   Decode unverified JWT payload claims
  auth-url                     Build Claude or Codex OAuth PKCE authorize URL
  cloak                        Apply Claude Code 2.1.220 request cloaking transform
  pricing                      Evaluate official subscription tier pricing state
  relay-html                   Validate OAuth callback query & render relay HTML
  redact                       Redact bearer tokens, API keys, and JWTs from text
  <op-name>                    Invoke any tofu-oauth RPC operation directly
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), String> {
    let raw = match inline_json {
        Some(s) => s.to_owned(),
        None if op == "version" || op == "pkce" || io::stdin().is_terminal() => String::new(),
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read stdin: {e}"))?;
            buf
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
                "error_type": "ValueError",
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
        println!("tofu-oauth-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let res = if args[0] == "jsonl" {
        run_jsonl()
    } else {
        let op = args[0].as_str();
        let inline_json = if args.len() >= 3 && args[1] == "--json" {
            Some(args[2].as_str())
        } else if args.len() >= 2 && args[1].starts_with("--json=") {
            Some(args[1].trim_start_matches("--json="))
        } else {
            None
        };
        run_single(op, inline_json)
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
