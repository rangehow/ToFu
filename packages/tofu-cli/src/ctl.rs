//! Native Rust `tofu ctl` lifecycle controller replacing `serverctl.py`.
//!
//! Talks HTTP directly over loopback TCP to `tofu-manager` (`GET /status`,
//! `POST /start`, `POST /stop`, `POST /restart`, `POST /restart-deferred`,
//! `POST /reload`) with exact `supervisor_protocol` JSON payload parity,
//! plus native log tailing (`logs`) and diagnostics (`health`, `doctor`).

use crate::doctor::{run_doctor, DoctorMode, DoctorOptions, DEFAULT_PROBE_TIMEOUT_SECS};
use crate::http_client::{self, percent_encode, HttpError};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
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
        }
    }

    fn canonical_project(&self) -> PathBuf {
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

fn print_ctl_usage() {
    println!(
        "\
Usage: tofu ctl [GLOBAL_OPTIONS] <ACTION> [ACTION_OPTIONS]

Actions:
  start      Start Tofu through the lifecycle manager (POST /start)
  stop       Stop Tofu and keep it stopped (POST /stop)
  restart    Restart Tofu through the lifecycle manager (POST /restart)
  status     Show owner, desired and observed worker state (GET /status)
  reload     Reload the lifecycle manager in place (POST /reload)
  logs       Show worker, manager, or front-door logs
  health     Live server health probe (/healthz, /api/health, lock & binaries)
  doctor     Read-only lifecycle and binary diagnostics

Global options (accepted before or after <ACTION>):
  --project PATH           Project checkout path (default: auto-detected)
  --supervisor-host HOST   Supervisor bind host (default: TOFU_SUPERVISOR_HOST or 127.0.0.1)
  --supervisor-port N      Supervisor TCP port (default: TOFU_SUPERVISOR_PORT or 15001)
  --source LABEL           Lifecycle control source label (default: tofu-ctl)
  --timeout SECONDS        HTTP request timeout override
  --json                   Emit machine-readable JSON output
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

    let Some(action) = action else {
        if action_args.iter().any(|a| a == "-h" || a == "--help") {
            print_ctl_usage();
            return 0;
        }
        eprintln!("error: missing `tofu ctl` action (expected start|stop|restart|status|reload|logs|health|doctor)");
        return 2;
    };

    match action.as_str() {
        "status" => cmd_status(&config, &action_args),
        "start" => cmd_start(&config, &action_args, &passthrough_args),
        "stop" => cmd_stop(&config, &action_args),
        "restart" => cmd_restart(&config, &action_args, &passthrough_args),
        "reload" => cmd_reload(&config, &action_args),
        "logs" => cmd_logs(&config, &action_args),
        "health" => cmd_doctor_like(&config, &action_args, DoctorMode::Health),
        "doctor" => cmd_doctor_like(&config, &action_args, DoctorMode::Doctor),
        other => {
            eprintln!(
                "error: unknown `tofu ctl` action `{other}` (expected start|stop|restart|status|reload|logs|health|doctor)"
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
            let ready = status_is_ready(&resp.json);
            let liveness = resp.json.get("liveness") == Some(&Value::Bool(true))
                || resp.json.get("health") == Some(&Value::Bool(true));
            let app_url = if ready { service_url(&resp.json) } else { None };
            let mut merged = resp.json.as_object().cloned().unwrap_or_else(Map::new);
            merged.insert("commandOk".into(), json!(true));
            merged.insert("managerOnline".into(), json!(true));
            merged.insert("ready".into(), json!(ready));
            merged.insert("applicationReachable".into(), json!(liveness));
            merged.insert("applicationUrl".into(), json!(app_url));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                print_status_human(&payload, true);
            }
            let observed = payload
                .get("observed")
                .and_then(Value::as_str)
                .unwrap_or("");
            let unhealthy = matches!(observed, "conflict" | "crashloop" | "degraded");
            if unhealthy {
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
            // Offline fallback: inspect local lock, storage lease and listener PIDs
            // exactly like `serverctl.py cmd_status`.
            let dotenv = resource_policy::read_project_dotenv(&project);
            let ambient = envpolicy::process_environment();
            let empty = Env::new();
            let worker_data_dir = datapaths::worker_data_directory(&project, &dotenv, &empty);
            let storage_data_dir = datapaths::storage_data_directory(&project, &empty);
            let mut merged = lockstatus::read_lock_status(&project, &worker_data_dir);
            let storage_lease = lockstatus::read_storage_lease_status(&storage_data_dir);
            let port = ambient
                .get("PORT")
                .or_else(|| dotenv.get("PORT"))
                .and_then(|v| envpolicy::valid_port(v))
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
            merged.insert("desired".into(), json!("unknown"));
            merged.insert("observed".into(), json!(observed));
            merged.insert("port".into(), json!(port));
            merged.insert("foreignListenerPids".into(), json!(foreign));
            merged.insert("storageLease".into(), Value::Object(storage_lease));
            merged.insert("lastError".into(), json!("manager is not running"));
            merged.insert("commandOk".into(), json!(true));
            merged.insert("managerOnline".into(), json!(false));
            merged.insert("ready".into(), json!(false));
            merged.insert("applicationReachable".into(), json!(false));
            merged.insert("applicationUrl".into(), Value::Null);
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
                    || matches!(observed, "maintenance" | "conflict" | "crashloop");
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
            "-h" | "--help" => {
                println!("Usage: tofu ctl start [--wait SECONDS | --no-wait] [--project PATH] [--supervisor-port N] [--json] [-- SERVER_ARGS...]");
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
    if maintenance || !wait_explicit || wait_secs <= 0.0 || status_is_ready(&resp.json) {
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else if maintenance {
            println!("Tofu start is queued behind offline storage maintenance.");
            print_status_human(&resp.json, true);
        } else {
            let label = if resp.json.get("alreadyRunning") == Some(&Value::Bool(true)) {
                "already running"
            } else {
                "started"
            };
            println!(
                "Tofu {label} (PID {:?}, port {:?}).",
                resp.json.get("pid").and_then(Value::as_i64),
                resp.json.get("port").and_then(Value::as_u64)
            );
            if let Some(url) = service_url(&resp.json) {
                println!("Open  : {url}");
            }
        }
        return 0;
    }

    let final_status = poll_until_ready(config, &project_text, wait_secs).unwrap_or(resp.json);
    let ready = status_is_ready(&final_status)
        || final_status.get("observed").and_then(Value::as_str) == Some("maintenance");
    if config.json {
        println!("{}", python_pretty(&final_status));
    } else if ready {
        println!(
            "Tofu started (PID {:?}, port {:?}).",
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

fn cmd_stop(config: &CtlConfig, args: &[String]) -> i32 {
    for arg in args {
        match arg.as_str() {
            "-y" | "--yes" => {}
            "-h" | "--help" => {
                println!("Usage: tofu ctl stop [-y|--yes] [--project PATH] [--supervisor-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl stop`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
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
    let mut wait_secs: f64 = 0.0;
    let mut wait_explicit = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--deferred" => {
                deferred = true;
                i += 1;
            }
            "-y" | "--yes" => {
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
                println!("Usage: tofu ctl restart [--deferred] [--wait SECONDS | --no-wait] [--project PATH] [--supervisor-port N] [--json] [-- SERVER_ARGS...]");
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
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_LIFECYCLE_TIMEOUT_SECS);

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
        let server_env = collect_forwarded_server_env(&project);
        let server_args_val = if passthrough.is_empty() {
            Value::Null
        } else {
            json!(passthrough)
        };
        (
            "/restart",
            json!({
                "projectPath": project_text,
                "source": config.source,
                "serverArgs": server_args_val,
                "serverEnv": server_env,
            }),
        )
    };

    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        endpoint,
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => return emit_manager_unavailable(config, "restart", &err),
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
                .unwrap_or("restart failed");
            eprintln!("Restart failed: {msg}");
        }
        return 1;
    }

    let maintenance = resp.json.get("waitingForMaintenance") == Some(&Value::Bool(true))
        || resp.json.get("observed").and_then(Value::as_str) == Some("maintenance");
    if deferred || maintenance || !wait_explicit || wait_secs <= 0.0 || status_is_ready(&resp.json)
    {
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
