//! Build Cargo test targets once via `--no-run --message-format=json` and
//! execute the resulting test binaries concurrently.
//!
//! Standard `cargo test` compiles crates in parallel but executes each crate's
//! lib/bin/integration test binary strictly one after another, leaving most
//! cores idle on workspaces with many small `tests/*.rs` suites. This runner
//! preserves `cargo test` semantics (`CARGO_MANIFEST_DIR`, crate working
//! directory, `CARGO_BIN_EXE_*`, `--no-fail-fast`, and pass-through `--`
//! libtest arguments) without introducing any concurrency cap or third-party
//! runner dependency.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestBinary {
    label: String,
    executable: PathBuf,
    manifest_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BuildPlan {
    binaries: Vec<TestBinary>,
    bin_exes: BTreeMap<String, PathBuf>,
}

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let (cargo_args, test_args) = split_pass_through(args);
    if cargo_args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!(
            "usage: tofu-xtask test-parallel [cargo test args...] [-- <libtest args...>]\n\
             Compiles test binaries with `cargo test --locked --offline --no-run` and runs\n\
             every produced test executable concurrently with --no-fail-fast reporting."
        );
        return Ok(ExitCode::SUCCESS);
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(&cargo);
    build
        .current_dir(root)
        .args([
            "test",
            "--locked",
            "--offline",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .args(cargo_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let output = build
        .output()
        .map_err(|error| format!("could not start cargo test --no-run: {error}"))?;
    if !output.status.success() {
        return Ok(ExitCode::from(
            output
                .status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(1),
        ));
    }

    let plan = parse_build_messages(&output.stdout)?;
    if plan.binaries.is_empty() {
        println!("test-parallel: no test executables produced");
        return Ok(ExitCode::SUCCESS);
    }

    let total = plan.binaries.len();
    let started = Instant::now();
    let output_lock = Mutex::new(());

    struct BinaryOutcome {
        label: String,
        ok: bool,
        status_code: Option<i32>,
        elapsed: Duration,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    let outcomes: Vec<BinaryOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = plan
            .binaries
            .iter()
            .map(|binary| {
                let bin_exes = &plan.bin_exes;
                let output_lock = &output_lock;
                scope.spawn(move || {
                    let begin = Instant::now();
                    let mut cmd = Command::new(&binary.executable);
                    cmd.current_dir(&binary.manifest_dir)
                        .env("CARGO_MANIFEST_DIR", &binary.manifest_dir)
                        .args(test_args)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    for (name, path) in bin_exes {
                        cmd.env(format!("CARGO_BIN_EXE_{name}"), path);
                    }
                    let outcome = match cmd.output() {
                        Ok(result) => BinaryOutcome {
                            label: binary.label.clone(),
                            ok: result.status.success(),
                            status_code: result.status.code(),
                            elapsed: begin.elapsed(),
                            stdout: result.stdout,
                            stderr: result.stderr,
                        },
                        Err(error) => BinaryOutcome {
                            label: binary.label.clone(),
                            ok: false,
                            status_code: None,
                            elapsed: begin.elapsed(),
                            stdout: Vec::new(),
                            stderr: format!(
                                "failed to spawn {}: {error}\n",
                                binary.executable.display()
                            )
                            .into_bytes(),
                        },
                    };
                    let _guard = output_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let tag = if outcome.ok { "ok  " } else { "FAIL" };
                    println!(
                        "  [{tag}] {:<56} ({:.2}s)",
                        outcome.label,
                        outcome.elapsed.as_secs_f64()
                    );
                    outcome
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| BinaryOutcome {
                    label: "<panicked>".into(),
                    ok: false,
                    status_code: None,
                    elapsed: Duration::ZERO,
                    stdout: Vec::new(),
                    stderr: b"test-parallel worker thread panicked\n".to_vec(),
                })
            })
            .collect()
    });

    let failed: Vec<&BinaryOutcome> = outcomes.iter().filter(|o| !o.ok).collect();
    if !failed.is_empty() {
        let mut stderr = io::stderr().lock();
        for item in &failed {
            let _ = writeln!(
                stderr,
                "\n=== FAILED {} (exit={:?}, {:.2}s) ===",
                item.label,
                item.status_code,
                item.elapsed.as_secs_f64()
            );
            if !item.stdout.is_empty() {
                let _ = stderr.write_all(&item.stdout);
            }
            if !item.stderr.is_empty() {
                let _ = stderr.write_all(&item.stderr);
            }
        }
    }

    println!(
        "test-parallel: {} passed, {} failed across {total} test binaries in {:.2}s",
        total - failed.len(),
        failed.len(),
        started.elapsed().as_secs_f64()
    );
    if failed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn split_pass_through(args: &[String]) -> (&[String], &[String]) {
    if let Some(pos) = args.iter().position(|arg| arg == "--") {
        (&args[..pos], &args[pos + 1..])
    } else {
        (args, &[])
    }
}

fn parse_build_messages(stdout: &[u8]) -> Result<BuildPlan, String> {
    let text = std::str::from_utf8(stdout)
        .map_err(|error| format!("cargo JSON output was not UTF-8: {error}"))?;
    let mut binaries = Vec::new();
    let mut seen_execs = HashSet::new();
    let mut bin_exes = BTreeMap::new();

    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if item.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let Some(executable) = item
            .get("executable")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let is_test = item
            .pointer("/profile/test")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let target_name = item
            .pointer("/target/name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let target_kinds: Vec<&str> = item
            .pointer("/target/kind")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        if !is_test {
            if target_kinds.contains(&"bin") {
                bin_exes.insert(target_name.to_owned(), PathBuf::from(executable));
            }
            continue;
        }
        let exec_path = PathBuf::from(executable);
        if !seen_execs.insert(exec_path.clone()) {
            continue;
        }
        let manifest_dir = item
            .get("manifest_path")
            .and_then(Value::as_str)
            .and_then(|path| Path::new(path).parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let pkg_name = manifest_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("crate");
        let kind = target_kinds.first().copied().unwrap_or("test");
        let label = if kind == "lib" {
            format!("{pkg_name}::lib")
        } else {
            format!("{pkg_name}::{target_name} ({kind})")
        };
        binaries.push(TestBinary {
            label,
            executable: exec_path,
            manifest_dir,
        });
    }

    Ok(BuildPlan { binaries, bin_exes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_cargo_and_libtest_arguments_around_double_dash() {
        let args: Vec<String> = vec!["-p", "tofu-project", "--", "--nocapture", "landing"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (cargo, test) = split_pass_through(&args);
        assert_eq!(cargo, ["-p", "tofu-project"]);
        assert_eq!(test, ["--nocapture", "landing"]);

        let plain: Vec<String> = vec!["-p", "tofu-sql-authority"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (cargo, test) = split_pass_through(&plain);
        assert_eq!(cargo, ["-p", "tofu-sql-authority"]);
        assert!(test.is_empty());
    }

    #[test]
    fn parses_test_executables_and_bin_exes_from_cargo_json() {
        let stream = concat!(
            "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"tofu-sql-authority\",\"kind\":[\"bin\"]},\"profile\":{\"test\":false},\"executable\":\"/repo/target/debug/tofu-sql-authority\"}\n",
            "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"tofu_sql_authority\",\"kind\":[\"lib\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/tofu_sql_authority-111\"}\n",
            "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"pg_wire_v3\",\"kind\":[\"test\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/pg_wire_v3-222\"}\n",
            "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"pg_wire_v3\",\"kind\":[\"test\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/pg_wire_v3-222\"}\n",
            "{\"reason\":\"build-finished\",\"success\":true}\n"
        );
        let plan = parse_build_messages(stream.as_bytes()).unwrap();
        assert_eq!(
            plan.bin_exes.get("tofu-sql-authority"),
            Some(&PathBuf::from("/repo/target/debug/tofu-sql-authority"))
        );
        assert_eq!(plan.binaries.len(), 2);
        assert_eq!(plan.binaries[0].label, "tofu-sql-authority::lib");
        assert_eq!(
            plan.binaries[0].manifest_dir,
            PathBuf::from("/repo/packages/tofu-sql-authority")
        );
        assert_eq!(
            plan.binaries[1].label,
            "tofu-sql-authority::pg_wire_v3 (test)"
        );
    }
}
