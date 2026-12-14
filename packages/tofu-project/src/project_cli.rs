//! CLI runner for `tofu-project-cli`, shared between the standalone
//! `tofu-project-cli` binary and the multicall `tofu-server` distribution binary.

use std::env;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Value};

use crate::git_landing_engine::{publication, queue::LandingQueue};
use crate::git_lanes_engine::{prepare_managed_folder, ManagedFolderOptions};
use crate::landing_source_pin::{self, SourcePin};

const USAGE: &str = "\
tofu-project-cli — pure-Rust project landing, workspace folder preparation, and landing-queue CLI

USAGE:
  tofu-project-cli land <BRANCH> [--into <CHECKOUT>] [--resolution-dir <DIRECTORY>]
  tofu-project-cli prepare-landing <BRANCH> --resolution-dir <NEW_DIRECTORY> [--into <CHECKOUT>]
  tofu-project-cli prepare-folder <PATH> [--apply | --hash] [--nested-projects shared|versioned] [--shared-folder <DIRECTORY>]
  tofu-project-cli recover-landing [--into <CHECKOUT>]
  tofu-project-cli landing-source-pin [--into <CHECKOUT>]
  tofu-project-cli queue-landing <BRANCH> --into <CHECKOUT> --owner <CONVERSATION> --user-id <ID>
  tofu-project-cli landing-queue-status --into <CHECKOUT>
  tofu-project-cli drain-landing-queue --into <CHECKOUT>
  tofu-project-cli serve-landing-queue --into <CHECKOUT> --repair-dispatcher <EXECUTABLE>
  tofu-project-cli version
";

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
    if args[0] == "version" {
        println!(
            "{}",
            json!({
                "name": "tofu-project-cli",
                "version": env!("CARGO_PKG_VERSION"),
                "engine": "pure-rust",
            })
        );
        return ExitCode::SUCCESS;
    }
    eprintln!("unknown tofu-project-cli command: {}", args[0]);
    eprint!("{USAGE}");
    ExitCode::FAILURE
}
