//! Native Rust `tofu ctl` lifecycle controller replacing `tofu ctl`.
//!
//! Talks HTTP directly over loopback TCP to `tofu-manager` (`GET /health`,
//! `GET /status`, `POST /start`, `POST /stop`, `POST /restart`,
//! `POST /restart-deferred`, `POST /reload`) with exact `supervisor_protocol`
//! JSON payload parity, plus native human-approval gate (`stop`, `restart`),
//! manager bootstrap/refresh (`ensure`), cron recovery (`install-recovery`),
//! browser URL / first-run token recovery (`login-url`), redacted support
//! bundles (`support-bundle`), log tailing (`logs`), and diagnostics
//! (`health`, `doctor`).

mod config;
mod ensure;
mod inspect;
mod inspect_llm;
mod lifecycle;
mod recovery;
mod status;

use crate::doctor::DoctorMode;
use crate::healthcheck;
use crate::login_url;
use crate::prepare;
use crate::support_bundle;
use std::path::{Path, PathBuf};

use config::*;
use ensure::*;
use inspect::*;
use inspect_llm::*;
use lifecycle::*;
use recovery::*;
use status::*;

pub use config::{collect_forwarded_server_env, CtlConfig};
pub(crate) use lifecycle::ReadyWorker;
pub use recovery::render_recovery_crontab;
pub use status::{cmd_doctor_like, read_tail_lines};

pub(crate) fn start_source_installation(
    project: &Path,
    port: Option<u16>,
    storage_binding: &str,
) -> Result<ReadyWorker, String> {
    let mut config = CtlConfig::from_environment();
    config.project = project.to_path_buf();
    let args = ["--ensure".into(), "--wait".into(), "120".into()];
    let passthrough = port.map_or_else(Vec::new, |port| vec!["--port".into(), port.to_string()]);
    cmd_start(&config, &args, &passthrough, Some(storage_binding))
        .map_err(|_| "The native manager did not report a ready application".to_owned())?
        .ok_or_else(|| "The native manager did not report the ready worker's PID and port".into())
}

/// Entrypoint for `tofu ctl ...`.
pub fn run(args: &[String]) -> i32 {
    if args.is_empty()
        || matches!(
            args.first().map(String::as_str),
            Some("-h" | "--help" | "help")
        )
    {
        print_ctl_usage();
        return 0;
    }

    let mut config = CtlConfig::from_environment();
    let mut action: Option<String> = None;
    let mut action_args: Vec<String> = Vec::new();
    let mut passthrough_args: Vec<String> = Vec::new();
    let mut after_double_dash = false;
    let mut version_requested = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if after_double_dash {
            passthrough_args.push(args[i].clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        match arg {
            "--project" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                config.project = PathBuf::from(val);
                i += 2;
            }
            s if s.starts_with("--project=") => {
                let val = &s["--project=".len()..];
                if val.is_empty() {
                    eprintln!("error: --project requires a path");
                    return 2;
                }
                config.project = PathBuf::from(val);
                i += 1;
            }
            "--supervisor-host" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --supervisor-host requires a value");
                    return 2;
                };
                config.supervisor_host = val.clone();
                i += 2;
            }
            s if s.starts_with("--supervisor-host=") => {
                let val = &s["--supervisor-host=".len()..];
                if val.is_empty() {
                    eprintln!("error: --supervisor-host requires a value");
                    return 2;
                }
                config.supervisor_host = val.to_owned();
                i += 1;
            }
            "--supervisor-port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --supervisor-port requires a port");
                    return 2;
                };
                match parse_port(val, "--supervisor-port") {
                    Ok(port) => config.supervisor_port = port,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--supervisor-port=") => {
                let val = &s["--supervisor-port=".len()..];
                match parse_port(val, "--supervisor-port") {
                    Ok(port) => config.supervisor_port = port,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--source" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --source requires a value");
                    return 2;
                };
                config.source = val.clone();
                i += 2;
            }
            s if s.starts_with("--source=") => {
                config.source = s["--source=".len()..].to_owned();
                i += 1;
            }
            "--timeout" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --timeout requires a value");
                    return 2;
                };
                match parse_seconds(val, "--timeout") {
                    Ok(secs) => config.timeout_override = Some(secs),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--timeout=") => {
                let val = &s["--timeout=".len()..];
                match parse_seconds(val, "--timeout") {
                    Ok(secs) => config.timeout_override = Some(secs),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--json" => {
                config.json = true;
                i += 1;
            }
            "--check-inherited-env" => {
                config.check_inherited_env = true;
                i += 1;
            }
            "-V" | "--version" if action.is_none() => {
                version_requested = true;
                i += 1;
            }
            other if action.is_none() && !other.starts_with('-') => {
                action = Some(other.to_owned());
                i += 1;
            }
            _ => {
                action_args.push(args[i].clone());
                i += 1;
            }
        }
    }

    if version_requested {
        let project = config.canonical_project();
        println!("Tofu {}", crate::resolve_version(Some(&project)));
        return 0;
    }

    let Some(mut action) = action else {
        if action_args.iter().any(|a| a == "-h" || a == "--help") {
            print_ctl_usage();
            return 0;
        }
        eprintln!(
            "error: missing `tofu ctl` action (expected start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle)"
        );
        return 2;
    };

    if action == "install" {
        eprintln!("'install' was renamed to 'install-recovery'; continuing for compatibility.");
        action = "install-recovery".into();
    }

    if matches!(
        action.as_str(),
        "start" | "stop" | "restart" | "ensure" | "install-recovery" | "prepare-frontend"
    ) {
        if let Err(msg) = check_inherited_instance_env(&config) {
            eprintln!("Refused: {msg}");
            return 2;
        }
    }

    match action.as_str() {
        "status" => cmd_status(&config, &action_args),
        "start" => cmd_start(&config, &action_args, &passthrough_args, None)
            .err()
            .unwrap_or(0),
        "stop" => cmd_stop(&config, &action_args),
        "restart" => cmd_restart(&config, &action_args, &passthrough_args),
        "reload" => cmd_reload(&config, &action_args),
        "logs" => cmd_logs(&config, &action_args),
        "health" => cmd_doctor_like(&config, &action_args, DoctorMode::Health),
        "doctor" => cmd_doctor_like(&config, &action_args, DoctorMode::Doctor),
        "healthcheck" => {
            let mut forwarded = vec![
                "--project".into(),
                config.canonical_project().to_string_lossy().into_owned(),
                "--supervisor-host".into(),
                config.supervisor_host.clone(),
                "--supervisor-port".into(),
                config.supervisor_port.to_string(),
            ];
            if config.json {
                forwarded.push("--json".into());
            }
            if let Some(t) = config.timeout_override {
                forwarded.push("--timeout".into());
                forwarded.push(format!("{t}"));
            }
            forwarded.extend(action_args);
            healthcheck::run(&forwarded)
        }
        "ensure" => cmd_ensure(&config, &action_args),
        "install-recovery" => cmd_install_recovery(&config, &action_args),
        "login-url" => login_url::cmd_login_url(&config, &action_args),
        "support-bundle" => support_bundle::cmd_support_bundle(&config, &action_args),
        "inspect-conversation" => cmd_inspect_conversation(&config, &action_args),
        "inspect-llm" => cmd_inspect_llm(&config, &action_args),
        "prepare-frontend" => prepare::cmd_prepare_frontend(&config, &action_args),
        other => {
            eprintln!(
                "error: unknown `tofu ctl` action `{other}` (expected start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle)"
            );
            2
        }
    }
}
