//! Native `tofu ctl prepare-frontend` artifact preflight.
//!
//! This is the surface the retired `tofu ctl` shim forwarded to; the
//! manager now execs `tofu ctl prepare-frontend` directly.
//!
//! The command owns orchestration, deadlines, the frontend build lock and the
//! Vite validation/rebuild loop natively in Rust. The Vite artifact is
//! validated by `frontend_artifact.rs` and rebuilt by the declared Node
//! builder. Native storage preparation verifies the installed engine and
//! stages authorized Cargo builds outside the published release directory.
//!
//! No manager HTTP request, approval gate or lifecycle state lives here.

use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tofu_manager::envpolicy::{self, Env};
use tofu_manager::preparation::MANAGED_PREFLIGHT_OWNER;
use tofu_manager::resource_policy::{configured_storage_connection, deployment_storage_backend};

use crate::ctl::CtlConfig;

pub const FRONTEND_LOCK_WAIT_SECONDS: f64 = 60.0;
pub const FRONTEND_BUILD_SECONDS: f64 = 600.0;
pub const FRONTEND_REPAIR_TIMEOUT_SECONDS: f64 = FRONTEND_BUILD_SECONDS;
pub const NATIVE_CHILD_SECONDS: f64 = 1290.0;
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
const RELAY_LINE_CHARACTERS: usize = 16 * 1024;
const FRONTEND_BUDGET_POLICY_ENV: &str = "TOFU_FRONTEND_BUDGET_POLICY";
const FRONTEND_BUDGET_VIOLATION_PREFIX: &str = "TOFU_BUNDLE_BUDGET_VIOLATION ";
const BUILD_HINT: &str = "cargo build --release -p tofu-cli --bin tofu";

static CANCELLED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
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
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("no private scratch directory"))
}

fn read_range_bounded(path: &Path, from: u64, limit: u64) -> Vec<u8> {
    let Ok(mut file) = crate::companion::open_regular_nofollow(path) else {
        return Vec::new();
    };
    if file.seek(SeekFrom::Start(from)).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let _ = file.take(limit).read_to_end(&mut out);
    out
}

fn read_range(path: &Path, from: u64) -> Vec<u8> {
    read_range_bounded(path, from, MAX_LOG_BYTES.saturating_add(1))
}

fn read_tail_bytes(path: &Path) -> Vec<u8> {
    let Ok(mut file) = crate::companion::open_regular_nofollow(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = len.saturating_sub(MAX_LOG_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let _ = file.take(MAX_LOG_BYTES).read_to_end(&mut out);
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

#[cfg(unix)]
fn signal_group(child: &mut Child, signal: libc::c_int) {
    unsafe {
        libc::killpg(child.id() as libc::pid_t, signal);
    }
}

fn stop_and_reap(child: &mut Child, grace: f64) {
    #[cfg(unix)]
    {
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
    #[cfg(not(unix))]
    {
        let _ = grace;
        let _ = child.kill();
        let _ = child.wait();
    }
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
    if CANCELLED.load(Ordering::SeqCst) {
        return Err(format!("{failure_subject} cancelled"));
    }
    let scratch = scratch_dir("child").map_err(|error| format!("{failure_subject}: {error}"))?;
    let stdout_path = scratch.join("stdout.log");
    let stderr_path = scratch.join("stderr.log");
    let mut out_opts = OpenOptions::new();
    out_opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    out_opts.mode(0o600);
    let stdout_file = out_opts
        .open(&stdout_path)
        .map_err(|error| format!("{failure_subject}: {error}"))?;
    let mut err_opts = OpenOptions::new();
    err_opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    err_opts.mode(0o600);
    let stderr_file = err_opts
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
        .stderr(Stdio::from(stderr_file));
    #[cfg(unix)]
    command.process_group(0);
    tofu_manager::win32::configure_background_command(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{failure_subject} could not start: {error}"))?;
    #[cfg(windows)]
    let _job = tofu_manager::win32::ProcessJob::new().ok().inspect(|job| {
        let _ = job.assign_child(&child);
    });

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
        let stderr = String::from_utf8_lossy(&read_tail_bytes(&stderr_path)).into_owned();
        let stdout = String::from_utf8_lossy(&read_tail_bytes(&stdout_path)).into_owned();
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
    let stdout_bytes = read_range(&stdout_path, 0);
    let stderr_bytes = read_range(&stderr_path, 0);
    let size = (stdout_bytes.len() as u64).saturating_add(stderr_bytes.len() as u64);
    let code = status.code().unwrap_or_else(|| {
        #[cfg(unix)]
        {
            status.signal().map(|signal| 128 + signal).unwrap_or(1)
        }
        #[cfg(not(unix))]
        {
            1
        }
    });
    let _ = fs::remove_dir_all(&scratch);
    if size > MAX_LOG_BYTES {
        return Err(format!(
            "{failure_subject} exceeded the {MAX_LOG_BYTES}-byte log budget"
        ));
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    Ok(ChildOutput {
        stdout,
        stderr,
        code,
    })
}

fn relay_output(path: &Path, offset: &mut u64, partial: &mut String) {
    let budget = MAX_LOG_BYTES.saturating_add(1).saturating_sub(*offset);
    if budget == 0 {
        return;
    }
    let fresh = read_range_bounded(path, *offset, budget);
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

fn preparation_environment(project: &Path) -> Env {
    let inherited = envpolicy::process_environment();
    if inherited.get("TOFU_MANAGED_BY").map(String::as_str) == Some(MANAGED_PREFLIGHT_OWNER) {
        return inherited;
    }
    let mut environment = envpolicy::read_dotenv(&project.join(".env")).unwrap_or_default();
    environment.extend(inherited);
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

fn node_candidates(project: &Path, environment: &Env) -> Result<Vec<String>, String> {
    let override_path = environment
        .get("TOFU_NODE")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let mut candidates = Vec::new();
    if let Some(node) = override_path {
        candidates.push(node.to_owned());
    } else {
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
) -> Result<Option<Vec<String>>, String> {
    let build_script = frontend_script(project, "build_frontend.mjs");
    let vite_package = project.join("node_modules/vite/package.json");
    if !build_script.is_file() || !vite_package.is_file() {
        return Ok(None);
    }
    let nodes = node_candidates(project, environment)?;
    Ok(nodes
        .into_iter()
        .next()
        .map(|node| vec![node, build_script.to_string_lossy().into_owned()]))
}

struct FrontendLockLease(File);

impl Drop for FrontendLockLease {
    fn drop(&mut self) {
        // Explicitly release the flock before closing so a concurrently forked
        // child cannot keep the lease alive across its fork-to-exec window.
        #[cfg(unix)]
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
        #[cfg(windows)]
        let _ = tofu_manager::win32::unlock_file(&self.0);
    }
}

fn acquire_frontend_lock(project: &Path) -> Result<FrontendLockLease, String> {
    let lock_path = project
        .join("data")
        .join(tofu_manager::datapaths::FRONTEND_BUILD_LOCK_FILE);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!("frontend artifact rebuild lock could not be created: {error}")
        })?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts
        .open(&lock_path)
        .map_err(|error| format!("frontend artifact rebuild lock could not be created: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs_f64(FRONTEND_LOCK_WAIT_SECONDS);
    loop {
        #[cfg(unix)]
        let acquired = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        #[cfg(windows)]
        let acquired = tofu_manager::win32::lock_file(&file, true, true).is_ok();
        #[cfg(not(any(unix, windows)))]
        let acquired = true;
        if acquired {
            return Ok(FrontendLockLease(file));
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

/// A managed lifecycle preflight (`tofu-manager` -> `tofu ctl prepare-frontend`
/// with `TOFU_MANAGED_BY=supervisor-preflight`) may validate the shipped
/// bundle but must NEVER rebuild `static/vite`: a restart is not a ship, and a
/// silent rebuild leaves the served manifest different from the deploy receipt
/// (`frontend-bundle-mismatch` on `/api/health`). Manual repair and source
/// installation keep the rebuild loop below.
fn managed_lifecycle_preflight(environment: &Env) -> bool {
    environment.get("TOFU_MANAGED_BY").map(String::as_str) == Some(MANAGED_PREFLIGHT_OWNER)
}

fn validate_managed_frontend_artifact(project: &Path) -> Result<(), String> {
    let release = tofu_manager::deploy_receipt::evaluate(project);
    let recovery_clause = release
        .recovery()
        .map(|recovery| format!(" {recovery}"))
        .unwrap_or_default();
    let receipt_slot = project.join("data/releases/current");
    if let Some(expected) = tofu_manager::deploy_receipt::read_frontend_manifest_sha(&receipt_slot)
    {
        // The receipt attests the graph that must serve; authoring-input
        // freshness against newer checkout sources is a build question for the
        // sanctioned ship, not permission for a restart to overwrite the bundle.
        crate::frontend_artifact::validate(project, false).map_err(|error| {
            format!(
                "restart preflight refuses to rebuild or modify static/vite: {error}; the deploy receipt in {} records frontend manifest {expected} — run `make ship` (or `npm run build:frontend`) to build and attest a new bundle.{recovery_clause}",
                receipt_label(project, &release)
            )
        })?;
        let manifest = project.join("static/vite/manifest.json");
        let metadata = fs::symlink_metadata(&manifest).map_err(|error| {
            format!(
                "restart preflight refuses to rebuild or modify static/vite: deploy receipt frontend manifest {} is unavailable: {error}{recovery_clause}",
                manifest.display()
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(format!(
                "restart preflight refuses to rebuild or modify static/vite: deploy receipt frontend manifest {} is not a regular file{recovery_clause}",
                manifest.display()
            ));
        }
        let actual = tofu_manager::certification::sha256_file(&manifest).map_err(|error| {
            format!(
                "restart preflight refuses to rebuild or modify static/vite: cannot fingerprint frontend manifest {}: {error}{recovery_clause}",
                manifest.display()
            )
        })?;
        if actual == expected {
            return Ok(());
        }
        return Err(format!(
            "frontend-bundle-mismatch: restart preflight refuses to rebuild or modify static/vite: {} hashes to {actual} but the deploy receipt in {} records {expected} (receipt state '{}', trust '{}'); serve the attested bundle, or run `make ship` / `scripts/deploy_local.sh --frontend-only` to build and attest a new one.{recovery_clause}",
            manifest.display(),
            receipt_label(project, &release),
            release.state(),
            release.trust.as_str(),
        ));
    }
    crate::frontend_artifact::validate(project, true).map_err(|error| {
        format!(
            "restart preflight refuses to rebuild or modify static/vite: {error}; no deploy receipt names this bundle — run `npm run build:frontend` (or `make ship` to build and attest a release).{recovery_clause}"
        )
    })
}

fn receipt_label(project: &Path, release: &tofu_manager::deploy_receipt::ReleaseTrust) -> String {
    if release.release_dir.as_os_str().is_empty() {
        "data/releases/current/deploy-receipt.json".to_owned()
    } else {
        release
            .release_dir
            .join(tofu_manager::deploy_receipt::RECEIPT_FILE)
            .strip_prefix(project)
            .map(|relative| relative.display().to_string())
            .unwrap_or_else(|_| {
                release
                    .release_dir
                    .join(tofu_manager::deploy_receipt::RECEIPT_FILE)
                    .display()
                    .to_string()
            })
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
    if managed_lifecycle_preflight(environment) {
        return validate_managed_frontend_artifact(project);
    }
    let initial_error = match crate::frontend_artifact::validate(project, true) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if !capture_output {
        eprintln!("Frontend artifact needs preparation: {initial_error}");
    }
    let Some(command) = source_frontend_build_command(project, environment)? else {
        return Err(format!(
            "frontend artifact validation failed and no local Vite builder is available: {initial_error}"
        ));
    };
    let _lock = acquire_frontend_lock(project)?;
    if crate::frontend_artifact::validate(project, true).is_ok() {
        return Ok(());
    }

    let mut build_environment = environment.clone();
    build_environment.insert(FRONTEND_BUDGET_POLICY_ENV.into(), "report".into());

    let digest = |project: &Path| {
        crate::frontend_artifact::authoring_digest(project)
            .unwrap_or_else(|error| format!("unavailable: {error}"))
    };
    let mut attempt_sources = digest(project);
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
                match crate::frontend_artifact::validate(project, true) {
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
        let settled_sources = digest(project);
        if settled_sources == attempt_sources {
            return Err(last_failure);
        }
        attempt_sources = settled_sources;
    }
}

/// Prepare the managed engine and return the approved digest for TofuDB.
pub fn prepare_native_engine_artifact(
    project: &Path,
    environment: &Env,
    uncertified_override: Option<&Value>,
) -> Result<Option<String>, String> {
    let root = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let backend = deployment_storage_backend(&root, environment).map_err(|error| {
        format!(
            "{error}\nStorage engine preparation failed; the running service has not been stopped."
        )
    })?;
    if backend != "tofudb" || configured_storage_connection(environment).is_some() {
        return Ok(None);
    }
    let source_root = tofu_manager::native_engine::engine_source_root(&root, environment);
    let decision = tofu_manager::native_engine::prepare_managed_engine(
        &root,
        &source_root,
        environment,
        uncertified_override,
        Some(&CANCELLED),
        || build_native_engine_candidate(&root, &source_root, environment),
    )?;
    let prefix = tofu_manager::preparation::DECISION_PREFIX;
    if decision["decision"] == "refused" {
        eprintln!("{prefix}{decision}");
        return Err(decision["message"].as_str().unwrap_or_default().to_owned());
    }
    let approved_digest = decision["deployedBinarySha256"]
        .as_str()
        .filter(|digest| tofu_manager::certification::is_sha256(digest))
        .ok_or("Storage engine preparation did not establish a SHA-256.")?;
    println!("{prefix}{decision}");
    Ok(Some(approved_digest.to_owned()))
}

fn build_native_engine_candidate(
    project: &Path,
    source_root: &Path,
    environment: &Env,
) -> Result<PathBuf, String> {
    let staging = project.join(tofu_manager::native_engine::ENGINE_PREPARATION_TARGET);
    let mut build_environment = envpolicy::process_environment();
    for key in [
        "CARGO_HOME",
        "HOME",
        "PATH",
        "RUSTC",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
    ] {
        if let Some(value) = environment.get(key) {
            build_environment.insert(key.into(), value.clone());
        }
    }
    let cargo = tofu_manager::runtime_binaries::resolve_cargo_for_build(&mut build_environment)?;
    let argv: Vec<String> = vec![
        cargo,
        "build".into(),
        "--locked".into(),
        "--offline".into(),
        "--release".into(),
        "-p".into(),
        "tofu-db".into(),
        "--bin".into(),
        "tofu-db".into(),
        "--target-dir".into(),
        staging.to_string_lossy().into_owned(),
    ];
    let output = run_bounded(
        &argv,
        source_root,
        &build_environment,
        NATIVE_CHILD_SECONDS,
        30.0,
        true,
        "Native storage engine build",
    )?;
    if output.code != 0 {
        return Err(format!(
            "Native storage engine build failed: {}",
            stderr_tail(&output, 4000)
        ));
    }
    Ok(staging.join("release/tofu-db"))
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
    let environment = preparation_environment(&project);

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
                .map(|_| ())
        }
        Parts::Frontend => {
            prepare_source_frontend_artifact(&project, &operation, &environment, false)
        }
        Parts::All => {
            prepare_native_engine_artifact(&project, &environment, override_value.as_ref())
                .and_then(|_| {
                    prepare_source_frontend_artifact(&project, &operation, &environment, false)
                })
        }
    };

    match result {
        Ok(()) => {
            println!(
                "{}",
                match parts {
                    Parts::StorageEngine
                        if configured_storage_connection(&environment).is_some() =>
                    {
                        "External storage connection is configured. Attachment is checked at startup."
                    }
                    Parts::StorageEngine => "Storage engine artifact is ready.",
                    Parts::Frontend => "Frontend artifact is ready.",
                    Parts::All => "Worker artifacts are ready.",
                }
            );
            0
        }
        Err(error) => {
            let message = if CANCELLED.load(Ordering::SeqCst) {
                "Artifact preparation was cancelled; the running service has not been stopped."
                    .to_owned()
            } else {
                error
            };
            let subject = if parts == Parts::StorageEngine {
                "Storage engine"
            } else {
                "Frontend"
            };
            eprintln!("{subject} preflight failed: {message}");
            1
        }
    }
}

/// The binary discovery hint used by the retired entrypoints' fail-closed
/// diagnostics. Kept public so the Python shims and their tests agree.
pub fn build_hint() -> &'static str {
    BUILD_HINT
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_exec(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_fake_toolchain(bin_dir: &Path) {
        make_exec(&bin_dir.join("rustc"), "#!/bin/sh\nprintf 'rustc-ok\\n'\n");
        make_exec(
            &bin_dir.join("cargo"),
            r#"#!/bin/sh
set -eu
rustc_out="$(rustc --version)"
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
printf '%s' "$rustc_out" > "$target/release/tofu-db"
"#,
        );
    }

    #[test]
    fn build_native_engine_candidate_resolves_cargo_home_with_stripped_path() {
        let root = scratch_dir("cargo-home-test").unwrap();
        let empty_bin = root.join("empty-bin");
        let cargo_home = root.join("cargo-home");
        let staging_release = root
            .join(tofu_manager::native_engine::ENGINE_PREPARATION_TARGET)
            .join("release");
        fs::create_dir_all(&empty_bin).unwrap();
        fs::create_dir_all(&staging_release).unwrap();
        write_fake_toolchain(&cargo_home.join("bin"));

        let env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            (
                "CARGO_HOME".into(),
                cargo_home.to_string_lossy().into_owned(),
            ),
            (
                "HOME".into(),
                root.join("no-home").to_string_lossy().into_owned(),
            ),
        ]);
        let candidate = build_native_engine_candidate(&root, &root, &env).unwrap();
        assert_eq!(candidate, staging_release.join("tofu-db"));
        assert_eq!(fs::read_to_string(&candidate).unwrap(), "rustc-ok");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn build_native_engine_candidate_resolves_home_dot_cargo_with_stripped_path() {
        let root = scratch_dir("home-cargo-test").unwrap();
        let empty_bin = root.join("empty-bin");
        let fake_home = root.join("fake-home");
        let staging_release = root
            .join(tofu_manager::native_engine::ENGINE_PREPARATION_TARGET)
            .join("release");
        fs::create_dir_all(&empty_bin).unwrap();
        fs::create_dir_all(&staging_release).unwrap();
        write_fake_toolchain(&fake_home.join(".cargo/bin"));

        let env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            // Explicitly clear any host CARGO_HOME so resolution uses HOME/.cargo/bin.
            ("CARGO_HOME".into(), String::new()),
            ("HOME".into(), fake_home.to_string_lossy().into_owned()),
        ]);
        let candidate = build_native_engine_candidate(&root, &root, &env).unwrap();
        assert_eq!(candidate, staging_release.join("tofu-db"));
        assert_eq!(fs::read_to_string(&candidate).unwrap(), "rustc-ok");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn w30_read_range_rejects_symlink_fifo_and_caps_at_budget() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.log");
        fs::write(&real, b"secret-log").unwrap();
        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(
            read_range(&link, 0).is_empty(),
            "read_range followed symlink"
        );
        assert!(
            read_tail_bytes(&link).is_empty(),
            "read_tail_bytes followed symlink"
        );

        let fifo = dir.path().join("pipe.log");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let fifo_clone = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_range(&fifo_clone, 0));
        });
        let data = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("read_range blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert!(data.is_empty());

        let large = dir.path().join("large.log");
        let total = MAX_LOG_BYTES + 4096;
        let marker = b"TAIL-MARKER-END";
        let mut f = File::create(&large).unwrap();
        f.set_len(total).unwrap();
        f.seek(SeekFrom::Start(total - marker.len() as u64))
            .unwrap();
        f.write_all(marker).unwrap();
        drop(f);

        let slice = read_range(&large, 0);
        assert_eq!(slice.len() as u64, MAX_LOG_BYTES + 1);

        let tail_bytes = read_tail_bytes(&large);
        assert_eq!(tail_bytes.len() as u64, MAX_LOG_BYTES);
        assert!(tail_bytes.ends_with(marker));

        let mut offset = MAX_LOG_BYTES - 16;
        let mut partial = String::new();
        relay_output(&large, &mut offset, &mut partial);
        assert_eq!(offset, MAX_LOG_BYTES + 1);
        partial.clear();
        relay_output(&large, &mut offset, &mut partial);
        assert_eq!(offset, MAX_LOG_BYTES + 1);
        assert!(partial.is_empty());
    }
}
