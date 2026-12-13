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

#[derive(Debug, PartialEq, Eq)]
struct BenchArgs {
    json_out: Option<PathBuf>,
    profile_release: bool,
}

fn parse_args(args: &[String]) -> Result<BenchArgs, String> {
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
    Ok(BenchArgs {
        json_out,
        profile_release,
    })
}

fn cargo_bench_args(pkg: &str, test_name: &str, profile_release: bool) -> Vec<String> {
    let mut args = vec![
        "test".to_owned(),
        "--locked".to_owned(),
        "--offline".to_owned(),
    ];
    if profile_release {
        args.push("--release".to_owned());
    }
    args.extend([
        "-p".to_owned(),
        pkg.to_owned(),
        "--test".to_owned(),
        test_name.to_owned(),
        "--".to_owned(),
        "--nocapture".to_owned(),
    ]);
    args
}

fn parse_bench_records(stdout: &str, pkg: &str, test_name: &str) -> Result<Vec<Value>, String> {
    let mut records = Vec::new();
    for line in stdout.lines() {
        if let Some(raw) = line.strip_prefix("TOFU_BENCH_JSON:") {
            let parsed: Value = serde_json::from_str(raw.trim())
                .map_err(|e| format!("invalid TOFU_BENCH_JSON from {pkg}::{test_name}: {e}"))?;
            records.push(parsed);
        }
    }
    Ok(records)
}

fn render_markdown_report(records: &[Value]) -> String {
    let mut lines = vec![
        "# ToFu Pure-Rust Benchmark Report".to_owned(),
        String::new(),
        "| Suite | Benchmark | Key Metrics |".to_owned(),
        "|---|---|---|".to_owned(),
    ];
    for rec in records {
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
        lines.push(format!("| `{suite}` | `{bench}` | {} |", pairs.join(", ")));
    }
    lines.join("\n")
}

fn write_json_report(path: &Path, profile_release: bool, records: &[Value]) -> Result<(), String> {
    let doc = json!({
        "profile": if profile_release { "release" } else { "debug" },
        "results": records,
    });
    let rendered = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    fs::write(path, format!("{rendered}\n"))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let parsed = parse_args(args)?;

    let mut records: Vec<Value> = Vec::new();
    for &(pkg, test_name) in BENCH_TARGETS {
        let mut cmd = Command::new("cargo");
        cmd.args(cargo_bench_args(pkg, test_name, parsed.profile_release));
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
        records.extend(parse_bench_records(&stdout, pkg, test_name)?);
    }

    println!("{}", render_markdown_report(&records));

    if let Some(path) = parsed.json_out {
        write_json_report(&path, parsed.profile_release, &records)?;
        println!("\nWrote JSON report to {}", path.display());
    }

    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_bench_cli_arguments_and_profile_overrides() {
        assert_eq!(
            parse_args(&[]).unwrap(),
            BenchArgs {
                json_out: None,
                profile_release: true,
            }
        );
        assert_eq!(
            parse_args(&["--debug".into(), "--json".into(), "out/bench.json".into()]).unwrap(),
            BenchArgs {
                json_out: Some(PathBuf::from("out/bench.json")),
                profile_release: false,
            }
        );
        assert_eq!(
            parse_args(&["--debug".into(), "--release".into()]).unwrap(),
            BenchArgs {
                json_out: None,
                profile_release: true,
            }
        );
    }

    #[test]
    fn refuses_missing_json_path_and_unknown_flags_before_dispatching_cargo() {
        let dir = tempfile::tempdir().expect("tempdir");

        let missing_err = run(&["--json".into()], dir.path()).unwrap_err();
        assert_eq!(missing_err, "--json requires an output path");

        let unknown_err = run(&["--bogus".into()], dir.path()).unwrap_err();
        assert_eq!(
            unknown_err,
            "unknown bench argument \"--bogus\" (usage: tofu-xtask bench [--release|--debug] [--json PATH])"
        );
    }

    #[test]
    fn builds_offline_locked_cargo_bench_invocations() {
        assert_eq!(BENCH_TARGETS.len(), 4);
        assert_eq!(
            cargo_bench_args("tofu-db", "bench_suite", true),
            vec![
                "test",
                "--locked",
                "--offline",
                "--release",
                "-p",
                "tofu-db",
                "--test",
                "bench_suite",
                "--",
                "--nocapture",
            ]
        );
        assert_eq!(
            cargo_bench_args("tofu-db", "bench_suite", false),
            vec![
                "test",
                "--locked",
                "--offline",
                "-p",
                "tofu-db",
                "--test",
                "bench_suite",
                "--",
                "--nocapture",
            ]
        );
    }

    #[test]
    fn extracts_bench_json_records_and_refuses_corrupt_lines() {
        let stdout = "\
running 2 tests
test one ... ok
TOFU_BENCH_JSON:{\"suite\":\"tofu-db\",\"bench\":\"insert\",\"ops_per_sec\":1200}
noise line
TOFU_BENCH_JSON:  {\"suite\":\"tofu-db\",\"bench\":\"scan\",\"p99_ms\":1.5}
";
        let records = parse_bench_records(stdout, "tofu-db", "bench_suite").expect("valid records");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["bench"], "insert");
        assert_eq!(records[1]["p99_ms"], 1.5);

        let corrupt_err =
            parse_bench_records("TOFU_BENCH_JSON:{not-json}\n", "tofu-db", "bench_suite")
                .unwrap_err();
        assert!(
            corrupt_err.starts_with("invalid TOFU_BENCH_JSON from tofu-db::bench_suite:"),
            "unexpected error: {corrupt_err}"
        );
    }

    #[test]
    fn renders_markdown_summary_and_writes_json_artifact() {
        let records = vec![
            json!({"suite": "tofu-db", "bench": "put", "p50_us": 42}),
            json!({"ops": 10}),
        ];
        let md = render_markdown_report(&records);
        assert!(md.contains("| `tofu-db` | `put` | p50_us=42 |"), "{md}");
        assert!(md.contains("| `unknown` | `unknown` | ops=10 |"), "{md}");

        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("report.json");
        write_json_report(&out_path, false, &records).expect("write report");
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(&out_path).unwrap()).expect("valid json");
        assert_eq!(saved["profile"], "debug");
        assert_eq!(saved["results"], json!(records));

        let missing_dir = dir.path().join("missing/report.json");
        let write_err = write_json_report(&missing_dir, true, &records).unwrap_err();
        assert!(
            write_err.starts_with("failed to write "),
            "unexpected write error: {write_err}"
        );
    }
}
