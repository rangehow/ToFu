//! Stream Cargo test targets via `--no-run --message-format=json` and execute
//! every produced test binary concurrently as soon as it links.
//!
//! Standard `cargo test` compiles crates in parallel but waits for the whole
//! build before running test binaries strictly one after another, leaving most
//! cores idle and serializing `fsync`-heavy tests on disk-backed `$TMPDIR`.
//! This runner preserves `cargo test` semantics (`CARGO_MANIFEST_DIR`, crate
//! working directory, `CARGO_BIN_EXE_*`, `--no-fail-fast`, and pass-through
//! `--` libtest arguments) while:
//! - streaming each test executable onto worker threads as soon as Cargo emits
//!   its `compiler-artifact` line;
//! - pipelining multiple Cargo build groups separated by `--then` (so a second
//!   feature-isolated group such as `-p tofu-db` compiles while the first
//!   group's tests execute); and
//! - placing ephemeral test scratch under a private Linux `/dev/shm` `tmpfs`
//!   directory when available (keeping `CARGO_TARGET_DIR` off `/dev/shm` and
//!   automatically running `tofu-db::lib`'s `fastpath::` tests on the caller's
//!   real-disk `$TMPDIR` because native fastpath rejects `tmpfs` by design).

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

static RAM_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestBinary {
    pkg_name: String,
    kind: String,
    label: String,
    executable: PathBuf,
    manifest_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArtifactEvent {
    Bin { name: String, executable: PathBuf },
    Test(TestBinary),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedArgs {
    help: bool,
    with_server_test_authority: bool,
    groups: Vec<Vec<String>>,
    test_args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestInvocation {
    label: String,
    executable: PathBuf,
    manifest_dir: PathBuf,
    use_ram_tmp: bool,
    extra_args: Vec<String>,
}

struct BinaryOutcome {
    label: String,
    ok: bool,
    status_code: Option<i32>,
    elapsed: Duration,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct RamTempDir {
    path: PathBuf,
    under_dev: bool,
}

impl Drop for RamTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let parsed = parse_cli_args(args)?;
    if parsed.help {
        println!(
            "usage: tofu-xtask test-parallel [--with-server-test-authority] \
             [cargo test args...] [--then <cargo test args...>] [-- <libtest args...>]\n\
             Streams test binaries from `cargo test --locked --offline --no-run` and runs\n\
             every produced test executable concurrently with --no-fail-fast reporting."
        );
        return Ok(ExitCode::SUCCESS);
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let ram_tmp = create_ram_temp_dir();
    let started = Instant::now();
    let output_lock = Mutex::new(());
    let mut cert_bin = std::env::var_os("TOFUDB_CERTIFICATION_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let mut seen_execs: HashSet<PathBuf> = HashSet::new();
    let mut bin_exes: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut invocation_seq = 0usize;
    let mut build_failure: Option<ExitCode> = None;

    let outcomes: Vec<BinaryOutcome> =
        std::thread::scope(|scope| -> Result<Vec<BinaryOutcome>, String> {
            let mut handles = Vec::new();
            for group_args in &parsed.groups {
                if parsed.with_server_test_authority
                    && cert_bin.is_none()
                    && !group_builds_tofu_db_only(group_args)
                {
                    cert_bin = Some(crate::native_proof::server_test_authority(root)?);
                }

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
                    .args(group_args)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit());
                let mut child = build
                    .spawn()
                    .map_err(|error| format!("could not start cargo test --no-run: {error}"))?;
                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| "cargo test --no-run did not expose stdout pipe".to_owned())?;
                let reader = BufReader::new(stdout);
                let mut pending_integration: Vec<TestBinary> = Vec::new();
                for line_res in reader.lines() {
                    let line = line_res
                        .map_err(|error| format!("reading cargo JSON output failed: {error}"))?;
                    let Some(event) = parse_artifact_line(&line) else {
                        continue;
                    };
                    match event {
                        ArtifactEvent::Bin { name, executable } => {
                            if name == "tofu-db"
                                && parsed.with_server_test_authority
                                && cert_bin.is_none()
                            {
                                cert_bin = Some(executable.clone());
                            }
                            bin_exes.insert(name, executable);
                        }
                        ArtifactEvent::Test(binary) => {
                            if !seen_execs.insert(binary.executable.clone()) {
                                continue;
                            }
                            if is_lib_kind(&binary.kind) {
                                // Library unit tests do not depend on `CARGO_BIN_EXE_*`;
                                // start them immediately while Cargo links remaining targets.
                                spawn_binary_invocations(
                                    scope,
                                    &binary,
                                    &parsed.test_args,
                                    ram_tmp.as_ref(),
                                    &bin_exes,
                                    cert_bin.as_deref(),
                                    &output_lock,
                                    &mut invocation_seq,
                                    &mut handles,
                                );
                            } else {
                                // Integration/bin tests may exec `CARGO_BIN_EXE_*` binaries
                                // compiled in parallel with the test target; launch them once
                                // this Cargo group finishes linking all binaries.
                                pending_integration.push(binary);
                            }
                        }
                    }
                }
                let status = child
                    .wait()
                    .map_err(|error| format!("waiting for cargo test --no-run failed: {error}"))?;
                if !status.success() {
                    build_failure = Some(ExitCode::from(
                        status
                            .code()
                            .and_then(|code| u8::try_from(code).ok())
                            .unwrap_or(1),
                    ));
                    break;
                }
                for binary in pending_integration {
                    spawn_binary_invocations(
                        scope,
                        &binary,
                        &parsed.test_args,
                        ram_tmp.as_ref(),
                        &bin_exes,
                        cert_bin.as_deref(),
                        &output_lock,
                        &mut invocation_seq,
                        &mut handles,
                    );
                }
            }

            let collected = handles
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
                .collect();
            Ok(collected)
        })?;

    if let Some(code) = build_failure {
        return Ok(code);
    }

    if outcomes.is_empty() {
        println!("test-parallel: no test executables produced");
        return Ok(ExitCode::SUCCESS);
    }

    let total = outcomes.len();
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

    let scratch_mode = match &ram_tmp {
        Some(guard) => format!(
            "tmpfs={}",
            guard
                .path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| guard.path.display().to_string())
        ),
        None => "disk-tmpdir".to_owned(),
    };
    println!(
        "test-parallel: {} passed, {} failed across {total} test runs in {:.2}s ({scratch_mode})",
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

#[allow(clippy::too_many_arguments)]
fn spawn_binary_invocations<'scope, 'env>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    binary: &TestBinary,
    test_args: &'env [String],
    ram_tmp: Option<&RamTempDir>,
    bin_exes: &BTreeMap<String, PathBuf>,
    cert_bin: Option<&Path>,
    output_lock: &'env Mutex<()>,
    invocation_seq: &mut usize,
    handles: &mut Vec<std::thread::ScopedJoinHandle<'scope, BinaryOutcome>>,
) {
    let invocations = plan_invocations(
        binary,
        test_args,
        ram_tmp.is_some(),
        ram_tmp.is_some_and(|guard| guard.under_dev),
    );
    let bin_snapshot = bin_exes.clone();
    let cert_snapshot = cert_bin.map(Path::to_path_buf);
    for invocation in invocations {
        let seq = *invocation_seq;
        *invocation_seq += 1;
        let ram_sub = if invocation.use_ram_tmp {
            ram_tmp.and_then(|guard| {
                let dir = guard.path.join(format!("b{seq}"));
                std::fs::create_dir(&dir).ok().map(|()| dir)
            })
        } else {
            None
        };
        let bin_env = bin_snapshot.clone();
        let cert_env = cert_snapshot.clone();
        handles.push(scope.spawn(move || {
            execute_invocation(
                &invocation,
                test_args,
                &bin_env,
                cert_env.as_deref(),
                ram_sub.as_deref(),
                output_lock,
            )
        }));
    }
}

fn is_lib_kind(kind: &str) -> bool {
    matches!(
        kind,
        "lib" | "rlib" | "cdylib" | "dylib" | "staticlib" | "proc-macro"
    )
}

fn execute_invocation(
    invocation: &TestInvocation,
    test_args: &[String],
    bin_exes: &BTreeMap<String, PathBuf>,
    cert_bin: Option<&Path>,
    ram_tmpdir: Option<&Path>,
    output_lock: &Mutex<()>,
) -> BinaryOutcome {
    let begin = Instant::now();
    let mut cmd = Command::new(&invocation.executable);
    cmd.current_dir(&invocation.manifest_dir)
        .env("CARGO_MANIFEST_DIR", &invocation.manifest_dir)
        .args(&invocation.extra_args)
        .args(test_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = ram_tmpdir {
        cmd.env("TMPDIR", dir).env("TEMP", dir).env("TMP", dir);
    }
    if let Some(path) = cert_bin {
        cmd.env("TOFUDB_CERTIFICATION_BIN", path);
    }
    for (name, path) in bin_exes {
        cmd.env(format!("CARGO_BIN_EXE_{name}"), path);
    }
    let outcome = match cmd.output() {
        Ok(result) => BinaryOutcome {
            label: invocation.label.clone(),
            ok: result.status.success(),
            status_code: result.status.code(),
            elapsed: begin.elapsed(),
            stdout: result.stdout,
            stderr: result.stderr,
        },
        Err(error) => BinaryOutcome {
            label: invocation.label.clone(),
            ok: false,
            status_code: None,
            elapsed: begin.elapsed(),
            stdout: Vec::new(),
            stderr: format!(
                "failed to spawn {}: {error}\n",
                invocation.executable.display()
            )
            .into_bytes(),
        },
    };
    if let Some(dir) = ram_tmpdir {
        let _ = std::fs::remove_dir_all(dir);
    }
    let _guard = output_lock.lock().unwrap_or_else(|e| e.into_inner());
    let tag = if outcome.ok { "ok  " } else { "FAIL" };
    println!(
        "  [{tag}] {:<56} ({:.2}s)",
        outcome.label,
        outcome.elapsed.as_secs_f64()
    );
    outcome
}

fn parse_cli_args(args: &[String]) -> Result<ParsedArgs, String> {
    let (before_dd, test_args) = if let Some(pos) = args.iter().position(|arg| arg == "--") {
        (&args[..pos], args[pos + 1..].to_vec())
    } else {
        (args, Vec::new())
    };
    if before_dd
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return Ok(ParsedArgs {
            help: true,
            with_server_test_authority: false,
            groups: Vec::new(),
            test_args,
        });
    }

    let mut with_server_test_authority = false;
    let mut groups: Vec<Vec<String>> = vec![Vec::new()];
    for arg in before_dd {
        match arg.as_str() {
            "--with-server-test-authority" => with_server_test_authority = true,
            "--then" => {
                if groups.last().is_some_and(Vec::is_empty) {
                    return Err("test-parallel: empty cargo group before --then".into());
                }
                groups.push(Vec::new());
            }
            _ => groups
                .last_mut()
                .expect("non-empty groups")
                .push(arg.clone()),
        }
    }
    if groups.len() > 1 && groups.last().is_some_and(Vec::is_empty) {
        return Err("test-parallel: trailing --then without cargo arguments".into());
    }
    Ok(ParsedArgs {
        help: false,
        with_server_test_authority,
        groups,
        test_args,
    })
}

fn group_builds_tofu_db_only(group_args: &[String]) -> bool {
    let mut saw_tofu_db = false;
    let mut iter = group_args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--workspace" => return false,
            "-p" | "--package" => match iter.next().map(String::as_str) {
                Some("tofu-db") => saw_tofu_db = true,
                _ => return false,
            },
            other if other.starts_with("--package=") => {
                if other == "--package=tofu-db" {
                    saw_tofu_db = true;
                } else {
                    return false;
                }
            }
            _ => {}
        }
    }
    saw_tofu_db
}

fn has_positional_test_filter(test_args: &[String]) -> bool {
    let mut skip_next = false;
    for arg in test_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--skip"
                | "--test-threads"
                | "--format"
                | "--color"
                | "--logfile"
                | "--shuffle-seed"
                | "-Z"
        ) {
            skip_next = true;
            continue;
        }
        if !arg.starts_with('-') {
            return true;
        }
    }
    false
}

fn plan_invocations(
    binary: &TestBinary,
    test_args: &[String],
    has_ram_tmp: bool,
    ram_under_dev: bool,
) -> Vec<TestInvocation> {
    if !has_ram_tmp {
        return vec![TestInvocation {
            label: binary.label.clone(),
            executable: binary.executable.clone(),
            manifest_dir: binary.manifest_dir.clone(),
            use_ram_tmp: false,
            extra_args: Vec::new(),
        }];
    }
    if ram_under_dev && binary.label.contains("::native_routes_wave5 ") {
        // Project folder-creation routes deliberately reject paths under `/dev`.
        // When the tmpfs fallback lives under `/dev/shm`, keep this suite on the
        // caller's non-`/dev` `$TMPDIR`.
        return vec![TestInvocation {
            label: format!("{} (disk)", binary.label),
            executable: binary.executable.clone(),
            manifest_dir: binary.manifest_dir.clone(),
            use_ram_tmp: false,
            extra_args: Vec::new(),
        }];
    }
    if binary.pkg_name == "tofu-db" && is_lib_kind(&binary.kind) {
        // `tofu-db` native fastpath deliberately refuses `tmpfs` mounts to
        // preserve real durability certification (`packages/tofu-db/AGENTS.md`).
        // Split `fastpath::` onto the caller's real-disk `$TMPDIR` when running
        // the unfiltered unit suite; fall back to real disk for explicit
        // filters so any filter matching a `fastpath::` test still succeeds.
        if has_positional_test_filter(test_args) {
            return vec![TestInvocation {
                label: format!("{} (disk)", binary.label),
                executable: binary.executable.clone(),
                manifest_dir: binary.manifest_dir.clone(),
                use_ram_tmp: false,
                extra_args: Vec::new(),
            }];
        }
        return vec![
            TestInvocation {
                label: binary.label.clone(),
                executable: binary.executable.clone(),
                manifest_dir: binary.manifest_dir.clone(),
                use_ram_tmp: true,
                extra_args: vec!["--skip".to_owned(), "fastpath::".to_owned()],
            },
            TestInvocation {
                label: "tofu-db::lib::fastpath (disk)".to_owned(),
                executable: binary.executable.clone(),
                manifest_dir: binary.manifest_dir.clone(),
                use_ram_tmp: false,
                extra_args: vec!["fastpath::".to_owned()],
            },
        ];
    }
    vec![TestInvocation {
        label: binary.label.clone(),
        executable: binary.executable.clone(),
        manifest_dir: binary.manifest_dir.clone(),
        use_ram_tmp: true,
        extra_args: Vec::new(),
    }]
}

fn parse_artifact_line(line: &str) -> Option<ArtifactEvent> {
    if line.trim().is_empty() {
        return None;
    }
    let item: Value = serde_json::from_str(line).ok()?;
    if item.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
        return None;
    }
    let executable = item
        .get("executable")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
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
        return target_kinds.contains(&"bin").then(|| ArtifactEvent::Bin {
            name: target_name.to_owned(),
            executable: PathBuf::from(executable),
        });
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
        .unwrap_or("crate")
        .to_owned();
    let kind = target_kinds.first().copied().unwrap_or("test").to_owned();
    let label = if is_lib_kind(&kind) {
        format!("{pkg_name}::lib")
    } else {
        format!("{pkg_name}::{target_name} ({kind})")
    };
    Some(ArtifactEvent::Test(TestBinary {
        pkg_name,
        kind,
        label,
        executable: PathBuf::from(executable),
        manifest_dir,
    }))
}

#[cfg(target_os = "linux")]
fn mountinfo_has_rw_tmpfs(mountinfo: &str, target_mount: &str) -> bool {
    let mut matched = false;
    for line in mountinfo.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let mut prefix = before.split_whitespace();
        let mount_point = prefix.nth(4);
        let mount_opts = prefix.next();
        if mount_point != Some(target_mount) {
            continue;
        }
        let fs_type = after.split_whitespace().next();
        let is_rw = mount_opts.is_some_and(|opts| opts.split(',').any(|opt| opt == "rw"));
        matched = fs_type == Some("tmpfs") && is_rw;
    }
    matched
}

#[cfg(target_os = "linux")]
fn select_ram_tmpfs_root(
    mountinfo: &str,
    xdg_runtime_dir: Option<&str>,
) -> Option<(PathBuf, bool)> {
    // Prefer a writable `tmpfs` outside `/dev` (such as `$XDG_RUNTIME_DIR` ->
    // `/run/user/<uid>`) so routes that forbid `/dev` as a system prefix still
    // run on RAM tmpfs; fall back to `/dev/shm` on headless/CI hosts.
    if let Some(dir) = xdg_runtime_dir
        .map(str::trim)
        .filter(|dir| !dir.is_empty() && dir.starts_with('/') && !dir.starts_with("/dev"))
    {
        let normalized = dir.trim_end_matches('/');
        if !normalized.is_empty() && mountinfo_has_rw_tmpfs(mountinfo, normalized) {
            return Some((PathBuf::from(normalized), false));
        }
    }
    if mountinfo_has_rw_tmpfs(mountinfo, "/dev/shm") {
        return Some((PathBuf::from("/dev/shm"), true));
    }
    None
}

#[cfg(target_os = "linux")]
fn create_ram_temp_dir() -> Option<RamTempDir> {
    use std::os::unix::fs::DirBuilderExt;

    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    let (base, under_dev) = select_ram_tmpfs_root(&mountinfo, xdg.as_deref())?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = RAM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("tofu-test-{pid}-{seq}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                return Some(RamTempDir {
                    path: candidate,
                    under_dev,
                })
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn create_ram_temp_dir() -> Option<RamTempDir> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_groups_authority_flag_and_pass_through_args() {
        let args: Vec<String> = vec![
            "--with-server-test-authority",
            "-p",
            "tofu-db",
            "--then",
            "--workspace",
            "--exclude",
            "tofu-db",
            "--",
            "--nocapture",
            "landing",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_cli_args(&args).unwrap();
        assert!(!parsed.help);
        assert!(parsed.with_server_test_authority);
        assert_eq!(
            parsed.groups,
            vec![
                vec!["-p".to_owned(), "tofu-db".to_owned()],
                vec![
                    "--workspace".to_owned(),
                    "--exclude".to_owned(),
                    "tofu-db".to_owned()
                ]
            ]
        );
        assert_eq!(parsed.test_args, vec!["--nocapture", "landing"]);
        assert!(group_builds_tofu_db_only(&parsed.groups[0]));
        assert!(!group_builds_tofu_db_only(&parsed.groups[1]));
    }

    #[test]
    fn rejects_empty_groups_around_then() {
        let leading: Vec<String> = vec!["--then".into(), "-p".into(), "tofu-db".into()];
        assert!(parse_cli_args(&leading).is_err());

        let trailing: Vec<String> = vec!["-p".into(), "tofu-db".into(), "--then".into()];
        assert!(parse_cli_args(&trailing).is_err());
    }

    #[test]
    fn parses_artifact_events_from_cargo_json_lines() {
        let bin_line = "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"tofu-sql-authority\",\"kind\":[\"bin\"]},\"profile\":{\"test\":false},\"executable\":\"/repo/target/debug/tofu-sql-authority\"}";
        assert_eq!(
            parse_artifact_line(bin_line),
            Some(ArtifactEvent::Bin {
                name: "tofu-sql-authority".into(),
                executable: PathBuf::from("/repo/target/debug/tofu-sql-authority"),
            })
        );

        let lib_line = "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-db/Cargo.toml\",\"target\":{\"name\":\"tofu_db\",\"kind\":[\"lib\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/tofu_db-111\"}";
        assert_eq!(
            parse_artifact_line(lib_line),
            Some(ArtifactEvent::Test(TestBinary {
                pkg_name: "tofu-db".into(),
                kind: "lib".into(),
                label: "tofu-db::lib".into(),
                executable: PathBuf::from("/repo/target/debug/deps/tofu_db-111"),
                manifest_dir: PathBuf::from("/repo/packages/tofu-db"),
            }))
        );

        let test_line = "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"pg_wire_v3\",\"kind\":[\"test\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/pg_wire_v3-222\"}";
        assert_eq!(
            parse_artifact_line(test_line),
            Some(ArtifactEvent::Test(TestBinary {
                pkg_name: "tofu-sql-authority".into(),
                kind: "test".into(),
                label: "tofu-sql-authority::pg_wire_v3 (test)".into(),
                executable: PathBuf::from("/repo/target/debug/deps/pg_wire_v3-222"),
                manifest_dir: PathBuf::from("/repo/packages/tofu-sql-authority"),
            }))
        );

        assert_eq!(
            parse_artifact_line("{\"reason\":\"build-finished\",\"success\":true}"),
            None
        );
    }

    #[test]
    fn splits_tofudb_lib_fastpath_onto_real_disk_when_ram_tmpfs_is_active() {
        let binary = TestBinary {
            pkg_name: "tofu-db".into(),
            kind: "rlib".into(),
            label: "tofu-db::lib".into(),
            executable: PathBuf::from("/repo/target/debug/deps/tofu_db-111"),
            manifest_dir: PathBuf::from("/repo/packages/tofu-db"),
        };
        let split = plan_invocations(&binary, &["--nocapture".into()], true, false);
        assert_eq!(split.len(), 2);
        assert!(split[0].use_ram_tmp);
        assert_eq!(split[0].extra_args, vec!["--skip", "fastpath::"]);
        assert!(!split[1].use_ram_tmp);
        assert_eq!(split[1].extra_args, vec!["fastpath::"]);

        let filtered = plan_invocations(&binary, &["fastpath::durable".into()], true, false);
        assert_eq!(filtered.len(), 1);
        assert!(!filtered[0].use_ram_tmp);
        assert!(filtered[0].extra_args.is_empty());

        let disk_only = plan_invocations(&binary, &[], false, false);
        assert_eq!(disk_only.len(), 1);
        assert!(!disk_only[0].use_ram_tmp);

        let wave5 = TestBinary {
            pkg_name: "host".into(),
            kind: "test".into(),
            label: "host::native_routes_wave5 (test)".into(),
            executable: PathBuf::from("/repo/target/debug/deps/native_routes_wave5-111"),
            manifest_dir: PathBuf::from("/repo/packages/tofu-front-rs/host"),
        };
        let wave5_on_dev = plan_invocations(&wave5, &[], true, true);
        assert_eq!(wave5_on_dev.len(), 1);
        assert!(!wave5_on_dev[0].use_ram_tmp);
        let wave5_on_run = plan_invocations(&wave5, &[], true, false);
        assert_eq!(wave5_on_run.len(), 1);
        assert!(wave5_on_run[0].use_ram_tmp);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_rw_tmpfs_mounts_from_mountinfo() {
        let info = "\
22 1 0:21 / /dev/shm rw,nosuid,nodev shared:4 - tmpfs tmpfs rw,inode64
23 1 8:1 / /tmp rw,relatime shared:5 - ext4 /dev/sda1 rw
24 1 0:22 / /ro-shm ro,nosuid shared:6 - tmpfs tmpfs ro
25 1 0:23 / /run/user/1000 rw,nosuid,nodev shared:7 - tmpfs tmpfs rw
";
        assert!(mountinfo_has_rw_tmpfs(info, "/dev/shm"));
        assert!(!mountinfo_has_rw_tmpfs(info, "/tmp"));
        assert!(!mountinfo_has_rw_tmpfs(info, "/ro-shm"));
        assert_eq!(
            select_ram_tmpfs_root(info, Some("/run/user/1000")),
            Some((PathBuf::from("/run/user/1000"), false))
        );
        assert_eq!(
            select_ram_tmpfs_root(info, None),
            Some((PathBuf::from("/dev/shm"), true))
        );
    }
}
