//! In-process `tofu manager` entrypoint invoking `tofu_manager` directly
//! (zero extra fork).
//!
//! Preserves exact `tofu-manager` CLI semantics, signal-pipe shutdown
//! (`SIGTERM`/`SIGINT`), `logs/server-manager.log` formatting via
//! `tofu_manager::slog!`, and in-place `/reload` re-exec keeping retained
//! resident-service descriptors open.

use std::io::Read;
use std::os::unix::io::FromRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use tofu_manager::http::{Config, Server};
use tofu_manager::{manager, resident, slog};

static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signum: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signum as u8;
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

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

fn print_usage() {
    eprintln!("usage: tofu manager [--source-root PATH] [--stop-source-on-exit]");
}

/// Run `tofu manager` in-process.
///
/// `full_args` is the complete process `argv` (used when `/reload` re-execs
/// `current_exe()` with `&full_args[1..]`), and `sub_args` are the arguments
/// after `tofu manager`.
pub fn run(full_args: &[String], sub_args: &[String]) -> i32 {
    if matches!(
        sub_args.first().map(String::as_str),
        Some("-h" | "--help" | "help")
    ) {
        print_usage();
        return 0;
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
                print_usage();
                return 2;
            };
            source_root = Some(PathBuf::from(value));
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--source-root=") {
            if value.is_empty() {
                print_usage();
                return 2;
            }
            source_root = Some(PathBuf::from(value));
            index += 1;
        } else {
            print_usage();
            return 2;
        }
    }

    manager::capture_inherited_children();
    resident::close_inherited_descriptors_on_exec();

    let config = match Config::from_environment(source_root) {
        Ok(config) => config,
        Err(error) => {
            slog!(Error, "{error}");
            return 2;
        }
    };

    // Bind before constructing managers: a second manager fails without
    // touching desired state or racing the active owner.
    let listener = match std::net::TcpListener::bind((config.host.as_str(), config.port)) {
        Ok(listener) => listener,
        Err(error) => {
            slog!(
                Error,
                "cannot bind {}:{}: {error}",
                config.host,
                config.port
            );
            return 1;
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

    if let Some(request) = server.reload_request() {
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
                .unwrap_or("unknown"),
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
        let executable = std::env::current_exe().unwrap_or_else(|_| {
            full_args
                .first()
                .cloned()
                .unwrap_or_else(|| "tofu".into())
                .into()
        });
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(executable)
            .args(full_args.get(1..).unwrap_or(&[]))
            .exec();
        slog!(Error, "re-exec failed: {error}");
        return 1;
    }

    0
}
