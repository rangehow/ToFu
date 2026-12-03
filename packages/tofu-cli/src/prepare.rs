//! Native `tofu ctl prepare-frontend` artifact preflight.
//!
//! This is the missing CLI surface that lets the lifecycle manager stop
//! executing `serverctl.py` as Python code: the retired `serverctl.py` is an
//! exec shim that forwards its historical `prepare-frontend` spelling here.
//!
//! The command owns the orchestration, deadlines, build lock, canary browser
//! admission and engine decision relay natively in Rust. Two external build
//! boundaries remain, and both are declared tools rather than lifecycle
//! owners:
//!
//! - `scripts/verify_frontend_dist.py` / `scripts/build_frontend.mjs` /
//!   `chromium_env.py` produce and validate the Vite artifact.
//! - `python -m serverctl_pkg.native_engine` compiles and deploys the native
//!   storage engine and emits the `TOFU_ENGINE_DECISION` line the manager
//!   consumes.
//!
//! No manager HTTP request, approval gate or lifecycle state lives here.

use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tofu_manager::envpolicy::{self, Env};

use crate::ctl::CtlConfig;

pub const FRONTEND_LOCK_WAIT_SECONDS: f64 = 60.0;
pub const FRONTEND_BUILD_SECONDS: f64 = 600.0;
pub const FRONTEND_REPAIR_TIMEOUT_SECONDS: f64 = FRONTEND_BUILD_SECONDS;
pub const NATIVE_CHILD_SECONDS: f64 = 1290.0;
const VERIFY_TIMEOUT_SECONDS: f64 = 30.0;
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
const RELAY_LINE_CHARACTERS: usize = 16 * 1024;
const FRONTEND_BUDGET_POLICY_ENV: &str = "TOFU_FRONTEND_BUDGET_POLICY";
const FRONTEND_BUDGET_VIOLATION_PREFIX: &str = "TOFU_BUNDLE_BUDGET_VIOLATION ";
const BUILD_HINT: &str = "cargo build --release -p tofu-cli --bin tofu";

static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn request_cancel(_signal: libc::c_int) {
    CANCELLED.store(true, Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parts {
    All,
    Frontend,
    StorageEngine,
}

impl Parts {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "all" => Ok(Parts::All),
            "frontend" => Ok(Parts::Frontend),
            "storage-engine" => Ok(Parts::StorageEngine),
            other => Err(format!(
                "argument --parts: invalid choice: {other:?} (choose from 'all', 'frontend', 'storage-engine')"
            )),
        }
    }
}

struct ChildOutput {
    stdout: String,
    stderr: String,
    code: i32,
}

fn scratch_dir(label: &str) -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..100u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = base.join(format!(
            "tofu-prepare-{label}-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        match fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("no private scratch directory"))
}

fn read_range(path: &Path, from: u64) -> Vec<u8> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    if file.seek(SeekFrom::Start(from)).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let _ = file.read_to_end(&mut out);
    out
}

fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut start = text.len() - max;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn stderr_tail(output: &ChildOutput, max: usize) -> String {
    let combined = if output.stderr.trim().is_empty() {
        output.stdout.clone()
    } else {
        output.stderr.clone()
    };
    tail(combined.trim(), max)
}

fn signal_group(child: &mut Child, signal: libc::c_int) {
    unsafe {
        libc::killpg(child.id() as libc::pid_t, signal);
    }
}

fn stop_and_reap(child: &mut Child, grace: f64) {
    signal_group(child, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs_f64(grace.max(0.0));
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_group(child, libc::SIGKILL);
    let _ = child.wait();
}

/// Run one bounded child in its own process group, relaying complete output
/// lines to stderr when `relay` is set. A timeout or a forwarded termination
/// signal stops the whole group, never only its leader.
fn run_bounded(
    argv: &[String],
    cwd: &Path,
    environment: &Env,
    timeout: f64,
    grace: f64,
    relay: bool,
    failure_subject: &str,
) -> Result<ChildOutput, String> {
    let Some(program) = argv.first() else {
        return Err(format!("{failure_subject} has no command"));
    };
    let scratch = scratch_dir("child").map_err(|error| format!("{failure_subject}: {error}"))?;
    let stdout_path = scratch.join("stdout.log");
    let stderr_path = scratch.join("stderr.log");
    let stdout_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&stdout_path)
        .map_err(|error| format!("{failure_subject}: {error}"))?;
    let stderr_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&stderr_path)
        .map_err(|error| format!("{failure_subject}: {error}"))?;

    let mut command = Command::new(program);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{failure_subject} could not start: {error}"))?;

    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
    let mut offsets = (0u64, 0u64);
    let mut partial = (String::new(), String::new());
    let mut last_relay = Instant::now();
    let mut timed_out = false;

    loop {
        if CANCELLED.load(Ordering::SeqCst) {
            stop_and_reap(&mut child, grace);
            let _ = fs::remove_dir_all(&scratch);
            return Err(format!("{failure_subject} cancelled"));
        }
        if Instant::now() >= deadline {
            timed_out = true;
            stop_and_reap(&mut child, grace);
            break;
        }
        let bytes = fs::metadata(&stdout_path)
            .map(|meta| meta.len())
            .unwrap_or(0)
            .saturating_add(
                fs::metadata(&stderr_path)
                    .map(|meta| meta.len())
                    .unwrap_or(0),
            );
        if bytes > MAX_LOG_BYTES {
            stop_and_reap(&mut child, grace);
            let _ = fs::remove_dir_all(&scratch);
            return Err(format!(
                "{failure_subject} exceeded the {MAX_LOG_BYTES}-byte log budget"
            ));
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        if relay && last_relay.elapsed() >= Duration::from_secs(5) {
            relay_output(&stdout_path, &mut offsets.0, &mut partial.0);
            relay_output(&stderr_path, &mut offsets.1, &mut partial.1);
            last_relay = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if timed_out {
        let stderr = String::from_utf8_lossy(&read_range(&stderr_path, 0)).into_owned();
        let stdout = String::from_utf8_lossy(&read_range(&stdout_path, 0)).into_owned();
        let output = ChildOutput {
            stdout,
            stderr,
            code: 124,
        };
        let _ = fs::remove_dir_all(&scratch);
        return Err(format!(
            "{failure_subject} timed out after {timeout:.0}s: {}",
            stderr_tail(&output, 4000)
        ));
    }

    let status = child
        .wait()
        .map_err(|error| format!("{failure_subject} could not be reaped: {error}"))?;
    if relay {
        relay_output(&stdout_path, &mut offsets.0, &mut partial.0);
        relay_output(&stderr_path, &mut offsets.1, &mut partial.1);
    }
    let stdout = String::from_utf8_lossy(&read_range(&stdout_path, 0)).into_owned();
    let stderr = String::from_utf8_lossy(&read_range(&stderr_path, 0)).into_owned();
    let size = stdout.len() as u64 + stderr.len() as u64;
    let code = status
        .code()
        .unwrap_or_else(|| status.signal().map(|signal| 128 + signal).unwrap_or(1));
    let _ = fs::remove_dir_all(&scratch);
    if size > MAX_LOG_BYTES {
        return Err(format!(
            "{failure_subject} exceeded the {MAX_LOG_BYTES}-byte log budget"
        ));
    }
    Ok(ChildOutput {
        stdout,
        stderr,
        code,
    })
}

fn relay_output(path: &Path, offset: &mut u64, partial: &mut String) {
    let fresh = read_range(path, *offset);
    *offset += fresh.len() as u64;
    if fresh.is_empty() {
        return;
    }
    partial.push_str(&String::from_utf8_lossy(&fresh));
    let cut = if partial.len() > RELAY_LINE_CHARACTERS {
        partial.len()
    } else {
        partial.rfind('\n').map(|index| index + 1).unwrap_or(0)
    };
    if cut == 0 {
        return;
    }
    let chunk: String = partial.drain(..cut).collect();
    let prefix_reports: Vec<&str> = chunk
        .lines()
        .filter(|line| line.starts_with(FRONTEND_BUDGET_VIOLATION_PREFIX))
        .collect();
    for line in prefix_reports {
        let detail = line.trim_start_matches(FRONTEND_BUDGET_VIOLATION_PREFIX);
        if let Ok(payload) = serde_json::from_str::<Value>(detail) {
            if let Some(detail) = payload.get("detail").and_then(Value::as_str) {
                eprintln!("Frontend bundle budget violation (automatic preparation still publishes it): {detail}");
            }
        }
    }
    let _ = std::io::stderr().write_all(chunk.as_bytes());
}

fn resolve_python(project: &Path, environment: &Env) -> String {
    for key in ["TOFU_PYTHON", "PYTHON"] {
        if let Some(value) = environment
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            return value.to_owned();
        }
    }
    for candidate in [
        project.join(".venv/bin/python3"),
        project.join(".venv/bin/python"),
    ] {
        if crate::dispatch::is_executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "python3".to_owned()
}

fn merged_environment(project: &Path) -> Env {
    let mut environment = envpolicy::read_dotenv(&project.join(".env")).unwrap_or_default();
    for (key, value) in envpolicy::process_environment() {
        environment.insert(key, value);
    }
    environment
}

fn process_role_has(role: &str, capability: &str) -> bool {
    let role = role.trim().to_ascii_lowercase();
    match role.as_str() {
        "all" => true,
        "api" => matches!(
            capability,
            "frontend" | "request_services" | "network_configuration"
        ),
        "worker" => matches!(
            capability,
            "network_configuration" | "task_recovery" | "task_workers" | "attempt_execution"
        ),
        "execution_shard" => matches!(capability, "network_configuration" | "attempt_execution"),
        "scheduler" => matches!(capability, "scheduled_jobs" | "event_maintenance"),
        "execution" => matches!(
            capability,
            "network_configuration"
                | "task_recovery"
                | "task_workers"
                | "attempt_execution"
                | "scheduled_jobs"
                | "event_maintenance"
        ),
        _ => false,
    }
}

fn lifecycle_owns_frontend(_project: &Path, environment: &Env) -> bool {
    let role = environment
        .get("TOFU_PROCESS_ROLE")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .unwrap_or("all");
    process_role_has(role, "frontend")
}

fn frontend_script(project: &Path, name: &str) -> PathBuf {
    project.join("scripts").join(name)
}

fn validate_frontend_artifact(
    project: &Path,
    environment: &Env,
    python: &str,
) -> Result<(), String> {
    let verifier = frontend_script(project, "verify_frontend_dist.py");
    if !verifier.is_file() {
        return Err(format!(
            "frontend validator is missing: {}",
            verifier.display()
        ));
    }
    let output = run_bounded(
        &[
            python.to_owned(),
            verifier.to_string_lossy().into_owned(),
            "--authoring-freshness".to_owned(),
        ],
        project,
        environment,
        VERIFY_TIMEOUT_SECONDS,
        2.0,
        false,
        "frontend artifact validation",
    )?;
    if output.code != 0 {
        return Err(stderr_tail(&output, 2000));
    }
    Ok(())
}

fn frontend_source_fingerprint(project: &Path, environment: &Env, python: &str) -> String {
    let verifier = frontend_script(project, "verify_frontend_dist.py");
    match run_bounded(
        &[
            python.to_owned(),
            verifier.to_string_lossy().into_owned(),
            "--source-fingerprint".to_owned(),
        ],
        project,
        environment,
        VERIFY_TIMEOUT_SECONDS,
        2.0,
        false,
        "frontend source fingerprint",
    ) {
        Ok(output) if output.code == 0 => output.stdout.trim().to_owned(),
        Ok(output) => format!("unavailable: {}", stderr_tail(&output, 2000)),
        Err(error) => format!("unavailable: {error}"),
    }
}

fn node_candidates(project: &Path, environment: &Env, python: &str) -> Result<Vec<String>, String> {
    let override_path = environment
        .get("TOFU_NODE")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let mut candidates = Vec::new();
    if let Some(node) = override_path {
        candidates.push(node.to_owned());
    } else {
        if let Some(parent) = Path::new(python).parent() {
            candidates.push(parent.join("node").to_string_lossy().into_owned());
        }
        for directory in std::env::split_paths(
            environment
                .get("PATH")
                .map(String::as_str)
                .unwrap_or_default(),
        ) {
            candidates.push(directory.join("node").to_string_lossy().into_owned());
        }
    }
    let mut unique = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }

    let mut failures = Vec::new();
    for node in &unique {
        let path = Path::new(node);
        if !path.is_file() || !crate::dispatch::is_executable_file(path) {
            if override_path.is_some() {
                failures.push(format!("{node}: executable not found"));
            }
            continue;
        }
        match run_bounded(
            &[node.to_owned(), "--version".to_owned()],
            project,
            environment,
            5.0,
            1.0,
            false,
            "Node version probe",
        ) {
            Ok(output) if output.code == 0 => return Ok(vec![node.to_owned()]),
            Ok(output) => failures.push(format!("{node}: {}", stderr_tail(&output, 4000))),
            Err(error) => failures.push(format!("{node}: {error}")),
        }
    }
    if failures.is_empty() {
        Ok(Vec::new())
    } else {
        Err(format!(
            "No runnable Node for frontend preparation. Set TOFU_NODE to a compatible executable.\n{}",
            failures.join("\n")
        ))
    }
}

/// The local Vite build command, or `None` when the checkout has no builder.
fn source_frontend_build_command(
    project: &Path,
    environment: &Env,
    python: &str,
) -> Result<Option<Vec<String>>, String> {
    let build_script = frontend_script(project, "build_frontend.mjs");
    let vite_package = project.join("node_modules/vite/package.json");
    if !build_script.is_file() || !vite_package.is_file() {
        return Ok(None);
    }
    let nodes = node_candidates(project, environment, python)?;
    Ok(nodes
        .into_iter()
        .next()
        .map(|node| vec![node, build_script.to_string_lossy().into_owned()]))
}

fn ensure_canary_browser(project: &Path, environment: &Env, python: &str) -> Result<(), String> {
    let mut build_environment = environment.clone();
    build_environment
        .entry("TOFU_PYTHON".into())
        .or_insert_with(|| python.to_owned());
    let script = project.join("chromium_env.py");
    match run_bounded(
        &[
            python.to_owned(),
            script.to_string_lossy().into_owned(),
            "--ensure-headless-shell".to_owned(),
        ],
        project,
        &build_environment,
        FRONTEND_REPAIR_TIMEOUT_SECONDS,
        5.0,
        true,
        "Headless Chromium preparation",
    ) {
        Ok(output) if output.code == 0 => Ok(()),
        Ok(output) => {
            let detail = stderr_tail(&output, 4000);
            let line = detail.lines().last().unwrap_or("").trim();
            Err(format!(
                "the frontend bundle canary needs a headless Chromium: {}",
                if line.is_empty() {
                    "preparation failed"
                } else {
                    line
                }
            ))
        }
        Err(error) => {
            let line = error.lines().last().unwrap_or("").trim();
            Err(format!(
                "the frontend bundle canary needs a headless Chromium: {}",
                if line.is_empty() {
                    "preparation failed"
                } else {
                    line
                }
            ))
        }
    }
}

fn acquire_frontend_lock(project: &Path) -> Result<File, String> {
    let lock_path = project.join("data/.frontend-build.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!("frontend artifact rebuild lock could not be created: {error}")
        })?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|error| format!("frontend artifact rebuild lock could not be created: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs_f64(FRONTEND_LOCK_WAIT_SECONDS);
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        if Instant::now() >= deadline {
            return Err(
                "another frontend build is still running; preparation stopped before shutdown. \
                 Retry after that build finishes; the current service remains online."
                    .into(),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `prepare_source_frontend_artifact`: validate or rebuild the Vite artifact.
pub fn prepare_source_frontend_artifact(
    project: &Path,
    operation: &str,
    environment: &Env,
    capture_output: bool,
) -> Result<(), String> {
    if !lifecycle_owns_frontend(project, environment) {
        return Ok(());
    }
    let python = resolve_python(project, environment);
    if validate_frontend_artifact(project, environment, &python).is_ok() {
        return Ok(());
    }
    let initial_error = validate_frontend_artifact(project, environment, &python)
        .err()
        .unwrap_or_else(|| "frontend artifact validation failed".into());
    let Some(command) = source_frontend_build_command(project, environment, &python)? else {
        return Err(format!(
            "frontend artifact validation failed and no local Vite builder is available: {initial_error}"
        ));
    };
    let _lock = acquire_frontend_lock(project)?;
    if validate_frontend_artifact(project, environment, &python).is_ok() {
        return Ok(());
    }

    let mut build_environment = environment.clone();
    build_environment.insert(FRONTEND_BUDGET_POLICY_ENV.into(), "report".into());
    build_environment
        .entry("TOFU_PYTHON".into())
        .or_insert_with(|| python.clone());
    ensure_canary_browser(project, &build_environment, &python)?;

    let mut attempt_sources = frontend_source_fingerprint(project, environment, &python);
    if !operation.trim().is_empty() {
        eprintln!("Preparing frontend resources ({operation}).");
    }
    let mut last_failure;
    loop {
        let build = run_bounded(
            &command,
            project,
            &build_environment,
            FRONTEND_REPAIR_TIMEOUT_SECONDS,
            5.0,
            !capture_output,
            "frontend artifact rebuild",
        );
        match build {
            Ok(output) if output.code == 0 => {
                match validate_frontend_artifact(project, environment, &python) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        last_failure = format!(
                        "frontend artifact remained invalid after rebuild: {error}; initial error: {initial_error}"
                    );
                    }
                }
            }
            Ok(output) => {
                let detail = stderr_tail(&output, 4000);
                last_failure = if capture_output {
                    detail
                } else {
                    format!("{detail}; run `npm run build:frontend` manually")
                };
            }
            Err(error) => {
                return Err(if capture_output {
                    error
                } else {
                    format!("{error}; run `npm run build:frontend` manually")
                });
            }
        }
        let settled_sources = frontend_source_fingerprint(project, environment, &python);
        if settled_sources == attempt_sources {
            return Err(last_failure);
        }
        attempt_sources = settled_sources;
    }
}

/// `prepare_native_engine_artifact`: build/deploy the native storage engine.
pub fn prepare_native_engine_artifact(
    project: &Path,
    environment: &Env,
    uncertified_override: Option<&Value>,
) -> Result<(), String> {
    let root = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let backend = tofu_manager::resource_policy::deployment_storage_backend(&root, environment)
        .map_err(|error| format!("{error}\nStorage engine preparation failed; the running service has not been stopped."))?;
    if backend != "tofudb" {
        return Ok(());
    }
    let python = resolve_python(&root, environment);
    let mut argv = vec![
        python,
        "-m".to_owned(),
        "serverctl_pkg.native_engine".to_owned(),
        "--project".to_owned(),
        root.to_string_lossy().into_owned(),
    ];
    if let Some(over_value) = uncertified_override {
        argv.push("--uncertified-engine-override".into());
        argv.push(serde_json::to_string(over_value).unwrap_or_else(|_| "null".into()));
    }
    match run_bounded(
        &argv,
        &root,
        environment,
        NATIVE_CHILD_SECONDS,
        15.0,
        true,
        "Storage engine preparation",
    ) {
        Ok(output) if output.code == 0 => Ok(()),
        Ok(output) => Err(format!(
            "{}\nStorage engine preparation failed; the running service has not been stopped.",
            stderr_tail(&output, 8000)
        )),
        Err(error) if CANCELLED.load(Ordering::SeqCst) || error.contains("cancelled") => Err(
            "Storage engine preparation cancelled; the running service has not been stopped."
                .into(),
        ),
        Err(error) => Err(format!(
            "{error}\nStorage engine preparation failed; the running service has not been stopped."
        )),
    }
}

fn print_prepare_usage() {
    println!(
        "\
Usage: tofu ctl prepare-frontend [OPTIONS]

Validate or repair the artifacts a worker needs before any serving process is
stopped. The lifecycle manager runs this as its external preparation child.

Options:
  --operation TEXT                  Operation label for logs (default: frontend preflight)
  --parts all|frontend|storage-engine
                                    Which artifacts to prepare (default: all)
  --uncertified-engine-override JSON
                                    Operator decision forwarded to the engine gate
  --project PATH                    Project checkout path (default: auto-detected)
  -h, --help                        Show this help"
    );
}

/// Entry point for `tofu ctl prepare-frontend`.
pub fn cmd_prepare_frontend(config: &CtlConfig, args: &[String]) -> i32 {
    let mut operation = "frontend preflight".to_owned();
    let mut parts = Parts::All;
    let mut override_value: Option<Value> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--operation" => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("error: --operation requires a value");
                    return 2;
                };
                operation = value.clone();
                i += 2;
            }
            value if value.starts_with("--operation=") => {
                operation = value["--operation=".len()..].to_owned();
                i += 1;
            }
            "--parts" => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("error: --parts requires a value");
                    return 2;
                };
                parts = match Parts::parse(value) {
                    Ok(parts) => parts,
                    Err(error) => {
                        eprintln!("error: {error}");
                        return 2;
                    }
                };
                i += 2;
            }
            value if value.starts_with("--parts=") => {
                parts = match Parts::parse(&value["--parts=".len()..]) {
                    Ok(parts) => parts,
                    Err(error) => {
                        eprintln!("error: {error}");
                        return 2;
                    }
                };
                i += 1;
            }
            "--uncertified-engine-override" => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("error: --uncertified-engine-override requires JSON");
                    return 2;
                };
                override_value = match serde_json::from_str::<Value>(value) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        eprintln!(
                            "error: --uncertified-engine-override is not valid JSON: {error}"
                        );
                        return 2;
                    }
                };
                i += 2;
            }
            value if value.starts_with("--uncertified-engine-override=") => {
                let raw = &value["--uncertified-engine-override=".len()..];
                override_value = match serde_json::from_str::<Value>(raw) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        eprintln!(
                            "error: --uncertified-engine-override is not valid JSON: {error}"
                        );
                        return 2;
                    }
                };
                i += 1;
            }
            "-h" | "--help" => {
                print_prepare_usage();
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl prepare-frontend`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let environment = merged_environment(&project);

    #[cfg(unix)]
    unsafe {
        libc::signal(
            libc::SIGTERM,
            request_cancel as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            request_cancel as *const () as libc::sighandler_t,
        );
    }

    let result = match parts {
        Parts::StorageEngine => {
            prepare_native_engine_artifact(&project, &environment, override_value.as_ref())
        }
        Parts::Frontend => {
            prepare_source_frontend_artifact(&project, &operation, &environment, false)
        }
        Parts::All => {
            prepare_native_engine_artifact(&project, &environment, override_value.as_ref())
                .and_then(|()| {
                    prepare_source_frontend_artifact(&project, &operation, &environment, false)
                })
        }
    };

    match result {
        Ok(()) => {
            println!("Frontend artifact is ready.");
            0
        }
        Err(error) => {
            let message = if CANCELLED.load(Ordering::SeqCst) {
                "Artifact preparation was cancelled; the running service has not been stopped."
                    .to_owned()
            } else {
                error
            };
            eprintln!("Frontend preflight failed: {message}");
            1
        }
    }
}

/// The binary discovery hint used by the retired entrypoints' fail-closed
/// diagnostics. Kept public so the Python shims and their tests agree.
pub fn build_hint() -> &'static str {
    BUILD_HINT
}
