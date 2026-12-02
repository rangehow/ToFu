//! CLI entrypoint for the `agent_e2e_eval` end-to-end multi-branch Agent Harness evaluation suite.
//!
//! ## Usage
//! ```bash
//! cargo run --offline --release --manifest-path benchmarks/agent_e2e_eval/Cargo.toml -- \
//!   --tmpfs-root /dev/shm \
//!   --disk-root "${TMPDIR:-/tmp}" \
//!   --output benchmarks/agent_e2e_eval/results.json \
//!   --markdown benchmarks/agent_e2e_eval/E2E_EVAL.md
//! ```
//!
//! Pass `--quick` for a fast CI smoke evaluation, or `--single-root <dir>` to evaluate
//! one storage tier. Internal `--crash-child` mode is spawned automatically by Scenario B
//! to inject real OS `SIGKILL` (`kill -9`) faults.

#![deny(unsafe_code)]

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use agent_e2e_eval::crash_eval::run_crash_child;
use agent_e2e_eval::orchestrator::EvalScale;
use agent_e2e_eval::report::{render_markdown, run_tier_evaluation, AgentE2eEvalReport};
use agent_e2e_eval::EnvironmentInfo;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();

    // Internal real child-process worker mode for Scenario B (real OS SIGKILL crash tests).
    if args.get(1).map(String::as_str) == Some("--crash-child") {
        if args.len() < 7 {
            eprintln!(
                "usage: agent_e2e_eval --crash-child <mode> <store_dir> <ready_file> <crash_at|complete> <total_steps>"
            );
            return ExitCode::from(2);
        }
        let mode = &args[2];
        let store_dir = PathBuf::from(&args[3]);
        let ready_file = PathBuf::from(&args[4]);
        let crash_at: Option<usize> = if args[5] == "complete" {
            None
        } else {
            match args[5].parse::<usize>() {
                Ok(v) => Some(v),
                Err(err) => {
                    eprintln!("invalid crash_at '{}': {err}", args[5]);
                    return ExitCode::from(2);
                }
            }
        };
        let total_steps: usize = match args[6].parse::<usize>() {
            Ok(v) => v,
            Err(err) => {
                eprintln!("invalid total_steps '{}': {err}", args[6]);
                return ExitCode::from(2);
            }
        };
        if let Err(err) = run_crash_child(mode, &store_dir, &ready_file, crash_at, total_steps) {
            eprintln!("crash-child error ({mode}): {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    let mut tmpfs_root: Option<PathBuf> = None;
    let mut disk_root: Option<PathBuf> = None;
    let mut single_root: Option<PathBuf> = None;
    let mut output_json: Option<PathBuf> = None;
    let mut output_md: Option<PathBuf> = None;
    let mut render_from: Option<PathBuf> = None;
    let mut quick = false;

    let mut idx = 1usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--tmpfs-root" => {
                idx += 1;
                let Some(v) = args.get(idx) else {
                    eprintln!("--tmpfs-root requires a directory path");
                    return ExitCode::from(2);
                };
                tmpfs_root = Some(PathBuf::from(v));
            }
            "--disk-root" => {
                idx += 1;
                let Some(v) = args.get(idx) else {
                    eprintln!("--disk-root requires a directory path");
                    return ExitCode::from(2);
                };
                disk_root = Some(PathBuf::from(v));
            }
            "--single-root" => {
                idx += 1;
                let Some(v) = args.get(idx) else {
                    eprintln!("--single-root requires a directory path");
                    return ExitCode::from(2);
                };
                single_root = Some(PathBuf::from(v));
            }
            "--output" => {
                idx += 1;
                let Some(v) = args.get(idx) else {
                    eprintln!("--output requires a file path");
                    return ExitCode::from(2);
                };
                output_json = Some(PathBuf::from(v));
            }
            "--markdown" => {
                idx += 1;
                let Some(v) = args.get(idx) else {
                    eprintln!("--markdown requires a file path");
                    return ExitCode::from(2);
                };
                output_md = Some(PathBuf::from(v));
            }
            "--render-from" => {
                idx += 1;
                let Some(v) = args.get(idx) else {
                    eprintln!("--render-from requires a results.json path");
                    return ExitCode::from(2);
                };
                render_from = Some(PathBuf::from(v));
            }
            "--quick" => {
                quick = true;
            }
            "--help" | "-h" => {
                println!(
                    "agent_e2e_eval [--tmpfs-root /dev/shm] [--disk-root $TMPDIR] [--single-root dir] [--quick] [--output results.json] [--markdown E2E_EVAL.md] [--render-from results.json]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        idx += 1;
    }

    let report = if let Some(ref src) = render_from {
        let raw = match fs::read_to_string(src) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("failed to read {}: {err}", src.display());
                return ExitCode::from(1);
            }
        };
        match serde_json::from_str::<AgentE2eEvalReport>(&raw) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("failed to parse {}: {err}", src.display());
                return ExitCode::from(1);
            }
        }
    } else {
        let scale = if quick {
            EvalScale::QUICK
        } else {
            EvalScale::FULL
        };
        let worker_exe = match env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("failed to locate current_exe: {err}");
                return ExitCode::from(1);
            }
        };
        let environment = EnvironmentInfo::collect();

        // Build storage tier list: explicit --single-root, or explicit/default tmpfs + disk tiers.
        let mut tier_specs: Vec<(String, PathBuf)> = Vec::new();
        if let Some(sr) = single_root {
            tier_specs.push(("disk".to_string(), sr));
        } else {
            let default_tmpfs = PathBuf::from("/dev/shm");
            if let Some(tr) = tmpfs_root {
                tier_specs.push(("tmpfs".to_string(), tr));
            } else if !quick && default_tmpfs.is_dir() {
                tier_specs.push(("tmpfs".to_string(), default_tmpfs));
            }
            let dr = disk_root.unwrap_or_else(env::temp_dir);
            tier_specs.push(("disk".to_string(), dr));
        }

        let mut tiers = Vec::with_capacity(tier_specs.len());
        for (label, root) in tier_specs {
            match run_tier_evaluation(&label, &root, &worker_exe, scale) {
                Ok(tr) => tiers.push(tr),
                Err(err) => {
                    eprintln!("evaluation failed on tier '{label}' ({}): {err}", root.display());
                    return ExitCode::from(1);
                }
            }
        }

        AgentE2eEvalReport {
            environment,
            scale,
            tiers,
        }
    };

    let json_text = match serde_json::to_string_pretty(&report) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to serialize results JSON: {err}");
            return ExitCode::from(1);
        }
    };
    let md_text = render_markdown(&report);

    if let Some(ref json_path) = output_json {
        if let Some(parent) = json_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if let Err(err) = fs::write(json_path, format!("{json_text}\n")) {
            eprintln!("failed to write {}: {err}", json_path.display());
            return ExitCode::from(1);
        }
        eprintln!("[e2e] Wrote JSON results to {}", json_path.display());
    }

    if let Some(ref md_path) = output_md {
        if let Some(parent) = md_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if let Err(err) = fs::write(md_path, &md_text) {
            eprintln!("failed to write {}: {err}", md_path.display());
            return ExitCode::from(1);
        }
        eprintln!("[e2e] Wrote Markdown report to {}", md_path.display());
    }

    if output_json.is_none() && output_md.is_none() {
        println!("{md_text}");
    }

    ExitCode::SUCCESS
}
