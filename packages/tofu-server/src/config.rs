//! Explicit composition configuration.
//!
//! Every value is read from a named environment variable the retained
//! application already publishes, or supplied by the binary's explicit CLI
//! flag. There is intentionally no "proxy to Python" switch: a named upstream
//! is a configuration error because this binary never proxies.
//!
//! Production launchers (`tofu-manager`, `tofu ctl`, `supervisor.sh`, the
//! system-supervisord template and the Docker image) speak `PORT` /
//! `BIND_HOST`, not `TOFU_FRONT_LISTEN`. Both spellings are accepted here so
//! one binary replaces `python server.py` without a translation shim. TLS is
//! not composed: `TOFU_TLS=1` or a certificate variable is a typed refusal,
//! never a silent HTTP downgrade.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};

use crate::logging::LogLevel;

/// Default listener used when neither `TOFU_FRONT_LISTEN` nor `PORT` is set.
/// This is the production Tofu server (not the front-door-only process), so it
/// keeps the historical all-interface default: `server.py` bound `0.0.0.0`
/// unless `BIND_HOST` narrowed it.
pub const DEFAULT_BIND_HOST: &str = "0.0.0.0";
/// Historical `server.py` / `server_manager` default port.
pub const DEFAULT_PORT: u16 = 15000;
/// Native storage connection document inside the selected data root.
pub const NATIVE_STORAGE_CONNECTION_FILE: &str = "native-storage-connection.json";

/// One storage authority the server connects to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageConfig {
    /// `TOFU_STORAGE_CONNECTION_FILE`: loopback storage.v2 connection document.
    pub connection_file: PathBuf,
    /// `TOFUDB_OWNER_ID`: the authority identity, not the request principal.
    pub owner_id: u64,
}

/// Typed configuration refusal. The binary renders it and exits `2`; the
/// library never silently substitutes a different behavior.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// `TOFU_FRONT_UPSTREAM` named a Python origin.
    UpstreamUnsupported(String),
    /// `TOFU_FRONT_LISTEN` or `--listen` is not a socket address.
    InvalidListen(String),
    /// `BIND_HOST` is not a resolvable host.
    InvalidBindHost(String),
    /// `PORT` is not a TCP port.
    InvalidPort(String),
    /// This composition has no TLS listener; a TLS request must not silently
    /// become plaintext HTTP.
    TlsUnsupported(String),
    /// `TOFUDB_OWNER_ID` is not a positive integer.
    InvalidOwnerId(String),
    /// The manager's execution service record must be an absolute path.
    InvalidExecutionStatePath(PathBuf),
    /// `--log-level` is not a supported level.
    InvalidLogLevel(String),
    /// The command line carried an unknown argument.
    UnknownArgument(String),
    /// `--listen`/`--log-level` had no value.
    MissingValue(String),
    /// `TOFU_LOCAL_KERNEL=1` stdin secret was missing or failed format validation.
    InvalidLocalKernelSecret,
    /// `TOFU_LOCAL_KERNEL=1` requires binding strictly on `127.0.0.1`.
    LocalKernelNonLoopback(SocketAddr),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UpstreamUnsupported(value) => write!(
                formatter,
                "TOFU_FRONT_UPSTREAM={value} names a Python origin, but tofu-server is the \
                 Rust-only composition and never proxies; unset it or set it to 'standalone'"
            ),
            Self::InvalidListen(value) => {
                write!(formatter, "listen address is not a socket address: {value}")
            }
            Self::InvalidBindHost(value) => {
                write!(formatter, "BIND_HOST is not a resolvable host: {value}")
            }
            Self::InvalidPort(value) => {
                write!(formatter, "PORT is not a TCP port: {value}")
            }
            Self::TlsUnsupported(detail) => write!(
                formatter,
                "{detail}; tofu-server composes plaintext HTTP only, and silently serving \
                 plaintext after a TLS request would downgrade the deployment"
            ),
            Self::InvalidOwnerId(value) => {
                write!(
                    formatter,
                    "TOFUDB_OWNER_ID must be a positive integer: {value}"
                )
            }
            Self::InvalidExecutionStatePath(path) => write!(
                formatter,
                "{} must be an absolute path: {}",
                tofu_contracts::MANAGED_EXECUTION_STATE_FILE_ENV,
                path.display()
            ),
            Self::InvalidLogLevel(value) => write!(
                formatter,
                "log level must be one of debug|info|warn|error: {value}"
            ),
            Self::UnknownArgument(value) => write!(formatter, "unknown argument: {value}"),
            Self::MissingValue(flag) => write!(formatter, "{flag} requires a value"),
            Self::InvalidLocalKernelSecret => write!(
                formatter,
                "TOFU_LOCAL_KERNEL requires a single stdin line matching tofu_admin_<64 lowercase hex>"
            ),
            Self::LocalKernelNonLoopback(addr) => write!(
                formatter,
                "TOFU_LOCAL_KERNEL must bind strictly on 127.0.0.1, refused {addr}"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The complete, explicit configuration of one server process.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Address the listener binds. `127.0.0.1:0` is valid and binds ephemeral.
    pub listen: SocketAddr,
    /// Checkout `static/` tree served for `/static/*`, `/login`, `/dashboard`.
    pub static_root: PathBuf,
    /// SPA entry document served for `/` and `/index.html`.
    pub index_file: PathBuf,
    /// Data root containing `.server.lock`, `config/auth.json` and the native
    /// storage connection document. Resolved by the front host's one data-root
    /// helper, not recomputed here.
    pub data_dir: PathBuf,
    /// Storage authority. `None` keeps health/static and fail-closed data routes.
    pub storage: Option<StorageConfig>,
    /// Logging verbosity. Operational only; it never gates product behavior.
    pub log_level: LogLevel,
}

impl ServerConfig {
    /// Read the composition contract from the environment.
    ///
    /// Existing variables (shared with the retained application and its
    /// launchers): `TOFU_FRONT_LISTEN`, `PORT`, `BIND_HOST`,
    /// `TOFU_PROJECT_PATH`, `TOFU_FRONT_UPSTREAM`, `TOFU_FRONT_STATIC`,
    /// `TOFU_FRONT_INDEX`, `TOFU_STORAGE_CONNECTION_FILE`, `TOFUDB_OWNER_ID`,
    /// `TOFU_PUSH_SECRET`, `TOFU_TLS`, `TLS_CERTFILE`, `TLS_KEYFILE`.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_env_with_listen(None)
    }

    /// Read the composition contract from the environment with an optional
    /// explicit CLI `--listen` address. When `--listen` is supplied (for
    /// example `tofu-local-kernel` passing `--listen 127.0.0.1:0` alongside
    /// `PORT=0`), the explicit CLI address wins without failing on `PORT=0`.
    pub fn from_env_with_listen(listen_override: Option<SocketAddr>) -> Result<Self, ConfigError> {
        if let Ok(raw) = std::env::var("TOFU_FRONT_UPSTREAM") {
            validate_upstream(&raw)?;
        }
        validate_no_tls()?;
        let listen = match listen_override {
            Some(addr) => addr,
            None => resolve_listen()?,
        };
        let project_root = project_root();
        let static_root = env_path("TOFU_FRONT_STATIC").unwrap_or_else(|| {
            let direct = project_root.join("static");
            if direct.is_dir() {
                direct
            } else {
                let slotted = project_root.join("current").join("static");
                if slotted.is_dir() {
                    slotted
                } else {
                    direct
                }
            }
        });
        let index_file = env_path("TOFU_FRONT_INDEX").unwrap_or_else(|| {
            let direct = project_root.join("index.html");
            if direct.is_file() {
                direct
            } else {
                let slotted = project_root.join("current").join("index.html");
                if slotted.is_file() {
                    slotted
                } else {
                    direct
                }
            }
        });
        let data_dir = tofu_front_host::data_dir();
        let storage = resolve_storage(&data_dir)?;
        Ok(Self {
            listen,
            static_root,
            index_file,
            data_dir,
            storage,
            log_level: LogLevel::Info,
        })
    }

    /// Replace the listen address, used by the binary's explicit `--listen`.
    pub fn with_listen(mut self, listen: SocketAddr) -> Self {
        self.listen = listen;
        self
    }

    /// Replace the logging verbosity, used by the binary's explicit
    /// `--log-level`. Logging detail is not a product capability.
    pub fn with_log_level(mut self, level: LogLevel) -> Self {
        self.log_level = level;
        self
    }
}

/// `TOFU_PROJECT_PATH` (set by every launcher) or the process cwd.
pub(crate) fn project_root() -> PathBuf {
    let raw = std::env::var("TOFU_PROJECT_PATH")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    tofu_front_host::normalize_path(raw)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(|value| tofu_front_host::normalize_path(PathBuf::from(value)))
}

/// `TOFU_FRONT_LISTEN` remains the explicit front-door spelling. Otherwise the
/// launcher contract is `BIND_HOST` + `PORT`, matching `server.py`.
fn resolve_listen() -> Result<SocketAddr, ConfigError> {
    let front = std::env::var("TOFU_FRONT_LISTEN").ok();
    let host = std::env::var("BIND_HOST").ok();
    let port = std::env::var("PORT").ok();
    if crate::local_kernel::is_local_kernel_env()
        && trimmed(front.as_deref()).is_none()
        && trimmed(port.as_deref()) == Some("0")
    {
        return Ok(SocketAddr::from(([127, 0, 0, 1], 0)));
    }
    parse_listen(front.as_deref(), host.as_deref(), port.as_deref())
}

fn trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

/// Resolve the listener from either the explicit front-door spelling or the
/// launcher's `BIND_HOST` + `PORT` pair.
fn parse_listen(
    front: Option<&str>,
    host: Option<&str>,
    port: Option<&str>,
) -> Result<SocketAddr, ConfigError> {
    if let Some(raw) = trimmed(front) {
        return raw
            .parse()
            .map_err(|_| ConfigError::InvalidListen(raw.to_owned()));
    }
    let host = trimmed(host).unwrap_or(DEFAULT_BIND_HOST);
    let raw_port = trimmed(port)
        .map(str::to_owned)
        .unwrap_or_else(|| DEFAULT_PORT.to_string());
    let port: u16 = raw_port
        .parse()
        .map_err(|_| ConfigError::InvalidPort(raw_port.clone()))?;
    if port == 0 {
        return Err(ConfigError::InvalidPort(raw_port));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .ok_or_else(|| ConfigError::InvalidBindHost(host.to_owned()))
}

/// One authority: an explicit `TOFU_STORAGE_CONNECTION_FILE`, else the native
/// storage document inside the selected data root when it exists. A missing
/// document keeps the declared unconfigured mode; it never opens a fallback.
fn resolve_storage(data_dir: &Path) -> Result<Option<StorageConfig>, ConfigError> {
    let connection_file = env_path("TOFU_STORAGE_CONNECTION_FILE").or_else(|| {
        let native = data_dir.join(NATIVE_STORAGE_CONNECTION_FILE);
        native.is_file().then_some(native)
    });
    match connection_file {
        Some(connection_file) => Ok(Some(StorageConfig {
            connection_file,
            owner_id: read_owner_id()?,
        })),
        None => Ok(None),
    }
}

fn env_flag_is_on(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "tls" | "https"
        )
    })
}

/// Retained TLS configuration is refused, not ignored: a caller asking for
/// HTTPS must not receive plaintext HTTP from the same port.
fn validate_no_tls() -> Result<(), ConfigError> {
    if env_flag_is_on("TOFU_TLS") {
        return Err(ConfigError::TlsUnsupported(
            "TOFU_TLS requests HTTPS/HTTP2".to_owned(),
        ));
    }
    for name in ["TLS_CERTFILE", "TLS_KEYFILE"] {
        if env_path(name).is_some() {
            return Err(ConfigError::TlsUnsupported(format!(
                "{name} configures a TLS certificate"
            )));
        }
    }
    Ok(())
}

fn read_owner_id() -> Result<u64, ConfigError> {
    parse_owner_id(std::env::var("TOFUDB_OWNER_ID").ok().as_deref())
}

/// Accept only an absent/standalone upstream. A named origin would imply this
/// binary proxies to Python, which it never does.
fn validate_upstream(raw: &str) -> Result<(), ConfigError> {
    let trimmed = raw.trim();
    let standalone = trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("standalone");
    if standalone {
        Ok(())
    } else {
        Err(ConfigError::UpstreamUnsupported(trimmed.to_owned()))
    }
}

fn parse_owner_id(raw: Option<&str>) -> Result<u64, ConfigError> {
    tofu_storage_client::parse_configured_scope_id(raw)
        .ok_or_else(|| ConfigError::InvalidOwnerId(raw.unwrap_or_default().trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_upstream_spellings_are_accepted() {
        for raw in ["", "  ", "none", "standalone", "NONE", "Standalone"] {
            assert!(validate_upstream(raw).is_ok(), "{raw:?} must be accepted");
        }
    }

    #[test]
    fn named_upstream_is_refused_with_the_value() {
        assert_eq!(
            validate_upstream("http://127.0.0.1:15000"),
            Err(ConfigError::UpstreamUnsupported(
                "http://127.0.0.1:15000".to_owned()
            ))
        );
        assert_eq!(
            validate_upstream(" https://app.example.com "),
            Err(ConfigError::UpstreamUnsupported(
                "https://app.example.com".to_owned()
            ))
        );
    }

    #[test]
    fn launcher_port_and_bind_host_map_to_one_listener() {
        assert_eq!(
            parse_listen(None, Some("0.0.0.0"), Some("15000")).unwrap(),
            "0.0.0.0:15000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_listen(None, Some("127.0.0.1"), Some("0")).unwrap_err(),
            ConfigError::InvalidPort("0".into())
        );
        assert_eq!(
            parse_listen(None, Some("127.0.0.1"), Some("not-a-port")).unwrap_err(),
            ConfigError::InvalidPort("not-a-port".into())
        );
        assert_eq!(
            parse_listen(None, None, None).unwrap(),
            format!("{DEFAULT_BIND_HOST}:{DEFAULT_PORT}")
                .parse::<SocketAddr>()
                .unwrap()
        );
        assert_eq!(
            parse_listen(Some("127.0.0.1:0"), None, None).unwrap(),
            "127.0.0.1:0".parse::<SocketAddr>().unwrap()
        );
        assert!(matches!(
            parse_listen(Some("not-an-address"), None, None),
            Err(ConfigError::InvalidListen(_))
        ));
        assert!(matches!(
            parse_listen(None, Some("no-such-host.invalid"), Some("15000")),
            Err(ConfigError::InvalidBindHost(_))
        ));
    }

    #[test]
    fn owner_id_must_be_positive() {
        assert_eq!(
            parse_owner_id(Some("0")),
            Err(ConfigError::InvalidOwnerId("0".to_owned()))
        );
        assert_eq!(
            parse_owner_id(Some("-1")),
            Err(ConfigError::InvalidOwnerId("-1".to_owned()))
        );
        assert_eq!(
            parse_owner_id(Some("x")),
            Err(ConfigError::InvalidOwnerId("x".to_owned()))
        );
        assert_eq!(parse_owner_id(Some("7")), Ok(7));
        assert_eq!(parse_owner_id(None), Ok(1));
        assert_eq!(parse_owner_id(Some("  ")), Ok(1));
    }
}
