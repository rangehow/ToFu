//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-runtime-ops`
//! (zero CPython / `libpython` linkage).

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_runtime_ops::rpc::{dispatch_op, RpcState};

#[cfg(target_os = "linux")]
#[path = "tofu_runtime_ops_cli/rootless.rs"]
mod rootless;

const USAGE: &str = "\
tofu-runtime-ops-cli — pure-Rust runtime operations engine for rootless_vm, serverctl_pkg, lib/desktop, and lib/desktop_dist (zero libpython)

USAGE:
  tofu-runtime-ops-cli <OPERATION> [--json <PAYLOAD>]
  tofu-runtime-ops-cli <DOMAIN> <SUBOP> [--json <PAYLOAD>]
  tofu-runtime-ops-cli jsonl
  tofu-runtime-ops-cli rootless-vm doctor [--checkout PATH] [--qemu PATH] [--qemu-img PATH] [--json]

DOMAINS:
  desktop-dist <subop>   Desktop installer distribution, store, mirror, winbuilder, installer_art ops
  desktop <subop>        Desktop bridge, egress, adapter, fabric, registry, pairing, waits, policy, routing, remote ops
  serverctl <subop>      Serverctl native_engine, local_placement, runtime_replica, bytecode_cache, oob_*, support_bundle ops
  rootless-vm <subop>    Rootless VM host_paths, trajectory, harness_profiles, image_cache, session, harbor_* ops

OPERATIONS:
  jsonl                  Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}} per line
  ping                   Liveness & daemon PID check
  version                Return crate version and protocol version
  ops                    Return all registered RPC operation names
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

fn resolve_cli_op(args: &[String]) -> (String, usize) {
    let first = args[0].as_str();
    if args.len() >= 2 && !args[1].starts_with('-') && !args[1].starts_with('{') {
        let prefix = match first {
            "desktop-dist" => Some("desktop_dist_"),
            "desktop" => Some("desktop_"),
            "serverctl" => Some("serverctl_"),
            "rootless-vm" => Some("rootless_vm_"),
            _ => None,
        };
        if let Some(pfx) = prefix {
            let sub = args[1].replace('-', "_");
            let full = if sub.starts_with(pfx) {
                sub
            } else {
                format!("{pfx}{sub}")
            };
            return (full, 2);
        }
    }
    (first.to_owned(), 1)
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-runtime-ops-cli {}", tofu_runtime_ops::VERSION);
        return;
    }
    let res = if args[0] == "rootless-vm"
        && args.get(1).is_some_and(|subcommand| {
            matches!(
                subcommand.as_str(),
                "doctor"
                    | "check-bootstrap-path"
                    | "prepare-bootstrap-storage"
                    | "--confinement-probe"
                    | "--diskless-probe"
            )
        }) {
        #[cfg(target_os = "linux")]
        {
            rootless::run(&args[1..])
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("Rootless QEMU runtime checks require Linux".into())
        }
    } else if args[0] == "jsonl" {
        run_jsonl()
    } else {
        let (op, mut i) = resolve_cli_op(&args);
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
        run_single(&op, inline_json)
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
