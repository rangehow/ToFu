//! `tofu-manager manager`: the Rust lifecycle manager process.
//!
//! Configuration is the `supervisor` environment (`TOFU_SUPERVISOR_*`).
//! SIGTERM/SIGINT reach the accept loop through a self-pipe, so a signal
//! handler takes no lock. `/reload` re-execs this binary in place, keeping
//! the resident hosts' manager-control writers open across the exec.

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::io::FromRawFd;
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;
use tofu_manager::http::{Config, Server};
use tofu_manager::{manager, resident, slog};

#[cfg(unix)]
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn on_signal(signum: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signum as u8;
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

#[cfg(unix)]
fn install_signal_pipe(server: std::sync::Arc<Server>) {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return;
    }
    SIGNAL_WRITE_FD.store(fds[1], Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let _ = std::thread::Builder::new()
        .name("tofu-manager-signals".into())
        .spawn(move || {
            let mut byte = [0u8; 1];
            if reader.read_exact(&mut byte).is_ok() {
                // Group termination can arrive twice; the first one decides.
                let _ = server.shutdown_signal.compare_exchange(
                    0,
                    byte[0] as i32,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                server.request_shutdown();
            }
        });
}

#[cfg(windows)]
static WINDOWS_SERVER: std::sync::OnceLock<std::sync::Mutex<Option<std::sync::Arc<Server>>>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
extern "system" fn on_windows_ctrl(ctrl_type: u32) -> tofu_manager::win32::Bool {
    if matches!(
        ctrl_type,
        tofu_manager::win32::CTRL_C_EVENT
            | tofu_manager::win32::CTRL_BREAK_EVENT
            | tofu_manager::win32::CTRL_CLOSE_EVENT
            | tofu_manager::win32::CTRL_LOGOFF_EVENT
            | tofu_manager::win32::CTRL_SHUTDOWN_EVENT
    ) {
        if let Some(slot) = WINDOWS_SERVER.get() {
            if let Some(server) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = server.shutdown_signal.compare_exchange(
                    0,
                    (ctrl_type as i32) + 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                server.request_shutdown();
                return 1;
            }
        }
    }
    0
}

#[cfg(windows)]
fn install_signal_pipe(server: std::sync::Arc<Server>) {
    let slot = WINDOWS_SERVER.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
    tofu_manager::win32::install_ctrl_handler(on_windows_ctrl);
}

fn usage() -> ! {
    eprintln!(
        "usage: tofu-manager manager [--source-root PATH] [--stop-source-on-exit]\n       \
         tofu-manager source-fingerprint [--project PATH]"
    );
    std::process::exit(2);
}

/// `source-fingerprint --project <dir>`: report the fingerprint this BINARY
/// embedded at compile time next to the one `<dir>` hashes to, and whether they
/// agree. Both numbers come from this crate's own implementation
/// (`fingerprint::installed_source_fingerprint` is `build.rs`'s reading of the
/// sources; `source_identity::fingerprint` is the same hash over the tree as it
/// is NOW), so a build script or a deploy can ask the bytes themselves which
/// tree they are the compilation of without re-implementing the algorithm in
/// shell — the drift that would make the answer worth nothing.
///
/// Exit 0 when they agree, 3 when they do not, 4 when the tree cannot be read
/// (there is no manager checkout there), so a caller branches instead of
/// parsing prose.
fn source_fingerprint_report(arguments: &[String]) -> ! {
    use serde_json::json;
    use std::path::PathBuf;

    let mut project: Option<PathBuf> = None;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--project" => project = Some(PathBuf::from(rest.next().unwrap_or_else(|| usage()))),
            _ => usage(),
        }
    }
    let Some(project) = project else { usage() };
    let embedded = tofu_manager::fingerprint::installed_source_fingerprint();
    let (document, exit_code) = match tofu_manager::fingerprint::checkout_source_fingerprint(
        &project,
    ) {
        Ok(Some(checkout)) => {
            let matched = checkout == embedded;
            (
                json!({
                    "schema": "tofu.manager.source-fingerprint/v1",
                    "project": project.to_string_lossy(),
                    "embedded": embedded,
                    "checkout": checkout,
                    "match": matched,
                }),
                if matched { 0 } else { 3 },
            )
        }
        Ok(None) => (
            json!({
                "schema": "tofu.manager.source-fingerprint/v1",
                "project": project.to_string_lossy(),
                "embedded": embedded,
                "checkout": serde_json::Value::Null,
                "match": false,
                "error": "no manager checkout in that project: nothing to compare the embedded fingerprint with",
            }),
            4,
        ),
        Err(error) => (
            json!({
                "schema": "tofu.manager.source-fingerprint/v1",
                "project": project.to_string_lossy(),
                "embedded": embedded,
                "checkout": serde_json::Value::Null,
                "match": false,
                "error": error.to_string(),
            }),
            4,
        ),
    };
    println!("{document}");
    std::process::exit(exit_code);
}

fn main() {
    // Retain the descriptor on this process's own image before anything else
    // runs, so every later answer to "what am I executing" — digest and
    // `fstat` — is read from the inode `exec` mapped, never from whatever the
    // path holds by the time somebody asks (`tofu_manager::self_image`).
    tofu_manager::self_image::retain_running_handle();
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 2 && args[1] == "source-fingerprint" {
        println!(
            "{}",
            tofu_manager::fingerprint::installed_source_fingerprint()
        );
        return;
    }
    if args.get(1).map(String::as_str) == Some("source-fingerprint") {
        source_fingerprint_report(&args[2..]);
    }
    if args.get(1).map(String::as_str) != Some("manager") {
        usage();
    }
    let mut source_root = None;
    let mut stop_source_on_exit = false;
    let mut rest = args[2..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--source-root" => {
                source_root = Some(std::path::PathBuf::from(
                    rest.next().unwrap_or_else(|| usage()),
                ))
            }
            "--stop-source-on-exit" => stop_source_on_exit = true,
            _ => usage(),
        }
    }
    manager::capture_inherited_children();
    resident::close_inherited_descriptors_on_exec();
    if let Ok(raw) = std::env::var(resident::INHERITED_CONSOLE_RELAYS_ENV) {
        if !raw.is_empty() {
            resident::adopt_inherited_console_relays(&raw);
        }
    }
    let config = match Config::from_environment(source_root) {
        Ok(config) => config,
        Err(error) => {
            slog!(Error, "{error}");
            std::process::exit(2);
        }
    };
    // Initialize direct O_APPEND file logging once source_root is known so
    // systemd/journald units still populate `logs/server-manager.log`.
    let startup_env = tofu_manager::envpolicy::process_environment();
    let log_runtime_base = if startup_env
        .get("TOFU_DATA_DIR")
        .is_some_and(|value| !value.trim().is_empty())
    {
        tofu_manager::datapaths::runtime_base(&config.source_root, &startup_env)
    } else {
        config.source_root.clone()
    };
    let manager_log_path = log_runtime_base.join("logs").join("server-manager.log");
    if let Err(error) = tofu_manager::log::init_file_sink(&manager_log_path) {
        slog!(
            Warning,
            "could not open direct manager log sink {}: {error}; continuing with stderr only",
            manager_log_path.display()
        );
    }
    // Bind before constructing managers: a second manager fails without
    // touching desired state or racing the active owner.
    let listener =
        match tofu_manager::http::bind_supervisor_listener(config.host.as_str(), config.port) {
            Ok(listener) => listener,
            Err(error) => {
                slog!(Error, "{error}");
                std::process::exit(1);
            }
        };
    let server = match Server::new(config) {
        Ok(server) => server,
        Err(error) => {
            slog!(Error, "lifecycle manager could not start: {error}");
            std::process::exit(1);
        }
    };
    install_signal_pipe(server.clone());
    server.serve(listener);
    let signal = server.shutdown_signal.load(Ordering::SeqCst);
    if signal != 0 {
        slog!(Info, "Received signal {signal} — shutting down supervisor.");
        if stop_source_on_exit {
            if let Err(error) = server.stop_source_on_exit() {
                slog!(Error, "Source project shutdown failed: {error}");
                std::process::exit(1);
            }
            slog!(Info, "Supervisor and source project stopped.");
            return;
        }
    }
    slog!(Info, "Supervisor stopped.");
    if let Some((request, image)) = server.pending_exec() {
        // Name the requester on the exec's own line. On 2026-12-13 22:16:03 this
        // line carried only a generation and a free-text `source`, so the
        // process that re-exec'd onto a release build written 25.8s earlier
        // could not be asked, then or later, who asked for it.
        let record = server.pending_reload_record();
        slog!(
            Warning,
            "Re-executing Supervisor for source generation {} (source={}, requestedBy={}, requestId={}, {} -> {}).",
            request
                .get("expectedFingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            request.get("source").and_then(|v| v.as_str()).unwrap_or(""),
            record
                .as_ref()
                .map(|record| record.requested_by.as_str())
                .unwrap_or(tofu_manager::reload_request::ReloadRequester::Unknown.as_str()),
            record
                .as_ref()
                .map(|record| record.request_id.as_str())
                .unwrap_or(""),
            record
                .as_ref()
                .map(|record| record.prev_sha256.as_str())
                .unwrap_or(""),
            record
                .as_ref()
                .map(|record| record.candidate_sha256.as_str())
                .unwrap_or(""),
        );
        server.prepare_exec();
        let relay_entries = resident::prepare_console_relays_for_exec();
        let relay_env = resident::serialize_inherited_console_relays(&relay_entries);
        let sanitized_path = tofu_manager::envpolicy::process_environment().remove("PATH");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let mut cmd = std::process::Command::new(&image);
            cmd.arg0(&server.executable).args(&args[1..]);
            if let Some(ref path) = sanitized_path {
                cmd.env("PATH", path);
            }
            if !relay_env.is_empty() {
                cmd.env(resident::INHERITED_CONSOLE_RELAYS_ENV, &relay_env);
            }
            let error = cmd.exec();
            slog!(Error, "re-exec failed: {error}");
            std::process::exit(1);
        }
        #[cfg(not(unix))]
        {
            let mut cmd = std::process::Command::new(&image);
            cmd.args(&args[1..]);
            if let Some(ref path) = sanitized_path {
                cmd.env("PATH", path);
            }
            if !relay_env.is_empty() {
                cmd.env(resident::INHERITED_CONSOLE_RELAYS_ENV, &relay_env);
            }
            tofu_manager::win32::configure_background_command(&mut cmd);
            match cmd.spawn() {
                Ok(_) => return,
                Err(error) => {
                    slog!(Error, "re-spawn reload failed: {error}");
                    std::process::exit(1);
                }
            }
        }
    }
}
