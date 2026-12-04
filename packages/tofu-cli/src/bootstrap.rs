//! Foreground launcher for the native tofu-server with a local startup status page.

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
        "{} [bootstrap] tofu-server SIGKILLed (exit {rc}).",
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
Usage: tofu bootstrap [--project <PATH>]

Start the native Tofu server in the foreground with a local status page on failure.
Server configuration is read from the environment and project .env.
This launcher does not accept server command-line options.

For normal managed startup, use `tofu ctl start`.
For lifecycle diagnostics, run `tofu doctor`."
    );
}

fn run_bootstrap_loop(project: &Path) -> i32 {
    loop {
        let env = match bootstrap_status::load_dotenv_into_env(project) {
            Ok(env) => env,
            Err(err) => {
                eprintln!("[bootstrap] Invalid project .env: {err}");
                eprintln!("[bootstrap] Fix the project .env and run `tofu doctor`.");
                return 2;
            }
        };
        let (host, port) = match bootstrap_status::get_config(&env) {
            Ok(config) => config,
            Err(err) => {
                eprintln!("[bootstrap] Invalid startup configuration: {err}");
                eprintln!("[bootstrap] Fix PORT in the project .env and run `tofu doctor`.");
                return 2;
            }
        };
        if let Err(err) = TcpListener::bind((host.as_str(), port)) {
            eprintln!("[bootstrap] Cannot bind configured endpoint {host}:{port}: {err}");
            eprintln!("[bootstrap] Refusing to switch ports implicitly. Run `tofu doctor` to diagnose endpoint ownership or change PORT explicitly in the project .env.");
            return 1;
        }

        let server_binary = match tofu_manager::server_binary::discover(project, project, &env) {
            Some(binary) => binary,
            None => {
                eprintln!(
                    "[bootstrap] Rust serving binary 'tofu-server' not found. Build it with: {}",
                    tofu_manager::server_binary::BUILD_HINT
                );
                return 1;
            }
        };
        let server_argv =
            match tofu_manager::server_binary::serve_argv(&format!("{host}:{port}"), &[]) {
                Ok(argv) => argv,
                Err(error) => {
                    eprintln!("[bootstrap] {error}");
                    return 2;
                }
            };

        eprintln!("[bootstrap] Starting Tofu (host={host}, port={port})…");

        let mut relaunches = 0;
        let (stderr_tail, rc) = loop {
            match try_start_server(project, &server_binary, &server_argv, &env) {
                StartOutcome::CleanExit => return 0,
                StartOutcome::Crashed { stderr_tail, rc } => {
                    if !is_external_kill(rc) {
                        break (stderr_tail, if rc < 0 { 128 - rc } else { rc });
                    }
                    log_external_kill(project, rc);
                    if relaunches == MAX_EXTERNAL_KILL_RELAUNCHES {
                        eprintln!("[bootstrap] Stopping after {relaunches} SIGKILL relaunches. See logs/watchdog.log and run `tofu doctor`.");
                        return 137;
                    }
                    relaunches += 1;
                    let backoff = (5 * relaunches).min(30);
                    eprintln!("[bootstrap] Relaunching after SIGKILL (attempt {relaunches}/{MAX_EXTERNAL_KILL_RELAUNCHES}, backoff {backoff}s)…");
                    std::thread::sleep(Duration::from_secs(backoff as u64));
                }
            }
        };

        let reason = format!("tofu-server exited with code {rc}");
        let hint = "Run `tofu doctor` from the project checkout to diagnose the startup failure.";
        eprintln!("[bootstrap] {reason}. {hint}");
        let bus = Arc::new(EventBus::new());
        bus.emit_json(
            "phase",
            &json!({
                "id": "startup",
                "label": "Server failed to start",
                "status": "error",
                "detail": &reason,
            }),
        );
        bus.emit(
            "error_text",
            &crate::bounded_exec::redact(&stderr_tail, Some(&env)),
        );
        bus.emit_json(
            "done",
            &json!({"success": false, "reason": reason, "hint": hint}),
        );

        let restart_requested = Arc::new(AtomicBool::new(false));
        let status_server = StatusServer::start(
            &host,
            port,
            bus,
            restart_requested.clone(),
            StatusServerOptions {
                project: project.to_path_buf(),
                skip_discovery: false,
                empty_templates: false,
            },
        );
        if !keep_alive_until_interrupt(status_server, &restart_requested) {
            return rc;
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
            option if option == "--python" || option.starts_with("--python=") => {
                eprintln!("tofu bootstrap: --python was removed. Start the native server with `tofu bootstrap`.");
                return 2;
            }
            _ => {
                eprintln!(
                    "tofu bootstrap: server command-line options are not supported; \
                     use `tofu-server serve [OPTIONS]`, or put persistent \
                     settings such as PORT in the project .env."
                );
                return 2;
            }
        }
    }

    let canonical = fs::canonicalize(&project).unwrap_or(project);
    run_bootstrap_loop(&canonical)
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
        let rc = run_bootstrap_loop(&dir);
        assert_eq!(rc, 1);
        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }
}
