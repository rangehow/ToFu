//! Pure-Rust CLI and persistent JSON-lines RPC daemon for `tofu-project`
//! (zero CPython / `libpython` linkage).

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_project::git_landing_engine::publication;
use tofu_project::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-project-cli — pure-Rust project shell analysis, workspace/delivery/lanes/tools, and project-dispatch engine (zero libpython)

USAGE:
  tofu-project-cli <COMMAND> [--json <PAYLOAD>]
  tofu-project-cli land <BRANCH> [--into <CHECKOUT>]
  tofu-project-cli recover-landing [--into <CHECKOUT>]
  tofu-project-cli jsonl

COMMANDS:
  jsonl                        Persistent JSON-lines RPC daemon reading {\"id\":...,\"op\":...,\"payload\":{...}} per line
  version                      Return crate version and capabilities
  parse-structure              Parse shell structure items (`parse_shell_structure`)
  control-structure            Pair shell items into compound control flow (`control_structure`)
  rewrite-text                 Compute rewrite command-text view and ranges (`command_rewrite_text`)
  dangerous                    Judge dangerous-command rules (`dangerous_command_rule`)
  delete-check                 Judge catastrophic delete rules (`catastrophic_delete_detail`)
  delete-targets               Resolve delete target paths (`resolve_delete_targets`)
  git-classify                 Classify Git command safety (`git_guard_classify`)
  git-scope                    Resolve Git command scopes (`git_command_scopes`)
  glob-match                   Match a project glob against a path (`glob_match`)
  grep-translate               Translate GNU grep argv to ripgrep (`translate_grep_to_rg`)
  grep-redirect                Plan in-place filesystem grep splice (`plan_grep_redirect`)
  ansi-normalize               Normalize terminal ANSI/CR output (`ansi_feed`)
  download-intent              Detect cookie-authenticated download intent (`parse_authenticated_download_command`)
  network-probe                Harden bounded HTTP probes (`prepare_network_probe`)
  package-registry             Recognize config-proven uv/pip installs (`prepare_package_registry`)
  compute-diff                 Compute unified diff and stats (`ops_compute_diff`)
  jsonc-check                  Validate JSON / JSONC syntax (`pec_json_check`)
  cp-plan                      Plan in-place copy splice (`copy_plan_splice`)
  ignore-verdict               Evaluate tree-index ignore verdict (`cov_verdict`)
  journal-inject               Build prompt journal injection (`journal_build_injection`)
  toolchain-parse              Parse workspace toolchain registry (`tc_parse_registry`)
  dispatch-acceptance          Evaluate dispatch acceptance verdict (`pd_acc_judged`)
  dispatch-scope               Evaluate dispatch scope allowance (`pd_scope_relative_allowed`)
  dispatch-accounting          Compute dispatch holder token consumption (`pd_acct_holder_consumption`)
  dispatch-continuation        Classify dispatch continuation witness phase (`pd_cont_witness_phase`)
  <op-name>                    Invoke any tofu-project RPC operation directly
";

fn resolve_subcommand_alias(cmd: &str) -> &str {
    match cmd {
        "parse-structure" => "parse_shell_structure",
        "control-structure" => "control_structure",
        "rewrite-text" => "command_rewrite_text",
        "dangerous" => "dangerous_command_rule",
        "delete-check" => "catastrophic_delete_detail",
        "delete-targets" => "resolve_delete_targets",
        "git-classify" => "git_guard_classify",
        "git-scope" => "git_command_scopes",
        "glob-match" => "glob_match",
        "grep-translate" => "translate_grep_to_rg",
        "grep-redirect" => "plan_grep_redirect",
        "ansi-normalize" => "ansi_feed",
        "download-intent" => "parse_authenticated_download_command",
        "network-probe" => "prepare_network_probe",
        "package-registry" => "prepare_package_registry",
        "compute-diff" => "ops_compute_diff",
        "jsonc-check" => "pec_json_check",
        "cp-plan" => "copy_plan_splice",
        "ignore-verdict" => "cov_verdict",
        "journal-inject" => "journal_build_injection",
        "toolchain-parse" => "tc_parse_registry",
        "dispatch-acceptance" => "pd_acc_judged",
        "dispatch-scope" => "pd_scope_relative_allowed",
        "dispatch-accounting" => "pd_acct_holder_consumption",
        "dispatch-continuation" => "pd_cont_witness_phase",
        other => other,
    }
}

fn run_single(cmd: &str, inline_json: Option<&str>) -> Result<(), String> {
    let op = resolve_subcommand_alias(cmd);
    let raw = match inline_json {
        Some(s) => s.to_owned(),
        None if op == "version" || io::stdin().is_terminal() => String::new(),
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

fn run_landing(args: &[String]) -> Result<bool, String> {
    let (branch, remaining) = match args[0].as_str() {
        "land" => {
            let branch = args.get(1).ok_or("land requires a branch")?;
            (Some(branch.as_str()), &args[2..])
        }
        _ => (None, &args[1..]),
    };
    let checkout = match remaining {
        [] => env::current_dir().map_err(|error| error.to_string())?,
        [option, path] if option == "--into" => std::path::PathBuf::from(path),
        _ => return Err("expected --into <checkout>".into()),
    };
    let environment = env::vars().collect();
    let result = match branch {
        Some(branch) => publication::land(&checkout, branch, &environment),
        None => publication::recover(&checkout, &environment),
    }
    .map_err(|error| error.to_json_string())?;
    println!("{result}");
    Ok(matches!(
        result["status"].as_str(),
        Some("landed" | "already-merged" | "no_pending_landing")
    ))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-project-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if matches!(args[0].as_str(), "land" | "recover-landing") {
        match run_landing(&args) {
            Ok(true) => return,
            Ok(false) => process::exit(1),
            Err(error) => {
                eprintln!("{error}");
                process::exit(1);
            }
        }
    }
    let res = if args[0] == "jsonl" {
        run_jsonl()
    } else {
        let cmd = args[0].as_str();
        let inline_json = if args.len() >= 3 && args[1] == "--json" {
            Some(args[2].as_str())
        } else if args.len() >= 2 && args[1].starts_with("--json=") {
            Some(args[1].trim_start_matches("--json="))
        } else {
            None
        };
        run_single(cmd, inline_json)
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
