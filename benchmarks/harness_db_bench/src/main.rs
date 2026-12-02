//! CLI entrypoint for the reproducible `harness_db_bench` head-to-head benchmark suite.
//!
//! ## Usage
//! ```bash
//! cargo run --offline --release --manifest-path benchmarks/harness_db_bench/Cargo.toml -- \
//!   --output benchmarks/harness_db_bench/results.json \
//!   --markdown benchmarks/harness_db_bench/RESULTS.md
//! ```
//!
//! Pass `--quick` for a compact smoke run. Internal `--crash-child <db_path> <ready_file>`
//! is spawned automatically by Benchmark 4 to verify real OS `SIGKILL` crash frontier recovery.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use harness_db_bench::benches::{run_all_benchmarks, run_sigkill_crash_child, BenchScale};
use harness_db_bench::report::render_markdown;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();

    // Internal real child-process worker mode for Benchmark 4 (SIGKILL recovery).
    if args.get(1).map(String::as_str) == Some("--crash-child") {
        if args.len() < 4 {
            eprintln!("usage: harness_db_bench --crash-child <db_path> <ready_file>");
            return ExitCode::from(2);
        }
        let db_path = PathBuf::from(&args[2]);
        let ready_file = PathBuf::from(&args[3]);
        if let Err(err) = run_sigkill_crash_child(&db_path, &ready_file) {
            eprintln!("crash-child error: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    let mut output_json: Option<PathBuf> = None;
    let mut output_md: Option<PathBuf> = None;
    let mut render_from: Option<PathBuf> = None;
    let mut quick = false;

    let mut idx = 1usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--output" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    eprintln!("--output requires a file path");
                    return ExitCode::from(2);
                };
                output_json = Some(PathBuf::from(val));
            }
            "--markdown" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    eprintln!("--markdown requires a file path");
                    return ExitCode::from(2);
                };
                output_md = Some(PathBuf::from(val));
            }
            "--render-from" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    eprintln!("--render-from requires a results.json path");
                    return ExitCode::from(2);
                };
                render_from = Some(PathBuf::from(val));
            }
            "--quick" => {
                quick = true;
            }
            "--help" | "-h" => {
                println!(
                    "harness_db_bench [--output results.json] [--markdown RESULTS.md] [--render-from results.json] [--quick]"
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

    let report = if let Some(ref src_json) = render_from {
        let raw = match fs::read_to_string(src_json) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("failed to read {}: {err}", src_json.display());
                return ExitCode::from(1);
            }
        };
        match serde_json::from_str(&raw) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("failed to parse {}: {err}", src_json.display());
                return ExitCode::from(1);
            }
        }
    } else {
        let scale = if quick {
            BenchScale::QUICK
        } else {
            BenchScale::FULL
        };

        match run_all_benchmarks(scale) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("benchmark suite failed: {err}");
                return ExitCode::from(1);
            }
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
        eprintln!("[bench] Wrote JSON results to {}", json_path.display());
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
        eprintln!("[bench] Wrote Markdown report to {}", md_path.display());
    }

    if output_json.is_none() && output_md.is_none() {
        println!("{md_text}");
    }

    ExitCode::SUCCESS
}
