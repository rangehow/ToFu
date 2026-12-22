use crate::dispatch;
use crate::http_client::{self};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tofu_manager::fingerprint;
use tofu_manager::json::python_pretty;
use tofu_manager::log_retention;

use super::config::*;

#[derive(Debug)]
pub(super) enum EnsureError {
    ForeignProject(Vec<String>),
    Unavailable(String),
}

pub(super) fn probe_manager_health_for_project(
    config: &CtlConfig,
    project_text: &str,
) -> Result<Option<Value>, EnsureError> {
    let resp = match http_client::get_json(
        &config.supervisor_host,
        config.supervisor_port,
        "/health",
        1.5,
    ) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    if resp.status != 200 || resp.json.get("ok") != Some(&Value::Bool(true)) {
        return Ok(None);
    }
    let projects: Vec<String> = resp
        .json
        .get("projects")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if projects.iter().any(|p| p == project_text) {
        return Ok(Some(resp.json));
    }
    if !projects.is_empty() {
        return Err(EnsureError::ForeignProject(projects));
    }
    // Health endpoint without an explicit projects allowlist (e.g. minimal mock).
    Ok(Some(resp.json))
}

pub(super) fn health_matches_generation(health: &Value, expected_fp: &str) -> bool {
    match health.get("sourceFingerprint").and_then(Value::as_str) {
        Some(fp) if !fp.is_empty() => fp == expected_fp,
        _ => true,
    }
}

pub(super) fn reload_fingerprint_for_manager<'a>(health: &'a Value, expected: &'a str) -> &'a str {
    if health["protocolVersion"] == 1 && health["implementation"] == "rust" {
        if let Some(legacy) = health["sourceFingerprint"]
            .as_str()
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return legacy;
        }
    }
    expected
}

/// An id every lifecycle request carries, so the manager's `/health`, its
/// journal and its audit line can name one specific request instead of "a
/// reload happened".
pub(super) fn lifecycle_request_id(
    requester: tofu_manager::reload_request::ReloadRequester,
) -> String {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    format!(
        "{}-{}-{since_epoch}",
        requester.as_str(),
        std::process::id()
    )
}

/// Held across the spawn-to-ready window only. Concurrent `tofu ctl ensure`
/// calls contend on this advisory file lock so at most one supervisor is
/// launched per project; the loser waits for the winner's `/health` instead.
struct LaunchLock {
    file: File,
}

impl Drop for LaunchLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: `self.file` is an open descriptor owned by this lock.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
        #[cfg(windows)]
        let _ = tofu_manager::win32::unlock_file(&self.file);
    }
}

const ENSURE_LAUNCH_LOCK_FILE: &str = ".manager-launch.lock";

fn try_acquire_launch_lock(project: &Path) -> Option<LaunchLock> {
    let lock_dir = project.join("data");
    std::fs::create_dir_all(&lock_dir).ok()?;
    let lock_path = lock_dir.join(ENSURE_LAUNCH_LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(&lock_path).ok()?;
    #[cfg(unix)]
    let acquired = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    #[cfg(windows)]
    let acquired = tofu_manager::win32::lock_file(&file, true, true).is_ok();
    #[cfg(not(any(unix, windows)))]
    let acquired = true;
    acquired.then_some(LaunchLock { file })
}

enum LaunchSlot {
    Existing(Value),
    Launch(LaunchLock),
}

/// Single-flight gate before spawning: take the launch lock, recheck health
/// immediately before returning the spawn slot, and if another ensure holds
/// the lock, wait for its manager to become healthy until `deadline`.
///
/// Any live supervisor that answers `/health` owns the port even when its
/// reported generation is behind the checkout: returning a launch slot there
/// made `ensure` spawn a second `tofu-manager` that could only fail with
/// EADDRINUSE. When no health answers but the port still has listeners, wait
/// for that owner until `deadline` and otherwise refuse with the owner's PID
/// instead of launching beside it.
fn wait_for_launch_slot(
    config: &CtlConfig,
    project: &Path,
    project_text: &str,
    deadline: Instant,
) -> Result<LaunchSlot, EnsureError> {
    loop {
        if let Some(launch_lock) = try_acquire_launch_lock(project) {
            if let Some(health) = probe_manager_health_for_project(config, project_text)? {
                return Ok(LaunchSlot::Existing(health));
            }
            let owners = tofu_manager::lockstatus::listener_pids(config.supervisor_port);
            if !owners.is_empty() {
                while Instant::now() < deadline {
                    if let Some(health) = probe_manager_health_for_project(config, project_text)? {
                        return Ok(LaunchSlot::Existing(health));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                let owners = tofu_manager::lockstatus::listener_pids(config.supervisor_port);
                let owners = if owners.is_empty() {
                    "an unidentified process".to_owned()
                } else {
                    format!(
                        "pid {}",
                        owners
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                };
                return Err(EnsureError::Unavailable(format!(
                    "supervisor port {} on {} is already owned by {owners} but /health did not answer before the deadline; not launching a second manager beside it",
                    config.supervisor_port, config.supervisor_host
                )));
            }
            return Ok(LaunchSlot::Launch(launch_lock));
        }
        if let Some(health) = probe_manager_health_for_project(config, project_text)? {
            return Ok(LaunchSlot::Existing(health));
        }
        if Instant::now() >= deadline {
            return Err(EnsureError::Unavailable(format!(
                "another `tofu ctl ensure` is still launching the manager on http://{}:{}",
                config.supervisor_host, config.supervisor_port
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Settle a manager that already answers `/health`: current generation is
/// ready, an unbuilt checkout edit stays untouched, and a stale generation
/// with a matching candidate is promoted in place.
fn settle_existing_manager(
    config: &CtlConfig,
    project: &Path,
    project_text: &str,
    checkout_fp: Option<&str>,
    expected_fp: &str,
    timeout_secs: f64,
    health: Value,
) -> Result<Value, EnsureError> {
    if health_matches_generation(&health, expected_fp) {
        return Ok(health);
    }
    // In a source checkout, unbuilt edits under `packages/tofu-manager/`
    // advance `expected_fp` immediately before any new candidate binary
    // exists on disk. When the live manager is already healthy and no
    // installed/built candidate matches `expected_fp`, return Ok without
    // spamming doomed `POST /reload` 409 requests every 60s via `ctl
    // ensure`, while reloading immediately once a matching binary appears.
    let reload_target_fp = reload_fingerprint_for_manager(&health, expected_fp);
    let is_legacy_protocol_upgrade = reload_target_fp != expected_fp;
    if checkout_fp.is_some()
        && !is_legacy_protocol_upgrade
        && !tofu_manager::http::has_reload_candidate_matching(project, expected_fp)
    {
        return Ok(health);
    }
    // Manager is running an older generation: trigger in-place reload and poll.
    //
    // This promotion is IMPLICIT — nobody typed "reload"; an incidental
    // `tofu` command noticed the checkout's generation was ahead. It is
    // therefore named, not hidden: the request says `ctl_ensure` in the
    // manager's closed requester set, carries a requestId, and the manager
    // journals it before the exec so the image it creates can answer who
    // asked. On 2026-12-13 22:16:03 the same promotion re-exec'd pid 3683
    // onto a release build written 25.8s earlier and nothing, anywhere,
    // named it.
    let requester = tofu_manager::reload_request::ReloadRequester::CtlEnsure;
    let request_id = lifecycle_request_id(requester);
    // Say it on the operator's own terminal as well: a command that promotes
    // a build it did not make is the one case where a reload must not be
    // discovered afterwards by noticing the PID changed.
    let live_fp = reload_fingerprint_for_manager(&health, expected_fp);
    eprintln!(
        "tofu: the serving manager is at generation {} and the checkout at {}; promoting the built image (requestedBy={} requestId={request_id})",
        tofu_core_utils::bytes_util::truncate_chars_str(live_fp, 12),
        tofu_core_utils::bytes_util::truncate_chars_str(expected_fp, 12),
        requester.as_str(),
    );
    let reload_body = json!({
        "projectPath": project_text,
        "expectedFingerprint": reload_target_fp,
        "source": config.source,
        "requestedBy": requester.as_str(),
        "requestId": request_id,
    });
    let reload_resp = http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        "/reload",
        &reload_body,
        DEFAULT_RELOAD_TIMEOUT_SECS,
    )
    .map_err(|err| {
        EnsureError::Unavailable(format!("cannot refresh stale lifecycle manager: {err}"))
    })?;
    if reload_resp.json.get("ok") != Some(&Value::Bool(true)) {
        let msg = reload_resp
            .json
            .get("message")
            .or_else(|| reload_resp.json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("reload refused");
        return Err(EnsureError::Unavailable(format!(
            "cannot refresh stale lifecycle manager: {msg}"
        )));
    }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(8.0));
    while Instant::now() < deadline {
        if let Some(refreshed) = probe_manager_health_for_project(config, project_text)? {
            if health_matches_generation(&refreshed, expected_fp) {
                return Ok(refreshed);
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(EnsureError::Unavailable(
        "lifecycle manager restarted but did not report the current source generation".into(),
    ))
}

pub(super) fn ensure_manager_ready(
    config: &CtlConfig,
    timeout_secs: f64,
    allow_launch: bool,
) -> Result<Value, EnsureError> {
    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let (checkout_fp, expected_fp) = match fingerprint::checkout_source_fingerprint(&project) {
        Ok(Some(digest)) => (Some(digest.clone()), digest),
        Ok(None) => (None, fingerprint::installed_source_fingerprint().to_owned()),
        Err(_) => (None, String::new()),
    };
    if expected_fp.is_empty() {
        return Err(EnsureError::Unavailable(
            "could not read the native manager source inputs".into(),
        ));
    }

    if let Some(health) = probe_manager_health_for_project(config, &project_text)? {
        return settle_existing_manager(
            config,
            &project,
            &project_text,
            checkout_fp.as_deref(),
            &expected_fp,
            timeout_secs,
            health,
        );
    }

    if !allow_launch {
        return Err(EnsureError::Unavailable(format!(
            "manager is not running on http://{}:{}",
            config.supervisor_host, config.supervisor_port
        )));
    }

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(5.0));
    let _launch_lock = match wait_for_launch_slot(config, &project, &project_text, deadline)? {
        LaunchSlot::Existing(health) => {
            return settle_existing_manager(
                config,
                &project,
                &project_text,
                checkout_fp.as_deref(),
                &expected_fp,
                timeout_secs,
                health,
            )
        }
        LaunchSlot::Launch(launch_lock) => launch_lock,
    };
    let manager_bin = resolve_manager_launcher(&project)?;
    let log_dir = project.join("logs");
    let _ = log_retention::ensure_private_log_directory(&log_dir);
    let log_path = log_dir.join("server-manager.log");
    let mut log_opts = OpenOptions::new();
    log_opts.create(true).append(true);
    #[cfg(unix)]
    log_opts.mode(log_retention::LOG_FILE_MODE);
    let (stdout_cfg, stderr_cfg) = match log_opts.open(&log_path) {
        Ok(file) => match file.try_clone() {
            Ok(err_file) => (Stdio::from(file), Stdio::from(err_file)),
            Err(_) => (Stdio::from(file), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    };

    let mut cmd = Command::new(&manager_bin);
    cmd.arg("manager")
        .arg("--source-root")
        .arg(&project)
        .current_dir(&project)
        .env("TOFU_SUPERVISOR_PROJECTS", &project_text)
        .env("TOFU_SUPERVISOR_HOST", &config.supervisor_host)
        .env("TOFU_SUPERVISOR_PORT", config.supervisor_port.to_string())
        .stdin(Stdio::null())
        .stdout(stdout_cfg)
        .stderr(stderr_cfg);
    if std::env::var_os("TOFU_SERVER_BINARY")
        .filter(|v| !v.is_empty())
        .is_none()
    {
        let published_server = project
            .join("data/releases/current")
            .join(tofu_manager::win32::exe_name("tofu-server"));
        if dispatch::is_executable_file(&published_server) {
            cmd.env("TOFU_SERVER_BINARY", &published_server);
        }
    }
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe and detaches the manager daemon into
    // its own session so terminal SIGHUP cannot terminate it.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: detach from parent
        // console Ctrl-C delivery without flashing a console window.
        cmd.creation_flags(tofu_manager::win32::CREATE_NO_WINDOW | 0x0000_0200);
    }
    let mut child = cmd.spawn().map_err(|err| {
        EnsureError::Unavailable(format!(
            "cannot launch manager ({}): {err}",
            manager_bin.display()
        ))
    })?;

    let mut early_exit: Option<std::process::ExitStatus> = None;
    while Instant::now() < deadline {
        if let Some(health) = probe_manager_health_for_project(config, &project_text)? {
            if health_matches_generation(&health, &expected_fp) {
                return Ok(health);
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            if let Some(health) = probe_manager_health_for_project(config, &project_text)? {
                if health_matches_generation(&health, &expected_fp) {
                    return Ok(health);
                }
            }
            early_exit = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let detail = match early_exit {
        Some(status) => format!("manager exited early ({status})"),
        None => "timed out waiting for manager /health".into(),
    };
    Err(EnsureError::Unavailable(format!(
        "manager did not become ready on http://{}:{}; {detail}; log: {}",
        config.supervisor_host,
        config.supervisor_port,
        log_path.display()
    )))
}

pub(super) fn resolve_manager_launcher(project: &Path) -> Result<PathBuf, EnsureError> {
    if let Some(raw) = std::env::var_os("TOFU_MANAGER_BINARY").filter(|v| !v.is_empty()) {
        let explicit = PathBuf::from(&raw);
        if dispatch::is_executable_file(&explicit) {
            return Ok(explicit);
        }
        return Err(EnsureError::Unavailable(format!(
            "TOFU_MANAGER_BINARY='{}' is not an executable file",
            explicit.display()
        )));
    }
    let published = project
        .join("data/releases/manager-current")
        .join(tofu_manager::win32::exe_name("tofu-manager"));
    if dispatch::is_executable_file(&published) {
        return Ok(published);
    }
    if let Some(spec) = dispatch::BINARY_CATALOG
        .iter()
        .find(|spec| spec.binary == "tofu-manager")
    {
        if let Ok(resolved) = dispatch::resolve_binary(spec, Some(project)) {
            return Ok(resolved.path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if dispatch::is_executable_file(&exe) {
            return Ok(exe);
        }
    }
    Err(EnsureError::Unavailable(
        "could not locate tofu-manager or current tofu executable; build with: cargo build --release -p tofu-manager".into(),
    ))
}

pub(super) fn emit_ensure_error(config: &CtlConfig, err: EnsureError) -> i32 {
    match err {
        EnsureError::ForeignProject(projects) => {
            let msg = format!(
                "the lifecycle manager on http://{}:{} serves {}, not {}. Nothing was changed. \
                 Give this checkout its own manager port (TOFU_SUPERVISOR_PORT) and server PORT.",
                config.supervisor_host,
                config.supervisor_port,
                projects.join(", "),
                config.canonical_project().display()
            );
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({"ok": false, "error": msg, "projects": projects}))
                );
            } else {
                eprintln!("Refused: {msg}");
            }
            2
        }
        EnsureError::Unavailable(msg) => {
            if config.json {
                println!("{}", python_pretty(&json!({"ok": false, "error": msg})));
            } else {
                eprintln!("Tofu manager unavailable: {msg}");
                eprintln!("Diagnose: tofu doctor");
            }
            1
        }
    }
}

pub(super) fn cmd_ensure(config: &CtlConfig, args: &[String]) -> i32 {
    let mut no_launch = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-launch" => {
                no_launch = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu ctl ensure [--no-launch] [--project PATH] [--supervisor-port N] [--timeout SEC] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl ensure`");
                return 2;
            }
        }
    }

    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_ENSURE_TIMEOUT_SECS);
    match ensure_manager_ready(config, timeout, !no_launch) {
        Ok(health) => {
            if config.json {
                println!("{}", python_pretty(&health));
            }
            0
        }
        Err(err) => emit_ensure_error(config, err),
    }
}

pub(super) fn cmd_reload(config: &CtlConfig, args: &[String]) -> i32 {
    let mut expected_fingerprint: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--expected-fingerprint" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --expected-fingerprint requires a digest");
                    return 2;
                };
                expected_fingerprint = Some(val.clone());
                i += 2;
            }
            s if s.starts_with("--expected-fingerprint=") => {
                expected_fingerprint = Some(s["--expected-fingerprint=".len()..].to_owned());
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu ctl reload [--expected-fingerprint HEX] [--project PATH] [--supervisor-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl reload`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let expected = expected_fingerprint
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fingerprint::supervisor_source_fingerprint(&project));
    let body = json!({
        "projectPath": project.to_string_lossy(),
        "expectedFingerprint": expected,
        "source": config.source,
        "requestedBy": tofu_manager::reload_request::ReloadRequester::Api.as_str(),
        "requestId": lifecycle_request_id(tofu_manager::reload_request::ReloadRequester::Api),
    });
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_RELOAD_TIMEOUT_SECS);
    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        "/reload",
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => return emit_manager_unavailable(config, "reload", &err),
    };

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if config.json {
        println!("{}", python_pretty(&resp.json));
    } else if ok {
        let reloading = resp.json.get("reloading") == Some(&Value::Bool(true));
        if reloading {
            println!(
                "Supervisor reload accepted (generation {}).",
                tofu_core_utils::bytes_util::truncate_chars_str(&expected, 12)
            );
        } else {
            println!(
                "Supervisor is already at generation {}.",
                tofu_core_utils::bytes_util::truncate_chars_str(&expected, 12)
            );
        }
    } else {
        let msg = resp
            .json
            .get("message")
            .or_else(|| resp.json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("reload refused");
        eprintln!("Supervisor reload failed: {msg}");
    }
    if ok {
        0
    } else {
        1
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn scratch_project(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let dir =
            std::env::temp_dir().join(format!("tofu-ensure-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn serve_health_once(listener: TcpListener, projects: String, fp: String) {
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let body = format!(
                    "{{\"ok\":true,\"projects\":[\"{projects}\"],\"sourceFingerprint\":\"{fp}\"}}"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
    }

    #[test]
    fn concurrent_ensure_launch_lock_is_single_flight() {
        let project = scratch_project("lock");
        let first = try_acquire_launch_lock(&project).expect("first ensure takes the lock");
        let contender_project = project.clone();
        let second = std::thread::spawn(move || try_acquire_launch_lock(&contender_project));
        assert!(second.join().unwrap().is_none());
        drop(first);
        assert!(try_acquire_launch_lock(&project).is_some());
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn second_ensure_returns_the_first_launches_health_instead_of_spawning_again() {
        let project = scratch_project("slot");
        let held = try_acquire_launch_lock(&project).expect("another ensure is launching");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let project_text = project.to_string_lossy().into_owned();
        let expected_fp = "f".repeat(64);
        serve_health_once(listener, project_text.clone(), expected_fp.clone());
        let config = CtlConfig {
            project: project.clone(),
            supervisor_host: "127.0.0.1".into(),
            supervisor_port: port,
            json: false,
            source: "tofu-ctl".into(),
            timeout_override: None,
            check_inherited_env: false,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let slot = wait_for_launch_slot(&config, &project, &project_text, deadline)
            .expect("waiter observes the healthy manager");
        match slot {
            LaunchSlot::Existing(health) => {
                assert_eq!(health["ok"], Value::Bool(true));
                assert_eq!(health["sourceFingerprint"], Value::String(expected_fp));
            }
            LaunchSlot::Launch(_) => panic!("concurrent ensure must not get a spawn slot"),
        }
        drop(held);
        let _ = std::fs::remove_dir_all(&project);
    }

    fn unreachable_config(project: &Path, port: u16) -> CtlConfig {
        CtlConfig {
            project: project.to_path_buf(),
            supervisor_host: "127.0.0.1".into(),
            supervisor_port: port,
            json: false,
            source: "tofu-ctl".into(),
            timeout_override: None,
            check_inherited_env: false,
        }
    }

    #[test]
    fn stale_generation_health_returns_existing_supervisor_not_a_spawn_slot() {
        let project = scratch_project("stale");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let project_text = project.to_string_lossy().into_owned();
        let reported_fp = "e".repeat(64);
        serve_health_once(listener, project_text.clone(), reported_fp.clone());
        let config = unreachable_config(&project, port);
        let deadline = Instant::now() + Duration::from_secs(5);
        match wait_for_launch_slot(&config, &project, &project_text, deadline)
            .expect("an answering manager is observed")
        {
            LaunchSlot::Existing(health) => {
                assert_eq!(health["sourceFingerprint"], Value::String(reported_fp));
            }
            LaunchSlot::Launch(_) => panic!(
                "a live supervisor at another generation owns the port; ensure must not spawn a second one"
            ),
        }
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn occupied_supervisor_port_refuses_with_owner_pid_instead_of_spawning_beside_it() {
        let project = scratch_project("occupied");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let server = std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => drop(stream),
                    Err(_) => break,
                }
            }
        });
        let project_text = project.to_string_lossy().into_owned();
        let config = unreachable_config(&project, port);
        let deadline = Instant::now() + Duration::from_millis(400);
        let error = match wait_for_launch_slot(&config, &project, &project_text, deadline) {
            Ok(LaunchSlot::Existing(_)) => panic!("unresponsive listener must not answer /health"),
            Ok(LaunchSlot::Launch(_)) => {
                panic!("an occupied port must never receive a second manager launch slot")
            }
            Err(error) => error,
        };
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();
        match error {
            EnsureError::Unavailable(message) => {
                assert!(
                    message.contains(&format!("pid {}", std::process::id())),
                    "refusal must name the port owner pid: {message}"
                );
                assert!(
                    message.contains("not launching a second manager"),
                    "refusal must say no second manager was launched: {message}"
                );
            }
            other => panic!("expected attributable refusal, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&project);
    }
}
