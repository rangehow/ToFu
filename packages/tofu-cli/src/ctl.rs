//! Native Rust `tofu ctl` lifecycle controller replacing `serverctl.py`.
//!
//! Talks HTTP directly over loopback TCP to `tofu-manager` (`GET /health`,
//! `GET /status`, `POST /start`, `POST /stop`, `POST /restart`,
//! `POST /restart-deferred`, `POST /reload`) with exact `supervisor_protocol`
//! JSON payload parity, plus native human-approval gate (`stop`, `restart`),
//! manager bootstrap/refresh (`ensure`), cron recovery (`install-recovery`),
//! browser URL / first-run token recovery (`login-url`), redacted support
//! bundles (`support-bundle`), log tailing (`logs`), and diagnostics
//! (`health`, `doctor`).

use crate::approval::{self, ApprovalAction, ApprovalDecision};
use crate::doctor::{
    self, run_doctor, DoctorMode, DoctorOptions, DEFAULT_PROBE_TIMEOUT_SECS, STARTUP_STUCK_SECONDS,
};
use crate::healthcheck;
use crate::http_client::{self, percent_encode, HttpError};
use crate::login_url;
use crate::prepare;
use crate::support_bundle;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::fingerprint;
use tofu_manager::json::{python_pretty, ObjectExt};
use tofu_manager::lockstatus;
use tofu_manager::resource_policy;
use tofu_manager::timing;

const DEFAULT_SUPERVISOR_PORT: u16 = 15001;
const DEFAULT_STATUS_TIMEOUT_SECS: f64 = 12.0;
const DEFAULT_LIFECYCLE_TIMEOUT_SECS: f64 = 180.0;
const DEFAULT_RELOAD_TIMEOUT_SECS: f64 = 5.0;
const DEFAULT_ENSURE_TIMEOUT_SECS: f64 = 15.0;
const DEFAULT_LOG_LINES: usize = 100;
const MAX_LOG_LINES: usize = 1000;

#[derive(Clone, Debug)]
pub struct CtlConfig {
    pub project: PathBuf,
    pub supervisor_host: String,
    pub supervisor_port: u16,
    pub json: bool,
    pub source: String,
    pub timeout_override: Option<f64>,
    pub check_inherited_env: bool,
}

impl CtlConfig {
    pub fn from_environment() -> Self {
        let host = std::env::var("TOFU_SUPERVISOR_HOST")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "127.0.0.1".into());
        let port = std::env::var("TOFU_SUPERVISOR_PORT")
            .ok()
            .and_then(|raw| envpolicy::valid_port(&raw))
            .unwrap_or(DEFAULT_SUPERVISOR_PORT);
        Self {
            project: crate::resolve_project_root(None),
            supervisor_host: host,
            supervisor_port: port,
            json: false,
            source: "tofu-ctl".into(),
            timeout_override: None,
            check_inherited_env: false,
        }
    }

    pub fn canonical_project(&self) -> PathBuf {
        std::fs::canonicalize(&self.project).unwrap_or_else(|_| self.project.clone())
    }
}

fn parse_port(raw: &str, flag: &str) -> Result<u16, String> {
    envpolicy::valid_port(raw).ok_or_else(|| format!("{flag} must be an integer from 1 to 65535"))
}

fn parse_seconds(raw: &str, flag: &str) -> Result<f64, String> {
    let val: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{flag} must be a non-negative number of seconds"))?;
    if !val.is_finite() || !(0.0..=3600.0).contains(&val) {
        return Err(format!("{flag} must be between 0 and 3600 seconds"));
    }
    Ok(val)
}

fn parse_log_lines(raw: &str) -> Result<usize, String> {
    let val: usize = raw
        .trim()
        .parse()
        .map_err(|_| "--lines must be an integer from 1 to 1000".to_owned())?;
    if !(1..=MAX_LOG_LINES).contains(&val) {
        return Err("--lines must be an integer from 1 to 1000".into());
    }
    Ok(val)
}

fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

fn print_ctl_usage() {
    println!(
        "\
Usage: tofu ctl [GLOBAL_OPTIONS] <ACTION> [ACTION_OPTIONS]

Actions:
  start                Start Tofu through the lifecycle manager (POST /start)
  stop                 Stop Tofu and keep it stopped (POST /stop)
  restart              Restart Tofu through the lifecycle manager (POST /restart)
  status               Show owner, desired and observed worker state (GET /status)
  reload               Reload the lifecycle manager in place (POST /reload)
  logs                 Show worker, manager, or front-door logs
  health               Live server health probe (/healthz, /api/health, lock & binaries)
  doctor               Read-only lifecycle, storage, lock, memory, and binary diagnostics
  ensure               Ensure the lifecycle manager is running and current
  install-recovery     Install manager boot recovery cron and retire legacy tofu_guard
  login-url            Print the local UI URL or recover the first-run private login URL
  support-bundle       Emit bounded diagnostics with common credentials redacted
  inspect-conversation Read one conversation and its matching log evidence
  prepare-frontend     Validate or repair worker artifacts before a replacement

Global options (accepted before or after <ACTION>):
  --project PATH           Project checkout path (default: auto-detected)
  --supervisor-host HOST   Supervisor bind host (default: TOFU_SUPERVISOR_HOST or 127.0.0.1)
  --supervisor-port N      Supervisor TCP port (default: TOFU_SUPERVISOR_PORT or 15001)
  --source LABEL           Lifecycle control source label (default: tofu-ctl)
  --timeout SECONDS        HTTP request timeout override
  --json                   Emit machine-readable JSON output
  -V, --version            Show Tofu version
  -h, --help               Show this help"
    );
}

/// Forwarded server env composed from project `.env` overlaid with ambient
/// variables, narrowed to `tofu_manager::resource_policy::server_env_keys()`.
pub fn collect_forwarded_server_env(project: &Path) -> Env {
    let allowed = resource_policy::server_env_keys();
    let dotenv = resource_policy::read_project_dotenv(project);
    let ambient = envpolicy::process_environment();
    let mut forwarded = Env::new();
    for key in &allowed {
        if let Some(value) = dotenv.get(key).filter(|v| !v.is_empty()) {
            forwarded.insert(key.clone(), value.clone());
        }
        if let Some(value) = ambient.get(key).filter(|v| !v.is_empty()) {
            forwarded.insert(key.clone(), value.clone());
        }
    }
    forwarded
}

fn check_inherited_instance_env(config: &CtlConfig) -> Result<(), String> {
    if !config.check_inherited_env {
        return Ok(());
    }
    let Ok(inherited_raw) = std::env::var("TOFU_PROJECT_PATH") else {
        return Ok(());
    };
    let trimmed = inherited_raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let inherited = std::fs::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
    let project = config.canonical_project();
    if inherited != project {
        return Err(format!(
            "this environment belongs to the Tofu instance of {} (TOFU_PROJECT_PATH), not {}. \
             Its port, storage connection, heartbeat and process role would reach that instance. \
             Nothing was changed. Start this checkout from a clean environment with its own PORT \
             and TOFU_SUPERVISOR_PORT.",
            inherited.display(),
            project.display()
        ));
    }
    Ok(())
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
        "start" => cmd_start(&config, &action_args, &passthrough_args),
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
        "prepare-frontend" => prepare::cmd_prepare_frontend(&config, &action_args),
        other => {
            eprintln!(
                "error: unknown `tofu ctl` action `{other}` (expected start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle)"
            );
            2
        }
    }
}

fn status_is_ready(status: &Value) -> bool {
    status.get("running") == Some(&Value::Bool(true))
        && status.get("observed").and_then(Value::as_str) == Some("running")
        && (status.get("liveness") == Some(&Value::Bool(true))
            || status.get("health") == Some(&Value::Bool(true)))
        && status.get("ready") == Some(&Value::Bool(true))
}

fn startup_age_seconds(status: &Value) -> f64 {
    let started = status
        .get("processStartedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if started <= 0.0 {
        return 0.0;
    }
    (timing::now() - started).max(0.0)
}

fn startup_in_progress(status: &Value) -> bool {
    let live = status.get("liveness") == Some(&Value::Bool(true))
        || status.get("health") == Some(&Value::Bool(true));
    let obs = status.get("observed").and_then(Value::as_str).unwrap_or("");
    status.get("running") == Some(&Value::Bool(true))
        && live
        && matches!(obs, "starting" | "degraded")
        && status.get("ready") != Some(&Value::Bool(true))
        && status.get("readinessState").and_then(Value::as_str) == Some("starting")
}

fn startup_is_stuck(status: &Value) -> bool {
    let obs = status.get("observed").and_then(Value::as_str).unwrap_or("");
    matches!(obs, "starting" | "degraded")
        && status.get("ready") != Some(&Value::Bool(true))
        && !startup_in_progress(status)
        && startup_age_seconds(status) >= STARTUP_STUCK_SECONDS
}

fn service_url(status: &Value) -> Option<String> {
    let port = status.get("port").and_then(Value::as_u64)?;
    let scheme = status
        .get("probeScheme")
        .or_else(|| status.get("scheme"))
        .and_then(Value::as_str)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    Some(format!("{scheme}://localhost:{port}"))
}

fn emit_manager_unavailable(config: &CtlConfig, action: &str, err: &HttpError) -> i32 {
    if config.json {
        let payload = json!({
            "ok": false,
            "action": action,
            "managerOnline": false,
            "supervisorEndpoint": format!("http://{}:{}", config.supervisor_host, config.supervisor_port),
            "projectPath": config.canonical_project().to_string_lossy(),
            "error": err.to_string(),
        });
        println!("{}", python_pretty(&payload));
    } else {
        eprintln!(
            "Tofu manager unavailable at http://{}:{}: {err}",
            config.supervisor_host, config.supervisor_port
        );
        eprintln!("Diagnose: tofu doctor");
    }
    1
}

#[derive(Debug)]
enum EnsureError {
    ForeignProject(Vec<String>),
    Unavailable(String),
}

fn probe_manager_health_for_project(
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

fn health_matches_generation(health: &Value, expected_fp: &str) -> bool {
    match health.get("sourceFingerprint").and_then(Value::as_str) {
        Some(fp) if !fp.is_empty() => fp == expected_fp,
        _ => true,
    }
}

fn reload_fingerprint_for_manager<'a>(health: &'a Value, expected: &'a str) -> &'a str {
    if health["protocolVersion"] == 1 && health["implementation"] == "rust" {
        if let Some(legacy) = health["sourceFingerprint"].as_str().filter(|value| {
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return legacy;
        }
    }
    expected
}

fn ensure_manager_ready(
    config: &CtlConfig,
    timeout_secs: f64,
    allow_launch: bool,
) -> Result<Value, EnsureError> {
    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let expected_fp = fingerprint::supervisor_source_fingerprint(&project);
    if expected_fp.is_empty() {
        return Err(EnsureError::Unavailable("could not read the native manager source inputs".into()));
    }

    if let Some(health) = probe_manager_health_for_project(config, &project_text)? {
        if health_matches_generation(&health, &expected_fp) {
            return Ok(health);
        }
        // Manager is running an older generation: trigger in-place reload and poll.
        let reload_body = json!({
            "projectPath": project_text,
            "expectedFingerprint": reload_fingerprint_for_manager(&health, &expected_fp),
            "source": config.source,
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
            if let Some(refreshed) = probe_manager_health_for_project(config, &project_text)? {
                if health_matches_generation(&refreshed, &expected_fp) {
                    return Ok(refreshed);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        return Err(EnsureError::Unavailable(
            "lifecycle manager restarted but did not report the current source generation".into(),
        ));
    }

    if !allow_launch {
        return Err(EnsureError::Unavailable(format!(
            "manager is not running on http://{}:{}",
            config.supervisor_host, config.supervisor_port
        )));
    }

    let script = project.join("supervisor.sh");
    if !script.is_file() {
        return Err(EnsureError::Unavailable(format!(
            "manager is not running on http://{}:{} and {} does not exist",
            config.supervisor_host,
            config.supervisor_port,
            script.display()
        )));
    }

    let mut cmd = Command::new("bash");
    cmd.arg(&script)
        .arg("daemon")
        .current_dir(&project)
        .env("TOFU_SUPERVISOR_PROJECTS", &project_text)
        .env("TOFU_SUPERVISOR_HOST", &config.supervisor_host)
        .env("TOFU_SUPERVISOR_PORT", config.supervisor_port.to_string());
    let output = cmd
        .output()
        .map_err(|err| EnsureError::Unavailable(format!("cannot launch manager: {err}")))?;

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(5.0));
    while Instant::now() < deadline {
        if let Some(health) = probe_manager_health_for_project(config, &project_text)? {
            if health_matches_generation(&health, &expected_fp) {
                return Ok(health);
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let detail = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let trimmed = detail.trim();
    Err(EnsureError::Unavailable(format!(
        "manager did not become ready on http://{}:{}; {}; log: {}",
        config.supervisor_host,
        config.supervisor_port,
        if trimmed.is_empty() {
            "no launcher output"
        } else {
            trimmed
        },
        project.join("logs/server-manager.log").display()
    )))
}

fn emit_ensure_error(config: &CtlConfig, err: EnsureError) -> i32 {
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

fn cmd_ensure(config: &CtlConfig, args: &[String]) -> i32 {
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

/// Replace `# tofu_guard` / `# tofu_manager` entries in the user's crontab.
pub fn render_recovery_crontab(existing: &str, project: &Path, tofu_bin: &Path) -> String {
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|line| !line.contains("# tofu_guard") && !line.contains("# tofu_manager"))
        .collect();
    let qproject = shell_quote(&project.to_string_lossy());
    let qtofu = shell_quote(&tofu_bin.to_string_lossy());
    let reboot = format!(
        "@reboot cd {qproject} && {qtofu} ctl ensure --project {qproject} >/dev/null 2>&1 # tofu_manager"
    );
    let minute = format!(
        "* * * * * cd {qproject} && {qtofu} ctl ensure --project {qproject} >/dev/null 2>&1 # tofu_manager"
    );
    let mut out = String::new();
    for line in kept.drain(..) {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&reboot);
    out.push('\n');
    out.push_str(&minute);
    out.push('\n');
    out
}

fn replace_guard_crontab(project: &Path) -> Result<String, String> {
    let existing = match Command::new("crontab").arg("-l").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            if stderr.contains("no crontab") {
                String::new()
            } else {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
            }
        }
        Err(err) => return Err(err.to_string()),
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tofu"));
    let updated = render_recovery_crontab(&existing, project, &exe);
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(updated.as_bytes())
            .map_err(|err| err.to_string())?;
    }
    let applied = child.wait_with_output().map_err(|err| err.to_string())?;
    if !applied.status.success() {
        return Err(String::from_utf8_lossy(&applied.stderr).trim().to_owned());
    }
    Ok(updated)
}

fn cmd_install_recovery(config: &CtlConfig, args: &[String]) -> i32 {
    let mut dry_run = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!(
                    "Usage: tofu ctl install-recovery [--dry-run] [--project PATH] [--supervisor-port N] [--json]\n\n\
                     Install boot/session recovery for an existing Tofu checkout and retire legacy tofu_guard."
                );
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl install-recovery`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_ENSURE_TIMEOUT_SECS);
    let health = match ensure_manager_ready(config, timeout, !dry_run) {
        Ok(h) => h,
        Err(err) => return emit_ensure_error(config, err),
    };

    let query = format!(
        "/status?projectPath={}&probe=1",
        percent_encode(&project_text)
    );
    if let Ok(resp) = http_client::get_json(
        &config.supervisor_host,
        config.supervisor_port,
        &query,
        DEFAULT_STATUS_TIMEOUT_SECS,
    ) {
        if resp.status == 200
            && resp.json.get("observed").and_then(Value::as_str) == Some("conflict")
        {
            let err = resp
                .json
                .get("lastError")
                .and_then(Value::as_str)
                .unwrap_or("external owner detected");
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "error": format!("Manager cannot take ownership safely: {err}"),
                    }))
                );
            } else {
                eprintln!("Manager cannot take ownership safely: {err}");
                eprintln!("Diagnose: tofu doctor");
            }
            return 1;
        }
    }

    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tofu"));
    if dry_run {
        let preview = render_recovery_crontab("", &project, &exe);
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "ok": true,
                    "dryRun": true,
                    "managerPid": health.get("managerPid"),
                    "crontabPreview": preview,
                }))
            );
        } else {
            println!("Dry-run recovery crontab entries:\n{preview}");
        }
        return 0;
    }

    if let Err(err) = replace_guard_crontab(&project) {
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "ok": false,
                    "error": format!("Manager is running, but cron migration failed: {err}"),
                }))
            );
        } else {
            eprintln!("Manager is running, but cron migration failed: {err}");
            eprintln!("Legacy recovery was left unchanged.");
        }
        return 1;
    }

    // Terminate any remaining legacy tofu_guard loops without invoking retired `--stop`.
    let mut terminated_guards: Vec<i64> = Vec::new();
    for (pid, _line) in doctor::matching_proc_pids_and_lines("tofu_guard.sh --loop", &project_text)
    {
        if pid > 1 {
            let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            if rc == 0 {
                terminated_guards.push(pid);
            }
        }
    }

    if config.json {
        println!(
            "{}",
            python_pretty(&json!({
                "ok": true,
                "managerPid": health.get("managerPid"),
                "terminatedLegacyGuardPids": terminated_guards,
            }))
        );
    } else {
        println!(
            "Tofu manager installed (PID {:?}).",
            health.get("managerPid").and_then(Value::as_i64)
        );
        println!(
            "Legacy tofu_guard cron entries were replaced; the current server was not restarted."
        );
    }
    0
}

fn cmd_inspect_conversation(config: &CtlConfig, args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("Usage: tofu ctl inspect-conversation CONVERSATION_ID [--db PATH | --api-url URL] [--api-token-env NAME] [--user-id N] [--full] [--raw] [--lines N | --no-logs]");
        return 0;
    }
    // Validate `--lines` before delegating to debug/inspect_conversation.py.
    let mut i = 0;
    let mut forwarded: Vec<String> = Vec::new();
    while i < args.len() {
        match args[i].as_str() {
            "--lines" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --lines requires an integer from 1 to 1000");
                    return 2;
                };
                if let Err(err) = parse_log_lines(val) {
                    eprintln!("error: {err}");
                    return 2;
                }
                forwarded.push("--logs".into());
                forwarded.push(val.clone());
                i += 2;
            }
            s if s.starts_with("--lines=") => {
                let val = &s["--lines=".len()..];
                if let Err(err) = parse_log_lines(val) {
                    eprintln!("error: {err}");
                    return 2;
                }
                forwarded.push("--logs".into());
                forwarded.push(val.to_owned());
                i += 1;
            }
            _ => {
                forwarded.push(args[i].clone());
                i += 1;
            }
        }
    }

    let project = config.canonical_project();
    let script = project.join("debug/inspect_conversation.py");
    if !script.is_file() {
        eprintln!("Conversation inspector is missing: {}", script.display());
        eprintln!("Restore the complete source checkout before inspecting storage.");
        return 1;
    }
    let python = std::env::var("TOFU_SUPERVISOR_PYTHON")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "python3".into());
    match Command::new(&python)
        .arg(&script)
        .args(&forwarded)
        .current_dir(&project)
        .status()
    {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("Could not run conversation inspector: {err}");
            1
        }
    }
}

fn print_status_human(status: &Value, manager_online: bool) {
    let mgr_pid = status
        .get("managerPid")
        .and_then(Value::as_i64)
        .map(|pid| format!(" (PID {pid})"))
        .unwrap_or_default();
    println!(
        "Manager : {}{mgr_pid}",
        if manager_online {
            "running"
        } else {
            "not running"
        }
    );
    println!(
        "Desired : {}",
        status
            .get("desired")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    println!(
        "Server  : {}",
        status
            .get("observed")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    if let Some(live) = status
        .get("liveness")
        .or_else(|| status.get("health"))
        .and_then(Value::as_bool)
    {
        println!("Liveness: {}", if live { "passing" } else { "failing" });
    }
    if let Some(ready) = status.get("ready").and_then(Value::as_bool) {
        println!("Ready   : {}", if ready { "yes" } else { "no" });
    }
    if let Some(pid) = status.get("pid").and_then(Value::as_i64) {
        println!("PID     : {pid}");
    }
    if let Some(port) = status.get("port").and_then(Value::as_u64) {
        println!("Port    : {port}");
    }
    if let Some(source) = status
        .get("launchSource")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        println!("Source  : {source}");
    }
    if status.get("clientUiLoadStale") == Some(&Value::Bool(true)) {
        println!("Clients : no browser UI load since this worker started");
    }
    if let Some(lease) = status.get("storageLease").and_then(Value::as_object) {
        if lease.truthy("held") {
            let label = lease.str_of("label");
            println!(
                "Storage : {}",
                if label.is_empty() {
                    "Storage operation"
                } else {
                    label
                }
            );
        }
    }
    if let Some(err) = status
        .get("lastError")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        println!("Problem : {err}");
    }
    if let Some(failure) = status
        .get("lastFailureReason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let same_as_err = status.get("lastError").and_then(Value::as_str) == Some(failure);
        if !status_is_ready(status)
            && !same_as_err
            && status.get("lastWorkerExitKind").and_then(Value::as_str) == Some("planned")
        {
            println!("Failure : {failure}");
        }
    }
    if let Some(log) = status
        .get("workerLog")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        println!("Log     : {log}");
    }
    if status_is_ready(status) {
        if let Some(url) = service_url(status) {
            println!("Open    : {url}");
        }
    }
}

fn cmd_status(config: &CtlConfig, args: &[String]) -> i32 {
    let mut probe = true;
    for arg in args {
        match arg.as_str() {
            "--probe" => probe = true,
            "--no-probe" => probe = false,
            "-h" | "--help" => {
                println!("Usage: tofu ctl status [--probe | --no-probe] [--project PATH] [--supervisor-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl status`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let dotenv = resource_policy::read_project_dotenv(&project);
    let ambient = envpolicy::process_environment();
    let empty = Env::new();
    let worker_data_dir = datapaths::worker_data_directory(&project, &dotenv, &empty);
    let low_lock = lockstatus::read_lock_status(&project, &worker_data_dir);
    let query = format!(
        "/status?projectPath={}&probe={}",
        percent_encode(&project_text),
        if probe { "1" } else { "0" }
    );
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_STATUS_TIMEOUT_SECS);

    match http_client::get_json(
        &config.supervisor_host,
        config.supervisor_port,
        &query,
        timeout,
    ) {
        Ok(resp) if resp.status == 200 => {
            let port_drift = doctor::worker_port_drift(Some(&resp.json), &low_lock);
            let obs = resp
                .json
                .get("observed")
                .and_then(Value::as_str)
                .unwrap_or("");
            let startup_age = if matches!(obs, "starting" | "degraded") {
                (startup_age_seconds(&resp.json) * 10.0).round() / 10.0
            } else {
                0.0
            };
            let startup_stuck = startup_is_stuck(&resp.json);
            let ready = status_is_ready(&resp.json);
            let liveness = resp.json.get("liveness") == Some(&Value::Bool(true))
                || resp.json.get("health") == Some(&Value::Bool(true))
                || port_drift
                    .as_ref()
                    .is_some_and(|d| d.get("liveness") == Some(&Value::Bool(true)));
            let app_url = if ready {
                service_url(&resp.json)
            } else {
                port_drift
                    .as_ref()
                    .filter(|d| d.get("ready") == Some(&Value::Bool(true)))
                    .and_then(|d| d.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let (client_ui_last, client_ui_stale) =
                doctor::client_ui_load_state(&project, Some(&resp.json));

            let mut merged = resp.json.as_object().cloned().unwrap_or_else(Map::new);
            merged.insert("commandOk".into(), json!(true));
            merged.insert("managerOnline".into(), json!(true));
            merged.insert("ready".into(), json!(ready));
            merged.insert("startupStuck".into(), json!(startup_stuck));
            merged.insert("startupAgeSeconds".into(), json!(startup_age));
            merged.insert(
                "portDrift".into(),
                port_drift.clone().unwrap_or(Value::Null),
            );
            merged.insert("applicationReachable".into(), json!(liveness));
            merged.insert("applicationUrl".into(), json!(app_url));
            merged.insert("clientUiLastRequestAt".into(), json!(client_ui_last));
            merged.insert("clientUiLoadStale".into(), json!(client_ui_stale));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                print_status_human(&payload, true);
            }
            let unhealthy = matches!(obs, "conflict" | "crashloop" | "degraded");
            if unhealthy || startup_stuck || port_drift.is_some() {
                1
            } else {
                0
            }
        }
        Ok(resp) => {
            let mut merged = resp.json.as_object().cloned().unwrap_or_else(Map::new);
            merged
                .entry("ok".to_owned())
                .or_insert_with(|| json!(false));
            merged.insert("httpStatus".into(), json!(resp.status));
            merged.insert("managerOnline".into(), json!(true));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                let msg = payload
                    .get("error")
                    .or_else(|| payload.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("request refused");
                eprintln!("Supervisor returned HTTP {}: {msg}", resp.status);
            }
            if resp.status == 403 {
                2
            } else {
                1
            }
        }
        Err(_) => {
            let storage_data_dir = datapaths::storage_data_directory(&project, &empty);
            let mut merged = low_lock;
            let storage_lease = lockstatus::read_storage_lease_status(&storage_data_dir);
            let port_cfg = doctor::configured_port_snapshot(&project, &ambient);
            let port = port_cfg["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(envpolicy::DEFAULT_SERVER_PORT);
            let pids = lockstatus::listener_pids(port);
            let lock_pid = merged.i64_of("pid");
            let running = merged.truthy("running");
            let observed = if running {
                "running-unmanaged"
            } else if !pids.is_empty() {
                "conflict"
            } else {
                "stopped"
            };
            let foreign: Vec<i64> = pids
                .iter()
                .copied()
                .filter(|pid| Some(*pid) != lock_pid)
                .collect();
            let (client_ui_last, client_ui_stale) = doctor::client_ui_load_state(&project, None);
            merged.insert("desired".into(), json!("unknown"));
            merged.insert("observed".into(), json!(observed));
            merged.insert("port".into(), json!(port));
            merged.insert("portConfigSource".into(), port_cfg["source"].clone());
            merged.insert("portConfigValid".into(), port_cfg["valid"].clone());
            merged.insert(
                "portConfigError".into(),
                port_cfg.get("error").cloned().unwrap_or(Value::Null),
            );
            merged.insert("foreignListenerPids".into(), json!(foreign));
            merged.insert("storageLease".into(), Value::Object(storage_lease));
            merged.insert("lastError".into(), json!("manager is not running"));
            merged.insert("commandOk".into(), json!(true));
            merged.insert("managerOnline".into(), json!(false));
            merged.insert("ready".into(), json!(false));
            merged.insert("startupStuck".into(), json!(false));
            merged.insert("startupAgeSeconds".into(), json!(0.0));
            merged.insert("portDrift".into(), Value::Null);
            merged.insert("applicationReachable".into(), json!(false));
            merged.insert("applicationUrl".into(), Value::Null);
            merged.insert("clientUiLastRequestAt".into(), json!(client_ui_last));
            merged.insert("clientUiLoadStale".into(), json!(client_ui_stale));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                print_status_human(&payload, false);
            }
            1
        }
    }
}

fn poll_until_ready(config: &CtlConfig, project_text: &str, wait_secs: f64) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    let query = format!(
        "/status?projectPath={}&probe=1",
        percent_encode(project_text)
    );
    let mut last: Option<Value> = None;
    loop {
        if let Ok(resp) = http_client::get_json(
            &config.supervisor_host,
            config.supervisor_port,
            &query,
            DEFAULT_STATUS_TIMEOUT_SECS,
        ) {
            if resp.status == 200 {
                let observed = resp
                    .json
                    .get("observed")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let done = status_is_ready(&resp.json)
                    || matches!(observed, "maintenance" | "conflict" | "crashloop")
                    || startup_is_stuck(&resp.json);
                last = Some(resp.json);
                if done {
                    return last;
                }
            }
        }
        if Instant::now() >= deadline {
            return last;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn cmd_start(config: &CtlConfig, args: &[String], passthrough: &[String]) -> i32 {
    let mut wait_secs: f64 = 0.0;
    let mut wait_explicit = false;
    let mut ensure_mgr = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--wait" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --wait requires a number of seconds");
                    return 2;
                };
                match parse_seconds(val, "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--wait=") => {
                match parse_seconds(&s["--wait=".len()..], "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--no-wait" => {
                wait_secs = 0.0;
                wait_explicit = true;
                i += 1;
            }
            "--ensure" => {
                ensure_mgr = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu ctl start [--wait SECONDS | --no-wait] [--ensure] [--project PATH] [--supervisor-port N] [--json] [-- SERVER_ARGS...]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl start`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let server_env = collect_forwarded_server_env(&project);
    if let Some(option_err) =
        doctor::validate_forwarded_server_options(&project, passthrough, &server_env)
    {
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({"ok": false, "error": option_err}))
            );
        } else {
            eprintln!("Cannot start Tofu: {option_err}");
        }
        return 2;
    }

    if ensure_mgr {
        if let Err(err) = ensure_manager_ready(config, DEFAULT_ENSURE_TIMEOUT_SECS, true) {
            return emit_ensure_error(config, err);
        }
    }

    let body = json!({
        "projectPath": project_text,
        "source": config.source,
        "serverArgs": passthrough,
        "serverEnv": server_env,
    });

    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_LIFECYCLE_TIMEOUT_SECS);
    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        "/start",
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => return emit_manager_unavailable(config, "start", &err),
    };

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if !ok {
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else {
            let msg = resp
                .json
                .get("message")
                .or_else(|| resp.json.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("start failed");
            eprintln!("Tofu failed to start: {msg}");
        }
        return 1;
    }

    let maintenance = resp.json.get("waitingForMaintenance") == Some(&Value::Bool(true))
        || resp.json.get("observed").and_then(Value::as_str) == Some("maintenance");
    let already_running = resp.json.get("alreadyRunning") == Some(&Value::Bool(true));

    let final_status =
        if maintenance || !wait_explicit || wait_secs <= 0.0 || status_is_ready(&resp.json) {
            resp.json
        } else {
            poll_until_ready(config, &project_text, wait_secs).unwrap_or(resp.json)
        };

    if final_status.get("observed").and_then(Value::as_str) == Some("maintenance")
        || final_status.get("waitingForMaintenance") == Some(&Value::Bool(true))
    {
        if config.json {
            println!("{}", python_pretty(&final_status));
        } else {
            println!("Tofu start is queued behind offline storage maintenance.");
            print_status_human(&final_status, true);
        }
        return 0;
    }

    let ready = !wait_explicit || wait_secs <= 0.0 || status_is_ready(&final_status);
    if status_is_ready(&final_status) && already_running {
        if let Some(req_port) = doctor::requested_server_port(passthrough, &server_env) {
            let actual_port = final_status
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok());
            if actual_port.is_some() && actual_port != Some(req_port) {
                if config.json {
                    let mut out = final_status.as_object().cloned().unwrap_or_else(Map::new);
                    out.insert("ok".into(), json!(false));
                    out.insert("requestedPort".into(), json!(req_port));
                    out.insert(
                        "error".into(),
                        json!(format!(
                            "already running on port {:?}; requested port {req_port} requires restart",
                            actual_port
                        )),
                    );
                    println!("{}", python_pretty(&Value::Object(out)));
                } else {
                    eprintln!(
                        "Tofu is already ready at {}, but requested port {req_port} was not applied because start is idempotent.",
                        service_url(&final_status).unwrap_or_else(|| format!("port {:?}", actual_port))
                    );
                    eprintln!("Apply the configuration with a human-approved restart: tofu ctl restart -- --port {req_port}");
                }
                return 1;
            }
        }
    }

    if config.json {
        println!("{}", python_pretty(&final_status));
    } else if ready {
        let label = if already_running {
            "already running"
        } else {
            "started"
        };
        println!(
            "Tofu {label} (PID {:?}, port {:?}).",
            final_status.get("pid").and_then(Value::as_i64),
            final_status.get("port").and_then(Value::as_u64)
        );
        if let Some(url) = service_url(&final_status) {
            println!("Open  : {url}");
        }
    } else {
        eprintln!("Tofu was launched but did not become ready within {wait_secs:.0}s.");
        print_status_human(&final_status, true);
    }
    if ready {
        0
    } else {
        1
    }
}

fn check_live_and_approve(
    config: &CtlConfig,
    project: &Path,
    action: ApprovalAction,
    yes_flag: bool,
    require_approval_probe: bool,
) -> Result<Option<String>, i32> {
    let dotenv = resource_policy::read_project_dotenv(project);
    let empty = Env::new();
    let worker_data_dir = datapaths::worker_data_directory(project, &dotenv, &empty);
    let lock = lockstatus::read_lock_status(project, &worker_data_dir);
    let mut live = lock.truthy("running");

    if !live && require_approval_probe {
        let query = format!(
            "/status?projectPath={}&probe=0",
            percent_encode(&project.to_string_lossy())
        );
        if let Ok(resp) = http_client::get_json(
            &config.supervisor_host,
            config.supervisor_port,
            &query,
            DEFAULT_STATUS_TIMEOUT_SECS,
        ) {
            if resp.status == 200 && resp.json.get("running") == Some(&Value::Bool(true)) {
                live = true;
            }
        }
    }

    if !live {
        return Ok(None);
    }

    let ambient = envpolicy::process_environment();
    match approval::approve_lifecycle_if_needed(
        &worker_data_dir,
        project,
        action,
        yes_flag,
        &config.source,
        &ambient,
    ) {
        ApprovalDecision::Approved { approval_id, .. } => Ok(approval_id),
        ApprovalDecision::Declined => {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "action": action.as_str(),
                        "approvalRequired": true,
                        "error": format!("{} declined at interactive prompt", action.capitalized()),
                    }))
                );
            } else {
                eprintln!("{} cancelled.", action.capitalized());
            }
            Err(3)
        }
        ApprovalDecision::PendingRequired { request_id, reason } => {
            let short: String = request_id.chars().take(8).collect();
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "action": action.as_str(),
                        "approvalRequired": true,
                        "requestId": request_id,
                        "error": format!("{} requires human approval ({reason}).", action.capitalized()),
                    }))
                );
            } else {
                eprintln!(
                    "{} requires human approval ({reason}).",
                    action.capitalized()
                );
                eprintln!(
                    "Approve and execute the pending {} action in the Tofu UI (request {short}). \
                     The UI runs the action; use \"tofu ctl status\" to check completion. \
                     Human operators may instead run this command in their own interactive terminal.",
                    action.as_str()
                );
            }
            Err(3)
        }
        ApprovalDecision::StoreError(err) => {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "action": action.as_str(),
                        "error": format!("{} approval check failed: {err}", action.capitalized()),
                    }))
                );
            } else {
                eprintln!("{} approval check failed: {err}", action.capitalized());
            }
            Err(3)
        }
    }
}

fn cmd_stop(config: &CtlConfig, args: &[String]) -> i32 {
    let mut yes_flag = false;
    let mut require_approval = false;
    let mut ensure_mgr = false;
    for arg in args {
        match arg.as_str() {
            "-y" | "--yes" | "--force" => yes_flag = true,
            "--require-approval" => require_approval = true,
            "--ensure" => ensure_mgr = true,
            "-h" | "--help" => {
                println!("Usage: tofu ctl stop [-y|--yes|--force] [--require-approval] [--ensure] [--project PATH] [--supervisor-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl stop`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    if let Err(code) = check_live_and_approve(
        config,
        &project,
        ApprovalAction::Shutdown,
        yes_flag,
        require_approval,
    ) {
        return code;
    }

    if ensure_mgr {
        if let Err(err) = ensure_manager_ready(config, DEFAULT_ENSURE_TIMEOUT_SECS, true) {
            return emit_ensure_error(config, err);
        }
    }

    let body = json!({
        "projectPath": project.to_string_lossy(),
        "source": config.source,
    });
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_LIFECYCLE_TIMEOUT_SECS);
    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        "/stop",
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => return emit_manager_unavailable(config, "stop", &err),
    };

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if config.json {
        println!("{}", python_pretty(&resp.json));
    } else {
        let msg = resp
            .json
            .get("message")
            .or_else(|| resp.json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or(if ok { "stopped" } else { "stop failed" });
        if ok {
            println!("{msg}");
        } else {
            eprintln!("{msg}");
        }
    }
    if ok {
        0
    } else {
        1
    }
}

fn cmd_restart(config: &CtlConfig, args: &[String], passthrough: &[String]) -> i32 {
    let mut deferred = false;
    let mut yes_flag = false;
    let mut require_approval = false;
    let mut ensure_mgr = false;
    let mut wait_secs: f64 = 0.0;
    let mut wait_explicit = false;
    let mut uncertified_reason: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--deferred" => {
                deferred = true;
                i += 1;
            }
            "-y" | "--yes" | "--force" => {
                yes_flag = true;
                i += 1;
            }
            "--require-approval" => {
                require_approval = true;
                i += 1;
            }
            "--ensure" => {
                ensure_mgr = true;
                i += 1;
            }
            "--deploy-uncertified-engine" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --deploy-uncertified-engine requires a reason");
                    return 2;
                };
                uncertified_reason = Some(val.clone());
                i += 2;
            }
            s if s.starts_with("--deploy-uncertified-engine=") => {
                uncertified_reason = Some(s["--deploy-uncertified-engine=".len()..].to_owned());
                i += 1;
            }
            "--wait" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --wait requires a number of seconds");
                    return 2;
                };
                match parse_seconds(val, "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--wait=") => {
                match parse_seconds(&s["--wait=".len()..], "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--no-wait" => {
                wait_secs = 0.0;
                wait_explicit = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: tofu ctl restart [--deferred] [-y|--yes|--force] [--wait SECONDS | --no-wait] [--require-approval] [--ensure] [--deploy-uncertified-engine REASON] [--project PATH] [--supervisor-port N] [--json] [-- SERVER_ARGS...]"
                );
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl restart`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let server_env = collect_forwarded_server_env(&project);
    if !deferred {
        if let Some(option_err) =
            doctor::validate_forwarded_server_options(&project, passthrough, &server_env)
        {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({"ok": false, "error": option_err}))
                );
            } else {
                eprintln!("Cannot restart Tofu: {option_err}");
            }
            return 2;
        }
    }

    if uncertified_reason.is_some() && !approval::stdin_is_tty() {
        eprintln!(
            "Cannot restart Tofu: --deploy-uncertified-engine is an operator decision and is \
             accepted only from an interactive terminal; nothing was changed."
        );
        return 2;
    }

    let approval_id = if !deferred {
        match check_live_and_approve(
            config,
            &project,
            ApprovalAction::Restart,
            yes_flag,
            require_approval,
        ) {
            Ok(id) => id,
            Err(code) => return code,
        }
    } else {
        None
    };

    if ensure_mgr {
        if let Err(err) = ensure_manager_ready(config, DEFAULT_ENSURE_TIMEOUT_SECS, true) {
            return emit_ensure_error(config, err);
        }
    }

    let timeout = config.timeout_override.unwrap_or_else(|| {
        if deferred {
            DEFAULT_LIFECYCLE_TIMEOUT_SECS
        } else {
            DEFAULT_LIFECYCLE_TIMEOUT_SECS + 2.0 * tofu_manager::preparation::ARTIFACT_PREPARATION_SECONDS
        }
    });

    let (endpoint, body) = if deferred {
        (
            "/restart-deferred",
            json!({
                "projectPath": project_text,
                "source": config.source,
                "requestedAt": timing::now(),
            }),
        )
    } else {
        let server_args_val = if passthrough.is_empty() {
            Value::Null
        } else {
            json!(passthrough)
        };
        let mut map = Map::new();
        map.insert("projectPath".into(), json!(project_text));
        map.insert("source".into(), json!(config.source));
        map.insert("serverArgs".into(), server_args_val);
        map.insert("serverEnv".into(), json!(server_env));
        if let Some(reason) = &uncertified_reason {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let operator = std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            // The manager accepts the audited 32-hex decision id, not the raw
            // operator sentence. Derive it from this invocation's identity.
            let mut first = DefaultHasher::new();
            std::process::id().hash(&mut first);
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
                .hash(&mut first);
            reason.hash(&mut first);
            let mut second = DefaultHasher::new();
            operator.hash(&mut second);
            reason.hash(&mut second);
            let decision_id = format!("{:016x}{:016x}", first.finish(), second.finish());
            map.insert(
                "engineOverride".into(),
                json!({
                    "decisionId": decision_id,
                    "reason": reason,
                    "door": "tofu ctl restart",
                    "operator": operator,
                }),
            );
        }
        ("/restart", Value::Object(map))
    };

    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        endpoint,
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => {
            if approval_id.is_some() {
                approval::append_restart_outcome_log(
                    &project,
                    &config.source,
                    false,
                    "manager",
                    &err.to_string(),
                );
            }
            return emit_manager_unavailable(config, "restart", &err);
        }
    };

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if !ok {
        let msg = resp
            .json
            .get("message")
            .or_else(|| resp.json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("restart failed");
        if approval_id.is_some() {
            approval::append_restart_outcome_log(&project, &config.source, false, "manager", msg);
        }
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else {
            eprintln!("Restart failed: {msg}");
        }
        return 1;
    }

    let maintenance = resp.json.get("waitingForMaintenance") == Some(&Value::Bool(true))
        || resp.json.get("observed").and_then(Value::as_str) == Some("maintenance");
    if deferred || maintenance || !wait_explicit || wait_secs <= 0.0 || status_is_ready(&resp.json)
    {
        if approval_id.is_some() {
            approval::append_restart_outcome_log(&project, &config.source, true, "ready", "");
        }
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else if deferred {
            println!("Deferred worker restart accepted.");
        } else if maintenance {
            println!("Tofu restart is queued behind offline storage maintenance.");
        } else {
            println!(
                "Tofu restarted (PID {:?}, port {:?}).",
                resp.json.get("pid").and_then(Value::as_i64),
                resp.json.get("port").and_then(Value::as_u64)
            );
            if let Some(url) = service_url(&resp.json) {
                println!("Open: {url}");
            }
        }
        return 0;
    }

    let final_status = poll_until_ready(config, &project_text, wait_secs).unwrap_or(resp.json);
    let ready = status_is_ready(&final_status)
        || final_status.get("observed").and_then(Value::as_str) == Some("maintenance");
    if approval_id.is_some() {
        approval::append_restart_outcome_log(
            &project,
            &config.source,
            ready,
            if ready {
                "ready"
            } else {
                "new generation readiness"
            },
            if ready {
                ""
            } else {
                "new worker did not become ready before wait timeout"
            },
        );
    }
    if config.json {
        println!("{}", python_pretty(&final_status));
    } else if ready {
        println!(
            "Tofu restarted (PID {:?}, port {:?}).",
            final_status.get("pid").and_then(Value::as_i64),
            final_status.get("port").and_then(Value::as_u64)
        );
    } else {
        eprintln!(
            "Restart launched, but the new worker did not become ready within {wait_secs:.0}s."
        );
        print_status_human(&final_status, true);
    }
    if ready {
        0
    } else {
        1
    }
}

fn cmd_reload(config: &CtlConfig, args: &[String]) -> i32 {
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
                &expected[..expected.len().min(12)]
            );
        } else {
            println!(
                "Supervisor is already at generation {}.",
                &expected[..expected.len().min(12)]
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

/// Read the final `max_lines` lines from `path` natively in Rust.
pub fn read_tail_lines(path: &Path, max_lines: usize) -> std::io::Result<Vec<String>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(max_lines.min(MAX_LOG_LINES));
    for line in reader.lines() {
        let line = line?;
        if ring.len() == max_lines {
            ring.pop_front();
        }
        ring.push_back(line);
    }
    Ok(ring.into_iter().collect())
}

fn cmd_logs(config: &CtlConfig, args: &[String]) -> i32 {
    let mut manager_log = false;
    let mut front_door_log = false;
    let mut follow = false;
    let mut lines = DEFAULT_LOG_LINES;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manager" => {
                manager_log = true;
                i += 1;
            }
            "--front-door" => {
                front_door_log = true;
                i += 1;
            }
            "-f" | "--follow" => {
                follow = true;
                i += 1;
            }
            "-n" | "--lines" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --lines requires an integer from 1 to 1000");
                    return 2;
                };
                match parse_log_lines(val) {
                    Ok(n) => lines = n,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--lines=") => {
                match parse_log_lines(&s["--lines=".len()..]) {
                    Ok(n) => lines = n,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu ctl logs [--manager | --front-door] [-n|--lines N] [-f|--follow] [--project PATH]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl logs`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let mut resolved_path: Option<PathBuf> = None;

    if !front_door_log {
        let query = format!(
            "/status?projectPath={}&probe=0",
            percent_encode(&project_text)
        );
        if let Ok(resp) =
            http_client::get_json(&config.supervisor_host, config.supervisor_port, &query, 1.5)
        {
            if resp.status == 200 {
                let key = if manager_log {
                    "managerLog"
                } else {
                    "workerLog"
                };
                if let Some(p) = resp
                    .json
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    resolved_path = Some(PathBuf::from(p));
                }
            }
        }
    }

    let (role, log_path) = if front_door_log {
        ("front-door", project.join("logs/front-door.log"))
    } else if manager_log {
        (
            "manager",
            resolved_path.unwrap_or_else(|| project.join("logs/server-manager.log")),
        )
    } else {
        (
            "worker",
            resolved_path.unwrap_or_else(|| project.join("logs/server-console.log")),
        )
    };

    if !log_path.is_file() {
        eprintln!("No {role} log exists yet at {}.", log_path.display());
        eprintln!("Status  : tofu ctl status");
        eprintln!("Diagnose: tofu doctor");
        return 1;
    }

    let tail = match read_tail_lines(&log_path, lines) {
        Ok(tail) => tail,
        Err(err) => {
            eprintln!("Cannot read {}: {err}", log_path.display());
            return 1;
        }
    };
    let mut stdout = std::io::stdout().lock();
    for line in tail {
        let _ = writeln!(stdout, "{line}");
    }
    let _ = stdout.flush();

    if !follow {
        return 0;
    }

    let mut file = match File::open(&log_path) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("Cannot follow {}: {err}", log_path.display());
            return 1;
        }
    };
    let mut offset = file.seek(SeekFrom::End(0)).unwrap_or(0);
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => {
                if let Ok(meta) = std::fs::metadata(&log_path) {
                    if meta.len() < offset {
                        if let Ok(reopened) = File::open(&log_path) {
                            file = reopened;
                            offset = 0;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                    return 0;
                }
            }
            Err(err) => {
                eprintln!("Error reading {}: {err}", log_path.display());
                return 1;
            }
        }
    }
}

pub fn cmd_doctor_like(config: &CtlConfig, args: &[String], mode: DoctorMode) -> i32 {
    let mut port_override: Option<u16> = None;
    let mut front_port_override: Option<u16> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --port requires a TCP port");
                    return 2;
                };
                match parse_port(val, "--port") {
                    Ok(port) => port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--port=") => {
                match parse_port(&s["--port=".len()..], "--port") {
                    Ok(port) => port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--front-port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --front-port requires a TCP port");
                    return 2;
                };
                match parse_port(val, "--front-port") {
                    Ok(port) => front_port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--front-port=") => {
                match parse_port(&s["--front-port=".len()..], "--front-port") {
                    Ok(port) => front_port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "-h" | "--help" => {
                let cmd = match mode {
                    DoctorMode::Doctor => "tofu doctor",
                    DoctorMode::Health => "tofu ctl health",
                };
                println!("Usage: {cmd} [--project PATH] [--supervisor-port N] [--port N] [--front-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}`");
                return 2;
            }
        }
    }

    let opts = DoctorOptions {
        project: config.project.clone(),
        supervisor_host: config.supervisor_host.clone(),
        supervisor_port: config.supervisor_port,
        port_override,
        front_port_override,
        json: config.json,
        mode,
        probe_timeout_secs: config
            .timeout_override
            .unwrap_or(DEFAULT_PROBE_TIMEOUT_SECS),
    };
    run_doctor(&opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_recovery_crontab_replaces_guard_and_preserves_unrelated() {
        let existing = "\
0 3 * * * /usr/local/bin/backup.sh
* * * * * /srv/tofu/deploy/tofu_guard.sh --check # tofu_guard
@reboot cd /srv/tofu && python serverctl.py ensure # tofu_manager
";
        let rendered = render_recovery_crontab(
            existing,
            Path::new("/srv/my tofu"),
            Path::new("/usr/local/bin/tofu"),
        );
        assert!(rendered.contains("0 3 * * * /usr/local/bin/backup.sh"));
        assert!(!rendered.contains("tofu_guard"));
        assert_eq!(rendered.matches("# tofu_manager").count(), 2);
        assert!(rendered.contains("'/srv/my tofu'"));
        assert!(rendered.contains("ctl ensure --project '/srv/my tofu'"));
    }
}
