//! Pure-Rust reproducible benchmark suite runner (`tofu-xtask bench`).
//!
//! Runs the workspace's four pure-Rust benchmark test harnesses in `--release`
//! mode (`--locked --offline -- --nocapture`), collects their structured
//! `TOFU_BENCH_JSON:{...}` records, and prints a reproducible Markdown summary
//! (with optional `--json PATH` artifact export). Keeps `tofu-xtask` a strict
//! leaf crate with zero first-party library dependencies.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::{json, Value};

const BENCH_TARGETS: &[(&str, &str)] = &[
    ("tofu-harness-index", "bench_suite"),
    ("tofu-db", "bench_suite"),
    ("tofu-project", "bench_suite"),
    ("tofu-core-rs", "bench_suite"),
];

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let mut json_out: Option<PathBuf> = None;
    let mut profile_release = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| "--json requires an output path".to_owned())?;
                json_out = Some(PathBuf::from(path));
            }
            "--debug" => {
                profile_release = false;
            }
            "--release" => {
                profile_release = true;
            }
            other => {
                return Err(format!(
                    "unknown bench argument {other:?} (usage: tofu-xtask bench [--release|--debug] [--json PATH])"
                ));
            }
        }
        i += 1;
    }

    let mut records: Vec<Value> = Vec::new();
    for &(pkg, test_name) in BENCH_TARGETS {
        let mut cmd = Command::new("cargo");
        cmd.arg("test").arg("--locked").arg("--offline");
        if profile_release {
            cmd.arg("--release");
        }
        cmd.args(["-p", pkg, "--test", test_name, "--", "--nocapture"]);
        cmd.current_dir(root);
        let output = cmd
            .output()
            .map_err(|e| format!("failed to run benchmark {pkg}::{test_name}: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(format!(
                "benchmark {pkg}::{test_name} failed (status {}):\n{stdout}\n{stderr}",
                output.status
            ));
        }
        for line in stdout.lines() {
            if let Some(raw) = line.strip_prefix("TOFU_BENCH_JSON:") {
                let parsed: Value = serde_json::from_str(raw.trim())
                    .map_err(|e| format!("invalid TOFU_BENCH_JSON from {pkg}::{test_name}: {e}"))?;
                records.push(parsed);
            }
        }
    }

    println!("# ToFu Pure-Rust Benchmark Report");
    println!();
    println!("| Suite | Benchmark | Key Metrics |");
    println!("|---|---|---|");
    for rec in &records {
        let suite = rec["suite"].as_str().unwrap_or("unknown");
        let bench = rec["bench"].as_str().unwrap_or("unknown");
        let mut pairs = Vec::new();
        if let Some(obj) = rec.as_object() {
            for (k, v) in obj {
                if k == "suite" || k == "bench" {
                    continue;
                }
                pairs.push(format!("{k}={v}"));
            }
        }
        println!("| `{suite}` | `{bench}` | {} |", pairs.join(", "));
    }

    if let Some(path) = json_out {
        let doc = json!({
            "profile": if profile_release { "release" } else { "debug" },
            "results": records,
        });
        let rendered = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        fs::write(&path, format!("{rendered}\n"))
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        println!("\nWrote JSON report to {}", path.display());
    }

    Ok(ExitCode::SUCCESS)
}
