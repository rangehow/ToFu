use crate::envpolicy::path_is_pytest_owned;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(super) const DEFAULT_PORT: u16 = 15001;

pub struct Config {
    pub host: String,
    pub port: u16,
    pub allowlist: BTreeSet<String>,
    pub source_root: PathBuf,
    pub owner_pid: Option<i64>,
}

pub(super) fn realpath(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// `parse_allowlist`.
pub fn parse_allowlist(raw: &str) -> BTreeSet<String> {
    raw.split(':')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(realpath)
        .collect()
}

/// `parse_owner_pid`.
pub fn parse_owner_pid(raw: Option<&str>) -> Result<Option<i64>, String> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    match raw.parse::<i64>() {
        Ok(pid) if pid > 0 => Ok(Some(pid)),
        _ => Err("TOFU_SUPERVISOR_OWNER_PID must be a positive PID".into()),
    }
}

pub(super) fn parse_supervisor_port(raw: Option<&str>) -> u16 {
    raw.and_then(|raw| raw.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(DEFAULT_PORT)
}

/// The loopback lifecycle-manager port this process serves. The same value is
/// forwarded to the managed worker so its browser restart door can attach.
pub fn configured_port() -> u16 {
    parse_supervisor_port(std::env::var("TOFU_SUPERVISOR_PORT").ok().as_deref())
}

impl Config {
    pub fn from_environment(source_root: Option<PathBuf>) -> Result<Config, String> {
        let host = std::env::var("TOFU_SUPERVISOR_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port = configured_port();
        let configured = std::env::var("TOFU_SUPERVISOR_PROJECTS").unwrap_or_default();
        let mut allowlist = parse_allowlist(&configured);
        let source_root = source_root
            .or_else(|| allowlist.iter().next().map(PathBuf::from))
            .ok_or("--source-root is required when TOFU_SUPERVISOR_PROJECTS is empty")?;
        let source_root = std::fs::canonicalize(&source_root)
            .map_err(|e| format!("{}: {e}", source_root.display()))?;
        if configured.trim().is_empty() {
            allowlist.insert(source_root.to_string_lossy().into_owned());
        }
        let owner_pid =
            parse_owner_pid(std::env::var("TOFU_SUPERVISOR_OWNER_PID").ok().as_deref())?;
        Ok(Config {
            host,
            port,
            allowlist,
            source_root,
            owner_pid,
        })
    }
}

/// `is_allowed`: allow-listed and still a Tofu checkout (requires the native
/// manager manifest sentinel).
pub fn is_allowed(project: &str, allowlist: &BTreeSet<String>) -> bool {
    if project.is_empty() {
        return false;
    }
    let canonical = realpath(project);
    let root = Path::new(&canonical);
    allowlist.contains(&canonical) && root.join(crate::ownership::SENTINEL_RELATIVE).is_file()
}

/// `lifecycle_control_source_error`.
pub fn lifecycle_control_source_error(project: &str, source: Option<&Value>) -> String {
    let text = match source {
        Some(Value::String(text)) => text.to_lowercase(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().to_lowercase(),
    };
    let parts: BTreeSet<String> = text
        .replace('_', "-")
        .split('-')
        .map(str::to_owned)
        .collect();
    if ["test", "tests", "pytest"]
        .iter()
        .any(|part| parts.contains(*part))
        && !path_is_pytest_owned(project, Path::new(project))
    {
        return "Test lifecycle control cannot target a production checkout.".into();
    }
    String::new()
}
