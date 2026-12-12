//! CLI runner for `tofu-project-cli`, shared between the standalone
//! `tofu-project-cli` binary and the multicall `tofu-server` distribution binary.

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Map, Value};

use crate::git_landing_engine::{publication, queue::LandingQueue};
use crate::git_lanes_engine::{prepare_managed_folder, ManagedFolderOptions};
use crate::landing_source_pin::{self, SourcePin};
use crate::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-project-cli — pure-Rust project shell analysis, workspace/delivery/lanes/tools, and project-dispatch engine (zero libpython)

USAGE:
  tofu-project-cli <COMMAND> [--json <PAYLOAD>]
  tofu-project-cli land <BRANCH> [--into <CHECKOUT>] [--resolution-dir <DIRECTORY>]
  tofu-project-cli prepare-landing <BRANCH> --resolution-dir <NEW_DIRECTORY> [--into <CHECKOUT>]
  tofu-project-cli prepare-folder <PATH> [--apply | --hash] [--nested-projects shared|versioned] [--shared-folder <DIRECTORY>]
  tofu-project-cli recover-landing [--into <CHECKOUT>]
  tofu-project-cli landing-source-pin [--into <CHECKOUT>]
  tofu-project-cli queue-landing <BRANCH> --into <CHECKOUT> --owner <CONVERSATION> --user-id <ID>
  tofu-project-cli landing-queue-status --into <CHECKOUT>
  tofu-project-cli drain-landing-queue --into <CHECKOUT>
  tofu-project-cli serve-landing-queue --into <CHECKOUT> --repair-dispatcher <EXECUTABLE>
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
    let command = args[0].as_str();
    let (branch, remaining) = if command == "recover-landing" {
        (None, &args[1..])
    } else {
        let branch = args
            .get(1)
            .filter(|value| !value.starts_with('-'))
            .ok_or_else(|| format!("{command} requires a branch"))?;
        (Some(branch.as_str()), &args[2..])
    };
    let mut checkout = None;
    let mut resolution = None;
    let mut options = remaining.chunks_exact(2);
    for pair in &mut options {
        let slot = match pair[0].as_str() {
            "--into" => &mut checkout,
            "--resolution-dir" if command != "recover-landing" => &mut resolution,
            option => return Err(format!("unexpected landing option: {option}")),
        };
        if slot.replace(std::path::PathBuf::from(&pair[1])).is_some() {
            return Err(format!("duplicate landing option: {}", pair[0]));
        }
    }
    if !options.remainder().is_empty() {
        return Err("landing option requires a path".into());
    }
    let checkout =
        checkout.map_or_else(|| env::current_dir().map_err(|error| error.to_string()), Ok)?;
    let environment = env::vars().collect();
    let result = match (command, branch, resolution.as_deref()) {
        ("prepare-landing", Some(branch), Some(directory)) => {
            publication::prepare_resolution(&checkout, branch, directory, &environment)
        }
        ("prepare-landing", _, _) => {
            return Err("prepare-landing requires --resolution-dir <new directory>".into())
        }
        ("land", Some(branch), Some(directory)) => {
            publication::land_resolved(&checkout, branch, directory, &environment)
        }
        ("land", Some(branch), None) => publication::land(&checkout, branch, &environment),
        _ => publication::recover(&checkout, &environment),
    }
    .map_err(|error| error.to_json_string())?;
    println!("{result}");
    Ok(matches!(
        result["status"].as_str(),
        Some("landed" | "already-merged" | "no_pending_landing" | "prepared" | "no_conflicts")
    ))
}

/// Report whether this binary contains the landing fixes the checkout's own
/// source declares. The replacement for grepping a literal out of
/// `target/release/tofu-project-cli` by hand.
fn run_landing_source_pin(args: &[String]) -> Result<Value, String> {
    let mut checkout = None;
    let mut options = args.chunks_exact(2);
    for pair in &mut options {
        match pair[0].as_str() {
            "--into" => {
                if checkout
                    .replace(std::path::PathBuf::from(&pair[1]))
                    .is_some()
                {
                    return Err("duplicate landing option: --into".into());
                }
            }
            option => return Err(format!("unexpected landing option: {option}")),
        }
    }
    if !options.remainder().is_empty() {
        return Err("landing option requires a path".into());
    }
    let checkout =
        checkout.map_or_else(|| env::current_dir().map_err(|error| error.to_string()), Ok)?;
    let top = worktree_top(&checkout)?;
    landing_source_pin::verify(&top, &SourcePin::running()).map_err(|error| error.to_json_string())
}

fn worktree_top(path: &Path) -> Result<std::path::PathBuf, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    if !output.status.success() {
        return Err(format!("{} is not inside a Git checkout", path.display()));
    }
    let top = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
    Ok(std::path::PathBuf::from(top.trim_end()))
}

fn run_prepare_folder(args: &[String]) -> Result<Value, String> {
    let Some((root, args)) = args.split_first() else {
        return Err("prepare-folder requires a project path".into());
    };
    let mut options = ManagedFolderOptions::default();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--apply" => options.apply = true,
            "--hash" => options.hash = true,
            "--nested-projects" if options.nested_projects.is_none() => {
                options.nested_projects = Some(
                    args.next()
                        .ok_or("Missing nested-project decision")?
                        .clone(),
                );
            }
            "--shared-folder" => {
                options
                    .shared_folders
                    .push(args.next().ok_or("Missing shared folder")?.clone());
            }
            _ => return Err(format!("Unknown or repeated prepare-folder option: {flag}")),
        }
    }
    prepare_managed_folder(Path::new(root), &options, || Ok(()))
        .map_err(|error| error.to_json_string())
}

fn run_landing_queue(args: &[String]) -> Result<(), String> {
    let command = args[0].as_str();
    let (branch, rest) = if command == "queue-landing" {
        let branch = args
            .get(1)
            .filter(|value| !value.starts_with('-'))
            .ok_or("queue-landing requires a branch")?;
        (Some(branch.as_str()), &args[2..])
    } else {
        (None, &args[1..])
    };
    let mut checkout = None;
    let mut owner = None;
    let mut user_id = None;
    let mut dispatcher = None;
    let mut options = rest.chunks_exact(2);
    for pair in &mut options {
        let slot = match pair[0].as_str() {
            "--into" => &mut checkout,
            "--owner" if branch.is_some() => &mut owner,
            "--user-id" if branch.is_some() => &mut user_id,
            "--repair-dispatcher" if command == "serve-landing-queue" => &mut dispatcher,
            option => return Err(format!("unexpected queue option: {option}")),
        };
        if slot.replace(pair[1].as_str()).is_some() {
            return Err(format!("duplicate queue option: {}", pair[0]));
        }
    }
    if !options.remainder().is_empty() {
        return Err("queue option requires a value".into());
    }
    let path = Path::new(checkout.ok_or("landing queue requires --into <checkout>")?);
    let queue =
        LandingQueue::open(path, env::vars().collect()).map_err(|error| error.to_json_string())?;
    match command {
        "queue-landing" => {
            let user_id = user_id
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|id| *id > 0)
                .ok_or("queue-landing requires a positive --user-id")?;
            let record = queue
                .submit(
                    branch.expect("submission branch"),
                    owner
                        .filter(|value| !value.is_empty())
                        .ok_or("queue-landing requires --owner")?,
                    user_id,
                )
                .map_err(|error| error.to_json_string())?;
            println!("{record}");
        }
        "landing-queue-status" => println!(
            "{}",
            queue.status().map_err(|error| error.to_json_string())?
        ),
        "drain-landing-queue" => queue.drain().map_err(|error| error.to_json_string())?,
        "serve-landing-queue" => {
            let dispatcher =
                Path::new(dispatcher.ok_or("serve-landing-queue requires --repair-dispatcher")?);
            queue
                .serve(dispatcher)
                .map_err(|error| error.to_json_string())?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub fn run_from_env() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    run_from_args(&args)
}

pub fn run_from_args(args: &[String]) -> ExitCode {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-project-cli {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args[0] == "prepare-folder" {
        return match run_prepare_folder(&args[1..]) {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if matches!(
        args[0].as_str(),
        "queue-landing" | "landing-queue-status" | "drain-landing-queue" | "serve-landing-queue"
    ) {
        return match run_landing_queue(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if args[0] == "landing-source-pin" {
        return match run_landing_source_pin(&args[1..]) {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if matches!(
        args[0].as_str(),
        "land" | "prepare-landing" | "recover-landing"
    ) {
        return match run_landing(args) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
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
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
