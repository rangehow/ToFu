//! `tofu-server`: the Rust-only server composition binary.
//!
//! Usage:
//! - `tofu-server serve` (default): compose, bind and serve native routes.
//! - `tofu-server check`: compose, print the truthful composition JSON, exit.
//! - `tofu-server probe-storage [--liveness]`: check an independent sidecar.
//! - `--listen ADDR`: override `TOFU_FRONT_LISTEN` or `BIND_HOST` + `PORT`
//!   (ephemeral `:0` is valid).
//! - `--log-level debug|info|warn|error`: logging detail only.
//! - `--log-file PATH`: append the same structured lines to a file.
//!
//! There is no proxy/standalone flag: the binary is always standalone. A named
//! `TOFU_FRONT_UPSTREAM` exits `2` with a typed configuration error, and a TLS
//! request is refused rather than downgraded to plaintext.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use tofu_server::config::ConfigError;
use tofu_server::local_kernel;
use tofu_server::server::{run_check, run_serve, run_serve_with_local_kernel};
use tofu_server::{LogLevel, Logger, ServerConfig, ServerError};
use tofu_storage_client::{read_connection_file, StorageV2Client};

const USAGE: &str = "\
tofu-server — Rust-only server composition

Usage:
  tofu-server [serve|check] [options]
  tofu-server probe-storage [--liveness]
  tofu-server license <ACTION> [options]

Commands:
  serve                 Compose, bind and serve native routes (default)
  check                 Compose, print the composition JSON, exit
  probe-storage         Check storage readiness or the local liveness handoff
  license               Offline commercial license issuer and Ed25519 verifier

Options:
  --listen ADDR         Listener address (default: TOFU_FRONT_LISTEN, else
                        BIND_HOST:PORT, else 0.0.0.0:15000)
  --log-level LEVEL     debug|info|warn|error (default: info)
  --log-file PATH       Append structured log lines to PATH
  -h, --help            Print this help
";

enum Command {
    Serve,
    Check,
}

/// Bounded join after a completed serve/check. The manager's SIGTERM grace is
/// the outer deadline; a blocking task that outlives the logical shutdown must
/// not consume it. The OS reclaims abandoned threads when the process exits.
const RUNTIME_SHUTDOWN_JOIN_SECONDS: u64 = 2;

struct Cli {
    command: Command,
    listen: Option<std::net::SocketAddr>,
    log_level: Option<LogLevel>,
    log_file: Option<PathBuf>,
}

fn multicall_identity(argv0: &str) -> Option<&'static str> {
    let base = argv0
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(argv0);
    let stem = tofu_bytes_util::strip_exe_suffix(base);
    if stem.eq_ignore_ascii_case("tofu-engine") {
        Some("tofu-engine")
    } else if stem.eq_ignore_ascii_case("tofu-mcp-host") {
        Some("tofu-mcp-host")
    } else if stem.eq_ignore_ascii_case("tofu-project-cli") {
        Some("tofu-project-cli")
    } else {
        None
    }
}

fn dispatch_multicall() -> Option<ExitCode> {
    let raw_os: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let argv0 = raw_os
        .first()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(role) = multicall_identity(&argv0) {
        return Some(match role {
            "tofu-engine" => {
                let args: Vec<String> = raw_os
                    .iter()
                    .skip(1)
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                tofu_core_rs::engine_cli::run_from_args(&args)
            }
            "tofu-mcp-host" => tofu_mcp::host_cli::run_from_args(&raw_os[1..]),
            "tofu-project-cli" => {
                let args: Vec<String> = raw_os
                    .iter()
                    .skip(1)
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                tofu_project::project_cli::run_from_args(&args)
            }
            _ => return None,
        });
    }
    if raw_os.get(1).and_then(|s| s.to_str()) == Some("multicall") {
        let role = raw_os.get(2).and_then(|s| s.to_str()).unwrap_or("");
        return Some(match role {
            "tofu-engine" | "engine" => {
                let args: Vec<String> = raw_os
                    .iter()
                    .skip(3)
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                tofu_core_rs::engine_cli::run_from_args(&args)
            }
            "tofu-mcp-host" | "mcp-host" => tofu_mcp::host_cli::run_from_args(&raw_os[3..]),
            "tofu-project-cli" | "project-cli" => {
                let args: Vec<String> = raw_os
                    .iter()
                    .skip(3)
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                tofu_project::project_cli::run_from_args(&args)
            }
            _ => {
                eprintln!("tofu-server multicall: expected one of engine|mcp-host|project-cli");
                ExitCode::from(2)
            }
        });
    }
    None
}

fn main() -> ExitCode {
    tofu_front_host::ensure_tls_crypto_provider();
    if let Some(code) = dispatch_multicall() {
        return code;
    }
    let mut args = std::env::args().skip(1).peekable();
    if args.next_if(|arg| arg == "probe-storage").is_some() {
        return match probe_storage(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("tofu-server: storage probe failed: {error}");
                ExitCode::from(2)
            }
        };
    }
    if args.next_if(|arg| arg == "license").is_some() {
        let rest: Vec<String> = args.collect();
        return ExitCode::from(tofu_front_host::licensing::cli::run(&rest));
    }

    let cli = match parse_cli(args) {
        Ok(Some(cli)) => cli,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("tofu-server: {error}");
            eprintln!();
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let mut config = match ServerConfig::from_env_with_listen(cli.listen) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("tofu-server: {error}");
            return ExitCode::from(2);
        }
    };
    if let Some(level) = cli.log_level {
        config = config.with_log_level(level);
    }
    let local_kernel_mode =
        matches!(cli.command, Command::Serve) && local_kernel::is_local_kernel_env();
    let local_kernel_secret = if local_kernel_mode {
        if let Err(error) = local_kernel::validate_loopback_listen(config.listen) {
            eprintln!("tofu-server: {error}");
            return ExitCode::from(2);
        }
        match local_kernel::read_secret_from_stdin() {
            Ok(secret) => Some(secret),
            Err(error) => {
                eprintln!("tofu-server: {error}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let logger = match Logger::new(config.log_level, cli.log_file.as_deref()) {
        Ok(logger) => logger,
        Err(error) => {
            eprintln!("tofu-server: open log file: {error}");
            return ExitCode::FAILURE;
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tofu-server: tokio runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    let result = match cli.command {
        Command::Serve => {
            tofu_core_utils::llm_audit::init_process_name("tofu-server");
            tofu_core_utils::llm_audit::init_logs_dir(
                tofu_core_utils::llm_audit::resolve_logs_dir_from_data_dir(&config.data_dir),
            );
            match local_kernel_secret {
                Some(secret) => runtime
                    .block_on(run_serve_with_local_kernel(config, logger, Some(secret)))
                    .map(|_| ()),
                None => runtime.block_on(run_serve(config, logger)).map(|_| ()),
            }
        }
        Command::Check => {
            let result = run_check(config, logger);
            if let Ok(report) = &result {
                match serde_json::to_string_pretty(&report.to_json()) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("tofu-server: render boot report: {error}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            result.map(|_| ())
        }
    };

    // `run_serve` logs `server.stopped` before returning. Do not let a stuck
    // blocking task hold the process open until the manager's SIGKILL deadline.
    runtime.shutdown_timeout(Duration::from_secs(RUNTIME_SHUTDOWN_JOIN_SECONDS));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu-server: {error}");
            match &error {
                ServerError::Config(_) => ExitCode::from(2),
                ServerError::Lock(_) if local_kernel_mode => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn probe_storage(mut args: impl Iterator<Item = String>) -> Result<(), &'static str> {
    let liveness = match args.next().as_deref() {
        None => false,
        Some("--liveness") if args.next().is_none() => true,
        _ => return Err("expected probe-storage [--liveness]"),
    };
    let path = std::env::var_os("TOFU_STORAGE_CONNECTION_FILE")
        .filter(|path| !path.is_empty())
        .ok_or("TOFU_STORAGE_CONNECTION_FILE is missing")?;
    let config = read_connection_file(&PathBuf::from(path))
        .map_err(|_| "invalid or unavailable storage connection document")?;
    let client = StorageV2Client::new(config).map_err(|_| "invalid connection parameters")?;
    if liveness || client.health(Some(Duration::from_millis(1500)))["ready"] == true {
        Ok(())
    } else {
        Err("storage is not ready")
    }
}

fn parse_cli(mut args: impl Iterator<Item = String>) -> Result<Option<Cli>, ConfigError> {
    let mut command = Command::Serve;
    let mut listen = None;
    let mut log_level = None;
    let mut log_file = None;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "serve" => command = Command::Serve,
            "check" => command = Command::Check,
            "-h" | "--help" => return Ok(None),
            "--listen" => {
                let value = args
                    .next()
                    .ok_or_else(|| ConfigError::MissingValue("--listen".to_owned()))?;
                listen = Some(
                    value
                        .trim()
                        .parse()
                        .map_err(|_| ConfigError::InvalidListen(value))?,
                );
            }
            "--log-level" => {
                let value = args
                    .next()
                    .ok_or_else(|| ConfigError::MissingValue("--log-level".to_owned()))?;
                let level = LogLevel::parse(&value).ok_or(ConfigError::InvalidLogLevel(value))?;
                log_level = Some(level);
            }
            "--log-file" => {
                let value = args
                    .next()
                    .ok_or_else(|| ConfigError::MissingValue("--log-file".to_owned()))?;
                log_file = Some(PathBuf::from(value));
            }
            other => return Err(ConfigError::UnknownArgument(other.to_owned())),
        }
    }
    Ok(Some(Cli {
        command,
        listen,
        log_level,
        log_file,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicall_identity_handles_windows_paths_case_and_exe_suffix() {
        assert_eq!(multicall_identity("tofu-engine"), Some("tofu-engine"));
        assert_eq!(
            multicall_identity(r"C:\Program Files\Tofu\bin\tofu-engine.exe"),
            Some("tofu-engine")
        );
        assert_eq!(
            multicall_identity(r"C:\Tofu\TOFU-MCP-HOST.EXE"),
            Some("tofu-mcp-host")
        );
        assert_eq!(
            multicall_identity(r"C:\Tofu\bin\Tofu-Project-Cli.Exe"),
            Some("tofu-project-cli")
        );
        assert_eq!(multicall_identity(r"C:\Tofu\bin\tofu-server.exe"), None);
    }
}
