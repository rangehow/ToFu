//! In-process `tofu manager` entrypoint invoking `tofu_manager` directly
//! (zero extra fork).
//!
//! Preserves exact `tofu-manager` CLI semantics, signal-pipe shutdown
//! (`SIGTERM`/`SIGINT`), `logs/server-manager.log` formatting via
//! `tofu_manager::slog!`, and in-place `/reload` re-exec keeping retained
//! resident-service descriptors open.

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::io::FromRawFd;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;
use std::sync::Arc;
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
fn install_signal_pipe(server: Arc<Server>) {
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
static WINDOWS_SERVER: std::sync::OnceLock<std::sync::Mutex<Option<Arc<Server>>>> =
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
fn install_signal_pipe(server: Arc<Server>) {
    let slot = WINDOWS_SERVER.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
    tofu_manager::win32::install_ctrl_handler(on_windows_ctrl);
}

#[cfg(not(any(unix, windows)))]
fn install_signal_pipe(_server: Arc<Server>) {}

fn print_usage() {
    eprintln!(
        "usage: tofu manager [--source-root PATH] [--stop-source-on-exit]\n       \
         tofu manager source-fingerprint [--project PATH]"
    );
}

fn run_source_fingerprint(args: &[String]) -> i32 {
    if args.is_empty() {
        println!(
            "{}",
            tofu_manager::fingerprint::installed_source_fingerprint()
        );
        return 0;
    }
    let mut project: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--project" {
            let Some(value) = args.get(index + 1) else {
                print_usage();
                return 2;
            };
            project = Some(PathBuf::from(value));
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--project=") {
            if value.is_empty() {
                print_usage();
                return 2;
            }
            project = Some(PathBuf::from(value));
            index += 1;
        } else {
            print_usage();
            return 2;
        }
    }
    let Some(project) = project else {
        print_usage();
        return 2;
    };
    let embedded = tofu_manager::fingerprint::installed_source_fingerprint();
    let (document, exit_code) = match tofu_manager::fingerprint::checkout_source_fingerprint(
        &project,
    ) {
        Ok(Some(checkout)) => {
            let matched = checkout == embedded;
            (
                serde_json::json!({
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
            serde_json::json!({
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
            serde_json::json!({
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
    exit_code
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedArgs {
    source_root: Option<PathBuf>,
    stop_source_on_exit: bool,
}

fn parse_args(sub_args: &[String]) -> Result<Option<ParsedArgs>, String> {
    if matches!(
        sub_args.first().map(String::as_str),
        Some("-h" | "--help" | "help")
    ) {
        return Ok(None);
    }

    // Accept an optional redundant `manager` verb for callers migrating from
    // `tofu-manager manager --source-root ...`.
    let flag_args = if sub_args.first().map(String::as_str) == Some("manager") {
        &sub_args[1..]
    } else {
        sub_args
    };

    let mut source_root: Option<PathBuf> = None;
    let mut stop_source_on_exit = false;
    let mut index = 0;
    while index < flag_args.len() {
        let arg = flag_args[index].as_str();
        if arg == "--stop-source-on-exit" {
            stop_source_on_exit = true;
            index += 1;
        } else if arg == "--source-root" {
            let Some(value) = flag_args.get(index + 1) else {
                return Err("--source-root requires a path".into());
            };
            source_root = Some(PathBuf::from(value));
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--source-root=") {
            if value.is_empty() {
                return Err("--source-root requires a non-empty path".into());
            }
            source_root = Some(PathBuf::from(value));
            index += 1;
        } else {
            return Err(format!("unknown manager argument: {arg}"));
        }
    }

    Ok(Some(ParsedArgs {
        source_root,
        stop_source_on_exit,
    }))
}

#[cfg(test)]
fn bind_listener(host: &str, port: u16) -> Result<std::net::TcpListener, String> {
    tofu_manager::http::bind_supervisor_listener(host, port)
}

/// Run `tofu manager` in-process.
///
/// `full_args` is the complete process `argv` (used when `/reload` re-execs
/// `current_exe()` with `&full_args[1..]`), and `sub_args` are the arguments
/// after `tofu manager`.
pub fn run(full_args: &[String], sub_args: &[String]) -> i32 {
    tofu_manager::self_image::retain_running_handle();
    if sub_args.first().map(String::as_str) == Some("source-fingerprint") {
        return run_source_fingerprint(&sub_args[1..]);
    }
    let parsed = match parse_args(sub_args) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            print_usage();
            return 0;
        }
        Err(_) => {
            print_usage();
            return 2;
        }
    };
    let source_root = parsed.source_root;
    let stop_source_on_exit = parsed.stop_source_on_exit;

    manager::capture_inherited_children();
    resident::close_inherited_descriptors_on_exec();
    resident::adopt_inherited_console_relays_from_env();

    let config = match Config::from_environment(source_root) {
        Ok(config) => config,
        Err(error) => {
            slog!(Error, "{error}");
            return 2;
        }
    };

    // Initialize direct O_APPEND file logging once source_root is known so
    // systemd/journald units still populate `logs/server-manager.log`, matching
    // `packages/tofu-manager/src/main.rs`.
    let manager_log_path = resolve_manager_log_path(&config.source_root);
    if let Err(error) = tofu_manager::log::init_file_sink(&manager_log_path) {
        slog!(
            Warning,
            "could not open direct manager log sink {}: {error}; continuing with stderr only",
            manager_log_path.display()
        );
    }

    // Bind before constructing managers: a second manager fails without
    // touching desired state or racing the active owner.
    let listener = match tofu_manager::http::bind_supervisor_listener_classified(
        config.host.as_str(),
        config.port,
    ) {
        Ok(listener) => listener,
        Err(error) => {
            slog!(Error, "{error}");
            return if error.addr_in_use {
                tofu_manager::http::EXIT_ADDR_IN_USE
            } else {
                1
            };
        }
    };

    let server = match Server::new(config) {
        Ok(server) => server,
        Err(error) => {
            slog!(Error, "lifecycle manager could not start: {error}");
            return 1;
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
                return 1;
            }
            slog!(Info, "Supervisor and source project stopped.");
            return 0;
        }
    }
    slog!(Info, "Supervisor stopped.");

    if let Some((request, image)) = server.pending_exec() {
        // The exec's own line names the requester: a line that only says which
        // generation is about to run cannot answer "who asked for this?" after
        // the re-exec, which is exactly the 2026-12-13 defect.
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
        let mut cmd = build_reload_command(&image, &server.executable, full_args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let error = cmd.exec();
            slog!(Error, "re-exec failed: {error}");
            return 1;
        }
        #[cfg(not(unix))]
        {
            tofu_manager::win32::configure_background_command(&mut cmd);
            if let Err(error) = cmd.spawn() {
                slog!(Error, "re-exec spawn failed: {error}");
                return 1;
            }
            return 0;
        }
    }

    0
}

fn resolve_manager_log_path(source_root: &std::path::Path) -> PathBuf {
    let startup_env = tofu_manager::envpolicy::process_environment();
    let log_runtime_base = if startup_env
        .get("TOFU_DATA_DIR")
        .is_some_and(|value| !value.trim().is_empty())
    {
        tofu_manager::datapaths::runtime_base(source_root, &startup_env)
    } else {
        source_root.to_path_buf()
    };
    log_runtime_base.join("logs").join("server-manager.log")
}

fn build_reload_command(
    image: &std::path::Path,
    arg0_executable: &std::path::Path,
    full_args: &[String],
) -> std::process::Command {
    let sanitized_path = tofu_manager::envpolicy::process_environment().remove("PATH");
    let mut cmd = std::process::Command::new(image);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.arg0(arg0_executable);
    }
    #[cfg(not(unix))]
    {
        let _ = arg0_executable;
    }
    cmd.args(full_args.get(1..).unwrap_or(&[]));
    if let Some(ref path) = sanitized_path {
        cmd.env("PATH", path);
    }
    resident::apply_console_relay_env(&mut cmd);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn parse_args_handles_help_redundant_verb_and_both_source_root_forms() {
        for help in ["-h", "--help", "help"] {
            assert_eq!(parse_args(&s(&[help])), Ok(None));
            assert_eq!(run(&s(&["tofu", "manager", help]), &s(&[help])), 0);
        }

        assert_eq!(
            parse_args(&s(&[])),
            Ok(Some(ParsedArgs {
                source_root: None,
                stop_source_on_exit: false,
            }))
        );
        assert_eq!(
            parse_args(&s(&[
                "manager",
                "--source-root",
                "/srv/tofu",
                "--stop-source-on-exit"
            ])),
            Ok(Some(ParsedArgs {
                source_root: Some(PathBuf::from("/srv/tofu")),
                stop_source_on_exit: true,
            }))
        );
        assert_eq!(
            parse_args(&s(&["--source-root=/opt/tofu-release"])),
            Ok(Some(ParsedArgs {
                source_root: Some(PathBuf::from("/opt/tofu-release")),
                stop_source_on_exit: false,
            }))
        );
    }

    #[test]
    fn parse_args_and_run_reject_malformed_flags_and_missing_source_root() {
        assert_eq!(
            parse_args(&s(&["--source-root"])).unwrap_err(),
            "--source-root requires a path"
        );
        assert_eq!(
            parse_args(&s(&["--source-root="])).unwrap_err(),
            "--source-root requires a non-empty path"
        );
        assert_eq!(
            parse_args(&s(&["--unknown-flag"])).unwrap_err(),
            "unknown manager argument: --unknown-flag"
        );
        assert_eq!(
            parse_args(&s(&["manager", "extra-positional"])).unwrap_err(),
            "unknown manager argument: extra-positional"
        );

        assert_eq!(
            run(&s(&["tofu", "manager", "--bogus"]), &s(&["--bogus"])),
            2
        );
        assert_eq!(
            run(
                &s(&["tofu-manager", "source-fingerprint"]),
                &s(&["source-fingerprint"])
            ),
            0
        );
        assert_eq!(
            run(
                &s(&["tofu-manager", "source-fingerprint", "--project"]),
                &s(&["source-fingerprint", "--project"])
            ),
            2
        );
        assert_eq!(
            run(
                &s(&["tofu", "manager", "--source-root="]),
                &s(&["--source-root="])
            ),
            2
        );
        assert_eq!(
            run(
                &s(&["tofu", "manager", "--source-root"]),
                &s(&["--source-root"])
            ),
            2
        );

        let missing = std::env::temp_dir().join(format!(
            "tofu-manager-cmd-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let missing_str = missing.to_string_lossy().into_owned();
        assert_eq!(
            run(
                &s(&["tofu", "manager", "--source-root", &missing_str]),
                &s(&["--source-root", &missing_str])
            ),
            2
        );
    }

    #[test]
    fn manager_startup_and_reload_use_console_relay_handoff_owner() {
        // Composition contract for both manager entrypoints (`tofu-manager`
        // main and `tofu manager`): startup must clear the inherited relay env,
        // and reload must never forward a stale relay env.
        let key = tofu_manager::resident::INHERITED_CONSOLE_RELAYS_ENV;
        std::env::set_var(key, "999999\t/tmp/nope.log\tengine");
        tofu_manager::resident::adopt_inherited_console_relays_from_env();
        assert!(
            std::env::var_os(key).is_none(),
            "startup composition must remove inherited console relay env"
        );

        let mut cmd = build_reload_command(
            std::path::Path::new("/opt/tofu-new"),
            std::path::Path::new("/opt/tofu-orig"),
            &s(&["tofu", "manager", "--source-root", "/srv/tofu"]),
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["manager", "--source-root", "/srv/tofu"]);
        let has_sanitized_path = cmd
            .get_envs()
            .any(|(k, v)| k == std::ffi::OsStr::new("PATH") && v.is_some());
        assert!(has_sanitized_path, "reload command must set sanitized PATH");
        cmd.env(key, "stale");
        tofu_manager::resident::apply_console_relay_env(&mut cmd);
        let has_stale = cmd.get_envs().any(|(k, v)| {
            k == std::ffi::OsStr::new(key) && v == Some(std::ffi::OsStr::new("stale"))
        });
        assert!(!has_stale, "reload must not forward stale relay env");

        let tmp_root = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_manager_log_path(tmp_root.path()),
            tmp_root.path().join("logs").join("server-manager.log")
        );
    }

    #[test]
    fn bind_listener_fails_closed_when_address_is_already_bound() {
        // Exercise success and refusal while the kernel keeps this address
        // reserved. Once released, another listener may acquire it immediately.
        let held = bind_listener("127.0.0.1", 0).expect("bind ephemeral port");
        let port = held.local_addr().expect("local addr").port();
        assert_ne!(port, 0);
        let err = bind_listener("127.0.0.1", port).unwrap_err();
        assert!(
            err.starts_with(&format!("cannot bind 127.0.0.1:{port}:")),
            "unexpected bind error: {err}"
        );
    }
}
