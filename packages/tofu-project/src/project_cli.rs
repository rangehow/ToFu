//! CLI runner for `tofu-project-cli`, shared between the standalone
//! `tofu-project-cli` binary and the multicall `tofu-server` distribution binary.

use std::env;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Value};

use crate::delivery_harness::{DeliveryHarness, DeliveryOptions};
use crate::delivery_manifest::validate_manifest_report;
use crate::git_landing_engine::{publication, queue::LandingQueue};
use crate::git_lanes_engine::{prepare_managed_folder, ManagedFolderOptions};
use crate::landing_source_pin::{self, SourcePin};
use crate::worktree_prune::{
    format_prune_report_human, prune_worktrees, reclaim_managed_integration_worktree,
    report_to_json, PruneWorktreesOptions,
};

const USAGE: &str = "\
tofu-project-cli — pure-Rust project landing, workspace folder preparation, landing-queue, and deterministic delivery CLI

USAGE:
  tofu-project-cli land <BRANCH> [--into <CHECKOUT>] [--resolution-dir <DIRECTORY>] [--verify] [--skip-verify]
  tofu-project-cli prepare-landing <BRANCH> --resolution-dir <NEW_DIRECTORY> [--into <CHECKOUT>]
  tofu-project-cli prepare-folder <PATH> [--apply | --hash] [--nested-projects shared|versioned] [--shared-folder <DIRECTORY>]
  tofu-project-cli recover-landing [--into <CHECKOUT>]
  tofu-project-cli landing-source-pin [--into <CHECKOUT>]
  tofu-project-cli queue-landing <BRANCH> --into <CHECKOUT> --owner <CONVERSATION> --user-id <ID>
  tofu-project-cli landing-queue-status --into <CHECKOUT>
  tofu-project-cli drain-landing-queue --into <CHECKOUT>
  tofu-project-cli serve-landing-queue --into <CHECKOUT> --repair-dispatcher <EXECUTABLE>
  tofu-project-cli deliver <BRANCH> [--into <CHECKOUT>] [--owner <CONVERSATION>] [--user-id <ID>] [--manifest <PATH>] [--no-self-rebuild] [--retry-ship]
  tofu-project-cli drain-delivery [--into <CHECKOUT>] [--manifest <PATH>] [--no-self-rebuild] [--retry-ship]
  tofu-project-cli delivery-status [--into <CHECKOUT>] [--manifest <PATH>]
  tofu-project-cli validate-delivery-manifest [--into <CHECKOUT>] [--manifest <PATH>]
  tofu-project-cli prune-worktrees [--into <CHECKOUT>] [--dry-run | --apply] [--json]
  tofu-project-cli cancel-worktree <WORKTREE_PATH> [--into <CHECKOUT>] [--json]
  tofu-project-cli wip-snapshot [--into <CHECKOUT>] [--ref <refs/wip/...>] [--message <TEXT>]
  tofu-project-cli wip-replay <refs/wip/...> [--into <CHECKOUT>] [--dry-run]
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
    let mut verify = false;
    let mut skip_verify = false;
    let mut idx = 0usize;
    while idx < remaining.len() {
        match remaining[idx].as_str() {
            "--into" => {
                let value = remaining
                    .get(idx + 1)
                    .ok_or_else(|| "landing option requires a path".to_owned())?;
                if checkout.replace(std::path::PathBuf::from(value)).is_some() {
                    return Err("duplicate landing option: --into".into());
                }
                idx += 2;
            }
            "--resolution-dir" if command != "recover-landing" => {
                let value = remaining
                    .get(idx + 1)
                    .ok_or_else(|| "landing option requires a path".to_owned())?;
                if resolution
                    .replace(std::path::PathBuf::from(value))
                    .is_some()
                {
                    return Err("duplicate landing option: --resolution-dir".into());
                }
                idx += 2;
            }
            "--verify" if command == "land" => {
                verify = true;
                idx += 1;
            }
            "--skip-verify" if command == "land" => {
                skip_verify = true;
                idx += 1;
            }
            option => return Err(format!("unexpected landing option: {option}")),
        }
    }
    let checkout =
        checkout.map_or_else(|| env::current_dir().map_err(|error| error.to_string()), Ok)?;
    let environment = env::vars().collect();
    let land_options = publication::LandOptions {
        verify,
        verify_cmd: None,
        skip_verify,
    };
    let result = match (command, branch, resolution.as_deref()) {
        ("prepare-landing", Some(branch), Some(directory)) => {
            publication::prepare_resolution(&checkout, branch, directory, &environment)
        }
        ("prepare-landing", _, _) => {
            return Err("prepare-landing requires --resolution-dir <new directory>".into())
        }
        ("land", Some(branch), Some(directory)) => publication::land_resolved_with_options(
            &checkout,
            branch,
            directory,
            &land_options,
            &environment,
        ),
        ("land", Some(branch), None) => {
            publication::land_with_options(&checkout, branch, &land_options, &environment)
        }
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
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"]);
    let output = crate::git_lanes_engine::git_output_with_input_bounded(
        &mut cmd,
        None,
        crate::git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
        crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
    )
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
    if command == "landing-queue-status" {
        // A status query observes the queue without bootstrapping, recovering
        // or locking anything, so inspecting a missing, unbound or corrupt
        // repository cannot change it.
        let queue = LandingQueue::open_for_status(path, env::vars().collect())
            .map_err(|error| error.to_json_string())?;
        println!(
            "{}",
            queue
                .status_report()
                .map_err(|error| error.to_json_string())?
        );
        return Ok(());
    }
    let queue =
        LandingQueue::open(path, env::vars().collect()).map_err(|error| error.to_json_string())?;
    match command {
        "queue-landing" => {
            let user_id = user_id
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|id| *id > 0)
                .ok_or("queue-landing requires a positive --user-id")?;
            let mut record = queue
                .submit(
                    branch.ok_or("queue-landing requires a branch")?,
                    owner
                        .filter(|value| !value.is_empty())
                        .ok_or("queue-landing requires --owner")?,
                    user_id,
                )
                .map_err(|error| error.to_json_string())?;
            // A plain enqueue leaves the intent for a driver this process does
            // not run, so the record reports who would process it or that
            // nobody does.
            queue
                .annotate_submission(&mut record)
                .map_err(|error| error.to_json_string())?;
            println!("{record}");
        }
        "drain-landing-queue" => queue.drain().map_err(|error| error.to_json_string())?,
        "serve-landing-queue" => {
            let dispatcher =
                Path::new(dispatcher.ok_or("serve-landing-queue requires --repair-dispatcher")?);
            queue
                .serve(dispatcher)
                .map_err(|error| error.to_json_string())?;
        }
        other => return Err(format!("unexpected landing queue command: {other}")),
    }
    Ok(())
}

fn run_delivery_harness(args: &[String]) -> Result<bool, String> {
    let command = args[0].as_str();
    let (branch, rest) = if command == "deliver" {
        let branch = args
            .get(1)
            .filter(|value| !value.starts_with('-'))
            .ok_or("deliver requires a branch")?;
        (Some(branch.as_str()), &args[2..])
    } else {
        (None, &args[1..])
    };
    let mut checkout: Option<std::path::PathBuf> = None;
    let mut manifest: Option<std::path::PathBuf> = None;
    let mut owner: Option<String> = None;
    let mut user_id: Option<i64> = None;
    let mut allow_self_rebuild = true;
    let mut retry_ship = false;

    let mut idx = 0usize;
    while idx < rest.len() {
        match rest[idx].as_str() {
            "--into" => {
                let value = rest.get(idx + 1).ok_or("--into requires a checkout path")?;
                if checkout.replace(std::path::PathBuf::from(value)).is_some() {
                    return Err("duplicate delivery option: --into".into());
                }
                idx += 2;
            }
            "--manifest" => {
                let value = rest.get(idx + 1).ok_or("--manifest requires a file path")?;
                if manifest.replace(std::path::PathBuf::from(value)).is_some() {
                    return Err("duplicate delivery option: --manifest".into());
                }
                idx += 2;
            }
            "--owner" if command == "deliver" => {
                let value = rest.get(idx + 1).ok_or("--owner requires a value")?;
                if owner.replace(value.clone()).is_some() {
                    return Err("duplicate delivery option: --owner".into());
                }
                idx += 2;
            }
            "--user-id" if command == "deliver" => {
                let value = rest.get(idx + 1).ok_or("--user-id requires a value")?;
                let parsed = value
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or("--user-id requires a positive integer")?;
                if user_id.replace(parsed).is_some() {
                    return Err("duplicate delivery option: --user-id".into());
                }
                idx += 2;
            }
            "--no-self-rebuild" if matches!(command, "deliver" | "drain-delivery") => {
                allow_self_rebuild = false;
                idx += 1;
            }
            "--retry-ship" if matches!(command, "deliver" | "drain-delivery") => {
                retry_ship = true;
                idx += 1;
            }
            option => return Err(format!("unexpected delivery option: {option}")),
        }
    }

    let checkout =
        checkout.map_or_else(|| env::current_dir().map_err(|error| error.to_string()), Ok)?;
    let environment = env::vars().collect();

    if command == "validate-delivery-manifest" {
        let report = validate_manifest_report(&checkout, manifest.as_deref(), &environment)
            .map_err(|error| error.to_json_string())?;
        println!("{report}");
        return Ok(true);
    }

    let harness = DeliveryHarness::open(&checkout, manifest.as_deref(), environment)
        .map_err(|error| error.to_json_string())?;
    let opts = DeliveryOptions {
        manifest_path: manifest,
        allow_self_rebuild,
        retry_ship,
        cli_args: args.to_vec(),
    };
    let result = match command {
        "deliver" => harness.deliver(
            branch.ok_or("deliver requires a branch")?,
            owner.as_deref().unwrap_or("delivery-harness"),
            user_id.unwrap_or(1),
            &opts,
        ),
        "drain-delivery" => harness.drain(&opts),
        "delivery-status" => harness.status(),
        other => return Err(format!("unexpected delivery command: {other}")),
    }
    .map_err(|error| error.to_json_string())?;

    println!("{result}");
    Ok(matches!(result["status"].as_str(), Some("ok" | "queued")))
}

fn run_prune_worktrees(args: &[String]) -> Result<bool, String> {
    let mut checkout: Option<std::path::PathBuf> = None;
    let mut dry_run = false;
    let mut apply = false;
    let mut json_output = false;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--into" => {
                let value = args.get(idx + 1).ok_or("--into requires a checkout path")?;
                if checkout.replace(std::path::PathBuf::from(value)).is_some() {
                    return Err("duplicate prune-worktrees option: --into".into());
                }
                idx += 2;
            }
            "--dry-run" => {
                dry_run = true;
                idx += 1;
            }
            "--apply" => {
                apply = true;
                idx += 1;
            }
            "--json" => {
                json_output = true;
                idx += 1;
            }
            option => return Err(format!("unexpected prune-worktrees option: {option}")),
        }
    }
    if dry_run && apply {
        return Err("prune-worktrees accepts either --dry-run or --apply, not both".into());
    }
    let checkout =
        checkout.map_or_else(|| env::current_dir().map_err(|error| error.to_string()), Ok)?;
    let environment: std::collections::HashMap<String, String> = env::vars().collect();
    let report = prune_worktrees(
        &checkout,
        PruneWorktreesOptions { apply },
        Some(&environment),
    )
    .map_err(|error| error.to_json_string())?;
    if json_output {
        println!("{}", report_to_json(&report));
    } else {
        println!("{}", format_prune_report_human(&report));
    }
    Ok(report.errors == 0)
}

fn run_cancel_worktree(args: &[String]) -> Result<bool, String> {
    let Some(target) = args.first().filter(|v| !v.starts_with('-')) else {
        return Err("cancel-worktree requires <WORKTREE_PATH>".into());
    };
    let mut checkout: Option<std::path::PathBuf> = None;
    let mut json_output = false;
    let mut idx = 1usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--into" => {
                let value = args.get(idx + 1).ok_or("--into requires a checkout path")?;
                if checkout.replace(std::path::PathBuf::from(value)).is_some() {
                    return Err("duplicate cancel-worktree option: --into".into());
                }
                idx += 2;
            }
            "--json" => {
                json_output = true;
                idx += 1;
            }
            option => return Err(format!("unexpected cancel-worktree option: {option}")),
        }
    }
    let checkout =
        checkout.map_or_else(|| env::current_dir().map_err(|error| error.to_string()), Ok)?;
    let managed_root = checkout.join("data/integration/worktrees");
    let reclaimed =
        reclaim_managed_integration_worktree(&checkout, &managed_root, Path::new(target))
            .map_err(|error| error.to_json_string())?;
    let payload = json!({
        "status": if reclaimed { "reclaimed" } else { "preserved" },
        "worktree": target,
        "reclaimed": reclaimed,
    });
    if json_output {
        println!("{payload}");
    } else if reclaimed {
        println!("Reclaimed settled integration worktree: {target}");
    } else {
        println!("Preserved integration worktree (active, dirty, unmerged, or outside managed root): {target}");
    }
    Ok(true)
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
        "deliver" | "drain-delivery" | "delivery-status" | "validate-delivery-manifest"
    ) {
        return match run_delivery_harness(args) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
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
    if args[0] == "wip-snapshot" {
        return match crate::wip_snapshot::parse_args(&args[1..])
            .and_then(|options| crate::wip_snapshot::snapshot(&options))
        {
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
    if args[0] == "wip-replay" {
        return match crate::wip_replay::parse_args(&args[1..])
            .and_then(|options| crate::wip_replay::replay(&options))
        {
            Ok((report, applied)) => {
                println!("{report}");
                if applied {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if args[0] == "prune-worktrees" {
        return match run_prune_worktrees(&args[1..]) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if args[0] == "cancel-worktree" {
        return match run_cancel_worktree(&args[1..]) {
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
