//! Explicit composition configuration.
//!
//! Every value is read from a named environment variable the retained
//! application already publishes, or supplied by the binary's explicit CLI
//! flag. There is intentionally no "proxy to Python" switch: a named upstream
//! is a configuration error because this binary never proxies. Likewise a push
//! socket secret is refused: the WS `/api/push` door requires the Python
//! publish bridge, which this composition does not own.

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::logging::LogLevel;

/// Default front-door listener, matching `tofu-front-host`.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:15010";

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
    /// `TOFU_FRONT_UPSTREAM` carried a URL this server must not imply it uses.
    PushSocketRequiresBridge,
    /// `TOFUDB_OWNER_ID` is not a positive integer.
    InvalidOwnerId(String),
    /// `--log-level` is not a supported level.
    InvalidLogLevel(String),
    /// The command line carried an unknown argument.
    UnknownArgument(String),
    /// `--listen`/`--log-level` had no value.
    MissingValue(String),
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
            Self::PushSocketRequiresBridge => write!(
                formatter,
                "TOFU_PUSH_SECRET is set, but the WS /api/push socket door requires the Python \
                 publish bridge, which this Rust-only composition does not own; unset the secret \
                 until a native push publisher exists"
            ),
            Self::InvalidOwnerId(value) => {
                write!(
                    formatter,
                    "TOFUDB_OWNER_ID must be a positive integer: {value}"
                )
            }
            Self::InvalidLogLevel(value) => write!(
                formatter,
                "log level must be one of debug|info|warn|error: {value}"
            ),
            Self::UnknownArgument(value) => write!(formatter, "unknown argument: {value}"),
            Self::MissingValue(flag) => write!(formatter, "{flag} requires a value"),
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
    /// Storage authority. `None` keeps health/static and fail-closed data routes.
    pub storage: Option<StorageConfig>,
    /// Inert in this binary (no proxy), retained so a migrated environment does
    /// not need to unset an existing front-door secret.
    pub proxy_secret: Option<String>,
    /// Logging verbosity. Operational only; it never gates product behavior.
    pub log_level: LogLevel,
}

impl ServerConfig {
    /// Read the composition contract from the environment.
    ///
    /// Existing variables (shared with the retained application/front door):
    /// `TOFU_FRONT_LISTEN`, `TOFU_FRONT_UPSTREAM`, `TOFU_FRONT_STATIC`,
    /// `TOFU_FRONT_INDEX`, `TOFU_STORAGE_CONNECTION_FILE`, `TOFUDB_OWNER_ID`,
    /// `TOFU_PUSH_SECRET`, `TOFU_FRONT_PROXY_SECRET`.
    pub fn from_env() -> Result<Self, ConfigError> {
        if let Ok(raw) = std::env::var("TOFU_FRONT_UPSTREAM") {
            validate_upstream(&raw)?;
        }
        if std::env::var("TOFU_PUSH_SECRET")
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(ConfigError::PushSocketRequiresBridge);
        }
        let listen =
            std::env::var("TOFU_FRONT_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.to_owned());
        let listen = listen
            .trim()
            .parse()
            .map_err(|_| ConfigError::InvalidListen(listen))?;
        let static_root = std::env::var("TOFU_FRONT_STATIC")
            .unwrap_or_else(|_| "static".to_owned())
            .into();
        let index_file = std::env::var("TOFU_FRONT_INDEX")
            .unwrap_or_else(|_| "index.html".to_owned())
            .into();
        let storage = match std::env::var("TOFU_STORAGE_CONNECTION_FILE")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            Some(connection_file) => {
                let owner_id = read_owner_id()?;
                Some(StorageConfig {
                    connection_file: connection_file.into(),
                    owner_id,
                })
            }
            None => None,
        };
        let proxy_secret = std::env::var("TOFU_FRONT_PROXY_SECRET")
            .ok()
            .filter(|value| !value.trim().is_empty());
        Ok(Self {
            listen,
            static_root,
            index_file,
            storage,
            proxy_secret,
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

    /// The fixed placeholder upstream the front host requires. It is never
    /// dialed because the host runs with `standalone` mode, where every
    /// unclaimed path returns `404` before `proxy()`.
    pub(crate) fn placeholder_upstream(&self) -> http::Uri {
        "http://127.0.0.1:1"
            .parse()
            .expect("static placeholder URI is valid")
    }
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
    let value = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("1");
    let parsed: u64 = value
        .parse()
        .map_err(|_| ConfigError::InvalidOwnerId(value.to_owned()))?;
    if parsed == 0 {
        return Err(ConfigError::InvalidOwnerId(value.to_owned()));
    }
    Ok(parsed)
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
