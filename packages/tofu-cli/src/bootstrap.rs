//! Native Rust smart launcher with SIGKILL watchdog & LLM-guided dependency repair.
//!
//! Replaces `bootstrap_pkg/launcher.py` (575L) and `bootstrap.py` CLI natively
//! inside `tofu bootstrap`.

use crate::bootstrap_install;
use crate::bootstrap_providers;
use crate::bootstrap_status::{self, EventBus, StatusServer, StatusServerOptions};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tofu_manager::envpolicy::Env;
use tofu_manager::log_retention;
use tofu_manager::resource_policy;

pub const MAX_REPAIR_ROUNDS: usize = 10;
pub const MAX_EXTERNAL_KILL_RELAUNCHES: usize = 5;
const STDERR_TAIL_BYTES: usize = 65536;

static ACTIVE_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn forward_signal_to_child(sig: libc::c_int) {
    let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    } else {
        INTERRUPTED.store(true, Ordering::SeqCst);
    }
}

/// True when the serving process died from SIGKILL (`-9` or shell-style `137`).
pub fn is_external_kill(rc: i32) -> bool {
    rc == -9 || rc == 137
}

fn format_local_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Write durable SIGKILL evidence to stderr and `<project>/logs/watchdog.log` (0600).
pub fn log_external_kill(project: &Path, rc: i32) {
    let line = format!(
        "{} [bootstrap] tofu-server SIGKILLed (exit {rc}) — almost always the \
         container OOM killer (shared cgroup, zero swap). See \
         logs/cgroup_pressure.log for the pressure curve; restarting.",
        format_local_timestamp()
    );
    eprintln!("{line}");
    let log_dir = project.join("logs");
    if let Err(err) = log_retention::ensure_private_log_directory(&log_dir) {
        eprintln!("[bootstrap] could not write watchdog.log: {err}");
        return;
    }
    let payload = format!("{line}\n");
    if let Err(err) = log_retention::append_bytes_locked(
        &log_dir.join("watchdog.log"),
        payload.as_bytes(),
        log_retention::LOG_FILE_MODE,
    ) {
        eprintln!("[bootstrap] could not write watchdog.log: {err}");
    }
}

fn truncate_tail_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_owned()
}

pub enum StartOutcome {
    CleanExit,
    Crashed { stderr_tail: String, rc: i32 },
}

fn resolve_server_python(project: &Path, explicit: Option<&str>) -> String {
    if let Some(p) = explicit {
        return p.to_owned();
    }
    if let Ok(text) = fs::read_to_string(project.join(".tofu_env.json")) {
        if let Ok(doc) = serde_json::from_str::<Value>(&text) {
            if let Some(py) = doc.get("python").and_then(Value::as_str) {
                if crate::dispatch::is_executable_file(Path::new(py)) {
                    return py.to_owned();
                }
            }
        }
    }
    for rel in [".venv/bin/python3", ".venv/bin/python"] {
        let cand = project.join(rel);
        if crate::dispatch::is_executable_file(&cand) {
            return cand.to_string_lossy().into_owned();
        }
    }
    "python3".into()
}

fn export_marker_env_paths(project: &Path, env: &mut Env) {
    let marker = project.join(".tofu_env.json");
    let Ok(text) = fs::read_to_string(&marker) else {
        return;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let env_prefix = doc.get("env_prefix").and_then(Value::as_str).unwrap_or("");
    let backend = doc.get("backend").and_then(Value::as_str).unwrap_or("");
    let env_name = doc.get("env_name").and_then(Value::as_str).unwrap_or("");
    if env_prefix.is_empty() || !Path::new(env_prefix).is_dir() {
        return;
    }
    let env_bin = Path::new(env_prefix).join("bin");
    if env_bin.is_dir() {
        let bin_str = env_bin.to_string_lossy().into_owned();
        let cur = env.get("PATH").cloned().unwrap_or_default();
        if !cur.split(':').any(|p| p == bin_str) {
            let next = if cur.is_empty() {
                bin_str
            } else {
                format!("{bin_str}:{cur}")
            };
            env.insert("PATH".into(), next);
        }
    }
    if backend != "uv" {
        env.entry("CONDA_PREFIX".into())
            .or_insert_with(|| env_prefix.to_owned());
        if !env_name.is_empty() {
            env.entry("CONDA_DEFAULT_ENV".into())
                .or_insert_with(|| env_name.to_owned());
        }
    }
}

/// Launch the Rust `tofu-server` composition as a supervised foreground child,
/// forwarding stdout and capturing a 64 KiB rolling tail of stderr.
pub fn try_start_server(
    project: &Path,
    binary: &Path,
    argv: &[String],
    base_env: &Env,
) -> StartOutcome {
    let mut env = base_env.clone();
    env.insert(
        "TOFU_PROJECT_PATH".into(),
        project.to_string_lossy().into_owned(),
    );
    export_marker_env_paths(project, &mut env);
    resource_policy::install_process_resource_defaults(project, &mut env, None);
    env.insert("_TOFU_VIA_BOOTSTRAP".into(), "1".into());
    env.insert("TOFU_SERVER_WORKER".into(), "1".into());
    env.insert("TOFU_MANAGED_BY".into(), "bootstrap".into());
    env.insert(
        "BOOTSTRAP_LAUNCHER_PID".into(),
        std::process::id().to_string(),
    );

    let mut child = match Command::new(binary)
        .args(argv)
        .current_dir(project)
        .env_clear()
        .envs(&env)
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            return StartOutcome::Crashed {
                stderr_tail: format!("Failed to spawn tofu-server ({}): {err}", binary.display()),
                rc: 127,
            };
        }
    };

    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let reader_handle = child.stderr.take().map(|pipe| {
        let tail_ref = stderr_tail.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let mut read_total = 0usize;
                let mut eof = false;
                while read_total < 4096 {
                    let available = match reader.fill_buf() {
                        Ok([]) => {
                            eof = true;
                            break;
                        }
                        Ok(a) => a,
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    };
                    let remaining = 4096 - read_total;
                    let slice = &available[..available.len().min(remaining)];
                    if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                        buf.extend_from_slice(&slice[..=nl]);
                        reader.consume(nl + 1);
                        break;
                    }
                    let n = slice.len();
                    buf.extend_from_slice(slice);
                    reader.consume(n);
                    read_total += n;
                }
                if buf.is_empty() && eof {
                    break;
                }
                let text = String::from_utf8_lossy(&buf);
                {
                    let mut err = io::stderr().lock();
                    let _ = err.write_all(text.as_bytes());
                    let _ = err.flush();
                }
                let mut guard = tail_ref.lock().unwrap_or_else(|e| e.into_inner());
                guard.push_str(&text);
                if guard.len() > STDERR_TAIL_BYTES {
                    *guard = truncate_tail_utf8(&guard, STDERR_TAIL_BYTES);
                }
                if eof {
                    break;
                }
            }
        })
    });

    ACTIVE_CHILD_PID.store(child.id() as i32, Ordering::SeqCst);
    let prev_int = unsafe {
        libc::signal(
            libc::SIGINT,
            forward_signal_to_child as *const () as libc::sighandler_t,
        )
    };
    let prev_term = unsafe {
        libc::signal(
            libc::SIGTERM,
            forward_signal_to_child as *const () as libc::sighandler_t,
        )
    };

    let status = child.wait();
    ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGINT, prev_int);
        libc::signal(libc::SIGTERM, prev_term);
    }

    if let Some(handle) = reader_handle {
        let _ = handle.join();
    }

    let rc = match status {
        Ok(st) => {
            if let Some(c) = st.code() {
                c
            } else if let Some(sig) = st.signal() {
                -sig
            } else {
                1
            }
        }
        Err(_) => 1,
    };

    if matches!(rc, 0 | 130 | 143) || rc == -libc::SIGINT || rc == -libc::SIGTERM {
        return StartOutcome::CleanExit;
    }

    let tail = stderr_tail
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    StartOutcome::Crashed {
        stderr_tail: tail,
        rc,
    }
}

fn keep_alive_until_interrupt(
    mut server: Option<StatusServer>,
    restart_requested: &Arc<AtomicBool>,
) -> bool {
    if server.is_none() {
        return false;
    }
    eprintln!("[bootstrap] Status page still running. Press Ctrl+C to exit.");
    INTERRUPTED.store(false, Ordering::SeqCst);
    let prev_int = unsafe {
        libc::signal(
            libc::SIGINT,
            forward_signal_to_child as *const () as libc::sighandler_t,
        )
    };
    let prev_term = unsafe {
        libc::signal(
            libc::SIGTERM,
            forward_signal_to_child as *const () as libc::sighandler_t,
        )
    };
    let mut should_restart = false;
    while !INTERRUPTED.load(Ordering::SeqCst) {
        if restart_requested.swap(false, Ordering::SeqCst) {
            eprintln!("[bootstrap] 🔄 Restart requested via API config form.");
            should_restart = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    unsafe {
        libc::signal(libc::SIGINT, prev_int);
        libc::signal(libc::SIGTERM, prev_term);
    }
    if let Some(ref mut srv) = server {
        srv.shutdown();
    }
    should_restart
}

fn print_help() {
    println!(
        "\
usage: python bootstrap.py

Start Tofu with automatic dependency diagnosis and bounded repair.
Server configuration is read from the environment and project .env.
This repair launcher does not accept server command-line options.

For normal managed startup, prefer: tofu-server serve
For lifecycle diagnostics, run:  python serverctl.py doctor
For this help, run:              python bootstrap.py --help"
    );
}

fn run_bootstrap_loop(project: &Path, python_override: Option<&str>) -> i32 {
    loop {
        let env = match bootstrap_status::load_dotenv_into_env(project) {
            Ok(env) => env,
            Err(err) => {
                eprintln!("[bootstrap] Invalid project .env: {err}");
                eprintln!(
                    "[bootstrap] Fix or replace the project .env, then run `python serverctl.py doctor`."
                );
                return 2;
            }
        };
        let cfg = match bootstrap_status::get_config(&env) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("[bootstrap] ❌ Invalid startup configuration: {err}");
                eprintln!(
                    "[bootstrap] Fix PORT in the project .env, then run `python serverctl.py doctor`."
                );
                return 2;
            }
        };
        let host = cfg.host.clone();
        let port = cfg.port;
        let has_llm = !cfg.api_keys.is_empty();
        let python = resolve_server_python(project, python_override);
        let prefix = bootstrap_install::python_sys_prefix(&python).unwrap_or_default();
        // Pre-bind configured endpoint strictly: never shift ports implicitly.
        if let Err(exc) = TcpListener::bind((host.as_str(), port)) {
            let doctor = format!("{python} {} doctor", project.join("serverctl.py").display());
            eprintln!("[bootstrap] ❌ Cannot bind configured endpoint {host}:{port}: {exc}");
            eprintln!(
                "[bootstrap] Refusing to switch ports implicitly. A running Tofu \
                 instance or another process may own this endpoint."
            );
            eprintln!(
                "[bootstrap] Diagnose ownership with: {doctor}\n\
                 [bootstrap] To choose another endpoint, change PORT explicitly \
                 in the project .env."
            );
            return 1;
        }

        let server_binary = match tofu_manager::server_binary::discover(project, project, &env) {
            Some(binary) => binary,
            None => {
                eprintln!(
                    "[bootstrap] ❌ Rust serving binary 'tofu-server' not found. Build it with: {}",
                    tofu_manager::server_binary::BUILD_HINT
                );
                return 1;
            }
        };
        let server_argv =
            match tofu_manager::server_binary::serve_argv(&format!("{host}:{port}"), &[]) {
                Ok(argv) => argv,
                Err(error) => {
                    eprintln!("[bootstrap] ❌ {error}");
                    return 2;
                }
            };

        eprintln!("[bootstrap] 🚀 Starting Tofu (host={host}, port={port})…");

        let (mut stderr_text, mut rc) =
            match try_start_server(project, &server_binary, &server_argv, &env) {
                StartOutcome::CleanExit => return 0,
                StartOutcome::Crashed { stderr_tail, rc } => (stderr_tail, rc),
            };

        // SIGKILL (OOM / external reaper): log & auto-relaunch with linear capped backoff.
        if is_external_kill(rc) {
            let mut survived_to_repair = None;
            for attempt in 1..=MAX_EXTERNAL_KILL_RELAUNCHES {
                log_external_kill(project, rc);
                let backoff = (5 * attempt).min(30);
                eprintln!(
                    "[bootstrap] 🔄 relaunching after SIGKILL \
                     (attempt {attempt}/{MAX_EXTERNAL_KILL_RELAUNCHES}, backoff {backoff}s)…"
                );
                std::thread::sleep(Duration::from_secs(backoff as u64));
                match try_start_server(project, &server_binary, &server_argv, &env) {
                    StartOutcome::CleanExit => return 0,
                    StartOutcome::Crashed {
                        stderr_tail: next_err,
                        rc: next_rc,
                    } => {
                        rc = next_rc;
                        if is_external_kill(next_rc) {
                            continue;
                        }
                        eprintln!(
                            "[bootstrap] ⚠ relaunched server crashed differently \
                             (exit {next_rc}) — entering repair mode."
                        );
                        survived_to_repair = Some((next_err, next_rc));
                        break;
                    }
                }
            }
            match survived_to_repair {
                Some((err, code)) => {
                    stderr_text = err;
                    rc = code;
                }
                None => {
                    eprintln!(
                        "[bootstrap] ❌ tofu-server SIGKILLed {MAX_EXTERNAL_KILL_RELAUNCHES}× in a row — \
                         giving up. The container is under sustained memory pressure; \
                         see logs/cgroup_pressure.log and lib/cgroup_guard.py."
                    );
                    return 137;
                }
            }
        }

        // Enter repair mode.
        eprintln!(
            "[bootstrap] ⚠ tofu-server crashed (exit code {rc}). Entering dependency repair mode…"
        );

        let mut bus = Arc::new(EventBus::new());
        let restart_requested = Arc::new(AtomicBool::new(false));
        let start_status = |b: &Arc<EventBus>| {
            StatusServer::start(
                &host,
                port,
                b.clone(),
                restart_requested.clone(),
                StatusServerOptions {
                    project: project.to_path_buf(),
                    skip_discovery: false,
                    empty_templates: false,
                },
            )
        };
        let mut status_server = start_status(&bus);

        bus.emit_json(
            "phase",
            &json!({
                "id": "crash-0",
                "label": "💥 Server crashed on startup",
                "status": "error",
                "detail": format!("Exit code {rc}"),
            }),
        );
        bus.emit("error_text", &truncate_tail_utf8(&stderr_text, 3000));

        // Fast path 1: mypyc broken extensions
        if bootstrap_install::is_mypyc_error(&stderr_text)
            && bootstrap_install::try_fix_mypyc(project, &python, &stderr_text, &bus)
        {
            bus.emit_json(
                "phase",
                &json!({
                    "id": "mypyc-retry",
                    "label": "🔄 Retrying tofu-server after mypyc fix…",
                    "status": "active",
                }),
            );
            bus.emit("log", "Restarting tofu-server…");
            bus.emit_json(
                "phase",
                &json!({
                    "id": "handoff-mypyc",
                    "label": "🔄 Handing off to tofu-server — this may take a moment…",
                    "status": "active",
                    "detail": "The server is starting up (database init, migrations, etc.).",
                }),
            );
            std::thread::sleep(Duration::from_millis(500));
            if let Some(mut srv) = status_server.take() {
                srv.shutdown();
            }

            match try_start_server(project, &server_binary, &server_argv, &env) {
                StartOutcome::CleanExit => return 0,
                StartOutcome::Crashed {
                    stderr_tail: next_err,
                    rc: next_rc,
                } => {
                    stderr_text = next_err;
                    rc = next_rc;
                }
            }
            bus = Arc::new(EventBus::new());
            status_server = start_status(&bus);
            bus.emit_json(
                "phase",
                &json!({
                    "id": "mypyc-retry",
                    "label": "🔄 Still failing after mypyc fix",
                    "status": "error",
                    "detail": format!("Exit code {rc}"),
                }),
            );
            bus.emit("error_text", &truncate_tail_utf8(&stderr_text, 3000));
        }

        // Fast path 2: requirements.txt (no LLM needed)
        if bootstrap_install::is_import_or_package_error(&stderr_text)
            && bootstrap_install::try_requirements_txt(project, &python, &prefix, &bus)
        {
            bus.emit_json(
                "phase",
                &json!({
                    "id": "reqtxt-retry",
                    "label": "🔄 Retrying tofu-server after requirements.txt install…",
                    "status": "active",
                }),
            );
            bus.emit("log", "Restarting tofu-server…");
            bus.emit_json(
                "phase",
                &json!({
                    "id": "handoff",
                    "label": "🔄 Handing off to tofu-server — this may take a moment…",
                    "status": "active",
                    "detail": "The server is starting up (database init, migrations, etc.).",
                }),
            );
            std::thread::sleep(Duration::from_millis(500));
            if let Some(mut srv) = status_server.take() {
                srv.shutdown();
            }

            match try_start_server(project, &server_binary, &server_argv, &env) {
                StartOutcome::CleanExit => return 0,
                StartOutcome::Crashed {
                    stderr_tail: next_err,
                    rc: next_rc,
                } => {
                    stderr_text = next_err;
                    rc = next_rc;
                }
            }
            bus = Arc::new(EventBus::new());
            status_server = start_status(&bus);
            if bootstrap_install::is_import_or_package_error(&stderr_text) {
                eprintln!("[bootstrap] ⚠ Still failing after requirements.txt install.");
                bus.emit_json(
                    "phase",
                    &json!({
                        "id": "reqtxt-retry",
                        "label": "🔄 Still failing after requirements.txt — trying LLM diagnosis…",
                        "status": "error",
                    }),
                );
                bus.emit("error_text", &truncate_tail_utf8(&stderr_text, 3000));
            } else {
                bus.emit_json(
                    "phase",
                    &json!({
                        "id": "reqtxt-retry",
                        "label": "🔄 Still failing (non-dependency error)",
                        "status": "error",
                        "detail": format!("Exit code {rc}"),
                    }),
                );
                bus.emit("error_text", &truncate_tail_utf8(&stderr_text, 3000));
                if !has_llm {
                    bus.emit_json(
                        "done",
                        &json!({
                            "success": false,
                            "reason": "Server still crashing after installing requirements.txt. The error does not look like a missing-package issue.",
                            "hint": "Check the error log above. You may also need to configure LLM API credentials in .env (LLM_API_KEY, LLM_BASE_URL) for smarter auto-diagnosis.",
                        }),
                    );
                    eprintln!("[bootstrap] ❌ Non-dependency error and no LLM API configured.");
                    if keep_alive_until_interrupt(status_server, &restart_requested) {
                        continue;
                    }
                    return 0;
                }
            }
        }

        if !has_llm {
            let hint = "No LLM API key configured — cannot auto-diagnose.\n\n\
                        To fix manually:\n  1. pip install -r requirements.txt\n  \
                        2. Configure LLM credentials in .env:\n     LLM_API_KEY=sk-your-key-here\n     \
                        LLM_BASE_URL=https://api.openai.com/v1\n  3. Re-run: tofu-server serve";
            bus.emit("log", hint);
            bus.emit_json(
                "done",
                &json!({
                    "success": false,
                    "reason": "No LLM API key configured. Cannot auto-diagnose the error.",
                    "hint": "Set LLM_API_KEY and LLM_BASE_URL in .env, then run \"pip install -r requirements.txt\" and \"tofu-server serve\".",
                }),
            );
            eprintln!(
                "[bootstrap] ❌ No LLM API key configured. Set LLM_API_KEY in .env and retry."
            );
            if keep_alive_until_interrupt(status_server, &restart_requested) {
                continue;
            }
            return 0;
        }

        // LLM-guided repair loop
        bus.emit_json("round", &json!({"current": 1, "max": MAX_REPAIR_ROUNDS}));
        let mut installed_so_far: Vec<String> = Vec::new();
        let mut prev_error = String::new();
        let mut restart_loop = false;
        let mut gave_up = true;

        for round_num in 1..=MAX_REPAIR_ROUNDS {
            bus.emit_json(
                "round",
                &json!({"current": round_num, "max": MAX_REPAIR_ROUNDS}),
            );
            bus.emit_json(
                "phase",
                &json!({
                    "id": format!("llm-{round_num}"),
                    "label": format!("🤖 Round {round_num}: Asking LLM to diagnose…"),
                    "status": "active",
                }),
            );
            bus.emit(
                "log",
                &format!("── Round {round_num}/{MAX_REPAIR_ROUNDS} ──"),
            );

            let mut context = stderr_text.clone();
            if !installed_so_far.is_empty() {
                context.push_str(&format!(
                    "\n\n[CONTEXT] Already installed in previous rounds: {}",
                    installed_so_far.join(", ")
                ));
            }
            let result = bootstrap_status::call_llm_diagnosis(&context, &cfg, &env);
            let diagnosis = if result.diagnosis.is_empty() {
                "No diagnosis available.".to_owned()
            } else {
                result.diagnosis
            };
            let packages = result.packages;
            let unresolvable = result.unresolvable;

            bus.emit_json(
                "diagnosis",
                &json!({
                    "diagnosis": diagnosis,
                    "packages": packages,
                    "unresolvable": unresolvable,
                }),
            );
            let detail_preview: String = diagnosis.chars().take(200).collect();
            bus.emit_json(
                "phase",
                &json!({
                    "id": format!("llm-{round_num}"),
                    "label": format!("🤖 Round {round_num}: Diagnosis complete"),
                    "status": "done",
                    "detail": detail_preview,
                }),
            );

            if unresolvable {
                bus.emit(
                    "log",
                    &format!("LLM says this error is not fixable via pip: {diagnosis}"),
                );
                bus.emit_json("done", &json!({"success": false, "reason": diagnosis}));
                eprintln!("[bootstrap] ❌ Unresolvable error: {diagnosis}");
                restart_loop = keep_alive_until_interrupt(status_server.take(), &restart_requested);
                gave_up = false;
                break;
            }

            if packages.is_empty() {
                bus.emit(
                    "log",
                    "LLM did not suggest any packages. Retrying with raw error…",
                );
                if round_num >= 3 {
                    bus.emit_json(
                        "done",
                        &json!({
                            "success": false,
                            "reason": "LLM could not determine which packages to install.",
                        }),
                    );
                    restart_loop =
                        keep_alive_until_interrupt(status_server.take(), &restart_requested);
                    gave_up = false;
                    break;
                }
                continue;
            }

            let new_pkgs: Vec<String> = packages
                .iter()
                .filter(|p| !installed_so_far.contains(p))
                .cloned()
                .collect();
            if new_pkgs.is_empty() {
                bus.emit(
                    "log",
                    &format!("All suggested packages already installed: {packages:?}"),
                );
                bus.emit_json(
                    "done",
                    &json!({
                        "success": false,
                        "reason": format!("Already installed {packages:?} but error persists. Manual intervention needed."),
                    }),
                );
                restart_loop = keep_alive_until_interrupt(status_server.take(), &restart_requested);
                gave_up = false;
                break;
            }

            bus.emit_json(
                "phase",
                &json!({
                    "id": format!("pip-{round_num}"),
                    "label": format!("📦 Round {round_num}: Installing {}", new_pkgs.join(", ")),
                    "status": "active",
                }),
            );
            let (pip_ok, _pip_out) =
                bootstrap_install::pip_install(project, &python, &new_pkgs, &bus);
            if pip_ok {
                installed_so_far.extend(new_pkgs.iter().cloned());
                bus.emit_json(
                    "phase",
                    &json!({
                        "id": format!("pip-{round_num}"),
                        "label": format!("📦 Round {round_num}: Installed {}", new_pkgs.join(", ")),
                        "status": "done",
                    }),
                );
            } else {
                bus.emit_json(
                    "phase",
                    &json!({
                        "id": format!("pip-{round_num}"),
                        "label": format!("📦 Round {round_num}: pip install failed"),
                        "status": "error",
                        "detail": "See log output for details.",
                    }),
                );
                bus.emit_json(
                    "done",
                    &json!({
                        "success": false,
                        "reason": format!("pip install failed for: {}", new_pkgs.join(", ")),
                    }),
                );
                restart_loop = keep_alive_until_interrupt(status_server.take(), &restart_requested);
                gave_up = false;
                break;
            }

            bus.emit_json(
                "phase",
                &json!({
                    "id": format!("retry-{round_num}"),
                    "label": format!("🔄 Round {round_num}: Retrying tofu-server…"),
                    "status": "active",
                }),
            );
            bus.emit("log", "Restarting tofu-server…");
            bus.emit_json(
                "phase",
                &json!({
                    "id": format!("handoff-{round_num}"),
                    "label": format!("🔄 Round {round_num}: Handing off to tofu-server — this may take a moment…"),
                    "status": "active",
                    "detail": "The server is starting up (database init, migrations, etc.).",
                }),
            );
            std::thread::sleep(Duration::from_millis(500));
            if let Some(mut srv) = status_server.take() {
                srv.shutdown();
            }

            match try_start_server(project, &server_binary, &server_argv, &env) {
                StartOutcome::CleanExit => return 0,
                StartOutcome::Crashed {
                    stderr_tail: next_err,
                    rc: next_rc,
                } => {
                    stderr_text = next_err;
                    rc = next_rc;
                }
            }

            bus = Arc::new(EventBus::new());
            bus.emit_json(
                "phase",
                &json!({
                    "id": format!("retry-{round_num}"),
                    "label": format!("🔄 Round {round_num}: Still failing (exit code {rc})"),
                    "status": "error",
                }),
            );
            bus.emit("error_text", &truncate_tail_utf8(&stderr_text, 3000));
            if !prev_error.is_empty() && stderr_text.trim() == prev_error.trim() {
                bus.emit(
                    "log",
                    "⚠ Same error as last round — the installed packages did not help.",
                );
            }
            prev_error = stderr_text.clone();
            status_server = start_status(&bus);
            if status_server.is_none() {
                std::thread::sleep(Duration::from_secs(2));
                status_server = start_status(&bus);
            }
        }

        if gave_up {
            bus.emit_json(
                "done",
                &json!({
                    "success": false,
                    "reason": format!("Exhausted {MAX_REPAIR_ROUNDS} repair rounds. Manual intervention needed."),
                }),
            );
            eprintln!("[bootstrap] ❌ Gave up after {MAX_REPAIR_ROUNDS} rounds.");
            restart_loop = keep_alive_until_interrupt(status_server.take(), &restart_requested);
        }
        if !restart_loop {
            return 0;
        }
    }
}

/// Top-level `tofu bootstrap ...` CLI entrypoint.
pub fn run(args: &[String]) -> i32 {
    if let Some(sub) = args.first().map(String::as_str) {
        if sub == "providers" {
            return bootstrap_providers::run_cli(&args[1..]);
        }
        if sub == "exec" {
            return crate::bounded_exec::run_cli(&args[1..]);
        }
    }

    let mut project = crate::resolve_project_root(None);
    let mut python_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return 0;
            }
            "--version" => {
                let ver = crate::resolve_version(Some(&project));
                println!("Tofu {ver}");
                return 0;
            }
            "--project" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                project = PathBuf::from(v);
                i += 2;
            }
            s if s.starts_with("--project=") => {
                project = PathBuf::from(&s["--project=".len()..]);
                i += 1;
            }
            "--python" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --python requires a path");
                    return 2;
                };
                python_override = Some(v.clone());
                i += 2;
            }
            s if s.starts_with("--python=") => {
                python_override = Some(s["--python=".len()..].to_owned());
                i += 1;
            }
            _ => {
                eprintln!(
                    "bootstrap.py: server command-line options are not supported; \
                     use `tofu-server serve [OPTIONS]`, or put persistent \
                     settings such as PORT in the project .env."
                );
                return 2;
            }
        }
    }

    let canonical = fs::canonicalize(&project).unwrap_or(project);
    run_bootstrap_loop(&canonical, python_override.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_kill_codes_match_sigkill_only() {
        assert!(is_external_kill(-9));
        assert!(is_external_kill(137));
        assert!(!is_external_kill(0));
        assert!(!is_external_kill(1));
        assert!(!is_external_kill(-15));
        assert!(!is_external_kill(143));
    }

    #[test]
    fn watchdog_log_is_written_privately() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("tofu-cli-watchdog-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        log_external_kill(&dir, -9);
        let wlog = dir.join("logs/watchdog.log");
        assert!(wlog.is_file());
        assert_eq!(
            fs::metadata(&wlog).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::read_to_string(&wlog).unwrap().contains("SIGKILLed"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_port_and_busy_port_before_spawning_server() {
        let dir =
            std::env::temp_dir().join(format!("tofu-cli-boot-port-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = listener.local_addr().unwrap().port();
        fs::write(
            dir.join(".env"),
            format!("BIND_HOST=127.0.0.1\nPORT={busy_port}\n"),
        )
        .unwrap();
        let rc = run_bootstrap_loop(&dir, Some("python3"));
        assert_eq!(rc, 1);
        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }
}
