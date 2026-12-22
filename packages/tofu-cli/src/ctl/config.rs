use crate::doctor::STARTUP_STUCK_SECONDS;
use crate::http_client::HttpError;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::python_pretty;
use tofu_manager::resource_policy;
use tofu_manager::timing;

pub(super) const DEFAULT_SUPERVISOR_PORT: u16 = 15001;
pub(super) const DEFAULT_STATUS_TIMEOUT_SECS: f64 = 12.0;
pub(super) const DEFAULT_LIFECYCLE_TIMEOUT_SECS: f64 = 180.0;
pub(super) const DEFAULT_RELOAD_TIMEOUT_SECS: f64 = 5.0;
pub(super) const DEFAULT_ENSURE_TIMEOUT_SECS: f64 = 15.0;
pub(super) const DEFAULT_LOG_LINES: usize = 100;
pub(super) const MAX_LOG_LINES: usize = 1000;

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
        tofu_manager::win32::canonical_path(&self.project)
    }
}

pub(super) fn parse_port(raw: &str, flag: &str) -> Result<u16, String> {
    envpolicy::valid_port(raw).ok_or_else(|| format!("{flag} must be an integer from 1 to 65535"))
}

pub(super) fn parse_seconds(raw: &str, flag: &str) -> Result<f64, String> {
    let val: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{flag} must be a non-negative number of seconds"))?;
    if !val.is_finite() || !(0.0..=3600.0).contains(&val) {
        return Err(format!("{flag} must be between 0 and 3600 seconds"));
    }
    Ok(val)
}

pub(super) fn parse_log_lines(raw: &str) -> Result<usize, String> {
    let val: usize = raw
        .trim()
        .parse()
        .map_err(|_| "--lines must be an integer from 1 to 1000".to_owned())?;
    if !(1..=MAX_LOG_LINES).contains(&val) {
        return Err("--lines must be an integer from 1 to 1000".into());
    }
    Ok(val)
}

pub(super) fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

pub(super) fn print_ctl_usage() {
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
  inspect-llm          Audit outbound LLM calls by model/provider/caller and inspect routing provenance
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

pub(super) fn check_inherited_instance_env(config: &CtlConfig) -> Result<(), String> {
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
    let inherited = tofu_manager::win32::canonical_path(Path::new(trimmed));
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

pub(super) fn status_is_ready(status: &Value) -> bool {
    status.get("running") == Some(&Value::Bool(true))
        && status.get("observed").and_then(Value::as_str) == Some("running")
        && (status.get("liveness") == Some(&Value::Bool(true))
            || status.get("health") == Some(&Value::Bool(true)))
        && status.get("ready") == Some(&Value::Bool(true))
}

pub(super) fn startup_age_seconds(status: &Value) -> f64 {
    let started = status
        .get("processStartedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if started <= 0.0 {
        return 0.0;
    }
    (timing::now() - started).max(0.0)
}

pub(super) fn startup_in_progress(status: &Value) -> bool {
    let live = status.get("liveness") == Some(&Value::Bool(true))
        || status.get("health") == Some(&Value::Bool(true));
    let obs = status.get("observed").and_then(Value::as_str).unwrap_or("");
    status.get("running") == Some(&Value::Bool(true))
        && live
        && matches!(obs, "starting" | "degraded")
        && status.get("ready") != Some(&Value::Bool(true))
        && status.get("readinessState").and_then(Value::as_str) == Some("starting")
}

pub(super) fn startup_is_stuck(status: &Value) -> bool {
    let obs = status.get("observed").and_then(Value::as_str).unwrap_or("");
    matches!(obs, "starting" | "degraded")
        && status.get("ready") != Some(&Value::Bool(true))
        && !startup_in_progress(status)
        && startup_age_seconds(status) >= STARTUP_STUCK_SECONDS
}

pub(super) fn service_url(status: &Value) -> Option<String> {
    let port = status.get("port").and_then(Value::as_u64)?;
    let scheme = status
        .get("probeScheme")
        .or_else(|| status.get("scheme"))
        .and_then(Value::as_str)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    Some(format!("{scheme}://localhost:{port}"))
}

pub(super) fn emit_manager_unavailable(config: &CtlConfig, action: &str, err: &HttpError) -> i32 {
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
