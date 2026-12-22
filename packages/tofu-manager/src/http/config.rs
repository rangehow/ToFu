use crate::envpolicy::path_is_pytest_owned;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(super) const DEFAULT_PORT: u16 = 15001;

/// Dedicated process exit code when the supervisor listener port is already held
/// (`EADDRINUSE`), so watchdogs (`supervisor.sh`) can retire beside an existing
/// healthy supervisor instead of looping forever.
pub const EXIT_ADDR_IN_USE: i32 = 98;

/// Error returned when binding the supervisor listener fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindListenerError {
    pub message: String,
    pub addr_in_use: bool,
}

impl std::fmt::Display for BindListenerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Bind the supervisor listener, distinguishing `AddrInUse` from other errors.
pub fn bind_supervisor_listener_classified(
    host: &str,
    port: u16,
) -> Result<std::net::TcpListener, BindListenerError> {
    std::net::TcpListener::bind((host, port)).map_err(|error| {
        let addr_in_use = error.kind() == std::io::ErrorKind::AddrInUse;
        let owners = if addr_in_use {
            crate::lockstatus::listener_pids(port)
        } else {
            Vec::new()
        };
        let message = if owners.is_empty() {
            format!("cannot bind {host}:{port}: {error}")
        } else {
            let owners = owners
                .iter()
                .map(|pid| pid.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!("cannot bind {host}:{port}: {error} (port is already owned by pid {owners})")
        };
        BindListenerError {
            message,
            addr_in_use,
        }
    })
}

/// Bind the supervisor listener, failing closed with an attributable owner when
/// the loopback address is already held. A second manager must never start
/// beside the live one: name the listener's PID(s) so the caller can tell a
/// still-running supervisor apart from an unrelated process on the port.
pub fn bind_supervisor_listener(host: &str, port: u16) -> Result<std::net::TcpListener, String> {
    bind_supervisor_listener_classified(host, port).map_err(|err| err.message)
}

pub struct Config {
    pub host: String,
    pub port: u16,
    pub allowlist: BTreeSet<String>,
    pub source_root: PathBuf,
    pub owner_pid: Option<i64>,
}

pub(super) fn realpath(path: &str) -> String {
    crate::win32::canonical_path(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// `parse_allowlist`: splits on the platform path-list separator (`;` on
/// Windows so `C:\...` drive colons stay intact, `:` on Unix).
pub fn parse_allowlist(raw: &str) -> BTreeSet<String> {
    parse_allowlist_with_separator(raw, if cfg!(windows) { ';' } else { ':' })
}

pub(crate) fn parse_allowlist_with_separator(raw: &str, separator: char) -> BTreeSet<String> {
    raw.split(separator)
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
            .map(crate::win32::normalize_path)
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

/// `is_allowed`: allow-listed and still a Tofu checkout or staged desktop
/// bundle (requires either the native manager manifest sentinel or the
/// packaged prebuilt/version + Vite manifest sentinels).
pub fn is_allowed(project: &str, allowlist: &BTreeSet<String>) -> bool {
    if project.is_empty() {
        return false;
    }
    let canonical = realpath(project);
    let root = Path::new(&canonical);
    allowlist.contains(&canonical) && crate::ownership::is_valid_project_root(root)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_semicolon_allowlist_preserves_drive_colons() {
        let parsed =
            parse_allowlist_with_separator(r"C:\Program Files\Tofu; D:\Users\Dev\Tofu ; ", ';');
        assert!(parsed.contains(r"C:\Program Files\Tofu"), "{parsed:?}");
        assert!(parsed.contains(r"D:\Users\Dev\Tofu"), "{parsed:?}");
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn is_allowed_accepts_lean_staged_desktop_bundles() {
        let dir =
            std::env::temp_dir().join(format!("tofu-manager-bundle-allow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("static/vite")).unwrap();
        let canonical = realpath(&dir.to_string_lossy());
        let mut allowlist = BTreeSet::new();
        allowlist.insert(canonical.clone());

        assert!(!is_allowed(&canonical, &allowlist));
        std::fs::write(dir.join("VERSION"), "0.20.0\n").unwrap();
        std::fs::write(dir.join("static/vite/manifest.json"), "{}").unwrap();
        assert!(is_allowed(&canonical, &allowlist));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;

    #[test]
    fn bind_conflict_names_the_listener_owner_and_starts_nothing() {
        let held = bind_supervisor_listener("127.0.0.1", 0).expect("bind ephemeral port");
        let port = held.local_addr().expect("local addr").port();
        let error = bind_supervisor_listener("127.0.0.1", port)
            .expect_err("second bind on an owned port must refuse");
        assert!(
            error.starts_with(&format!("cannot bind 127.0.0.1:{port}:")),
            "unexpected bind error: {error}"
        );
        assert!(
            error.contains(&format!("pid {}", std::process::id())),
            "bind refusal must name the listening owner pid: {error}"
        );
    }
}
