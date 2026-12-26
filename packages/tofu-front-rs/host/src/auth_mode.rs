//! Auth mode and open-mode peer policy, ported from `packages/tofu-front-rs/host/src/auth_mode.rs` and
//! `packages/tofu-front-rs/host/src/routes`.
//!
//! The gate must follow the running application's mode, not a host-local
//! default: `open` synthesizes a local-admin principal for loopback peers,
//! `private`/`multi-user` require a credential, and cross-site unsafe requests
//! never receive the open-mode grant.

use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use http::HeaderMap;
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthMode {
    Open,
    Private,
    MultiUser,
}

/// Resolved auth-mode state, matching `packages/tofu-front-rs/host/src/auth_mode.rs`.
#[derive(Clone, Debug, PartialEq)]
pub struct AuthModeState {
    pub mode: AuthMode,
    pub since: f64,
    pub set_by: String,
    pub source: &'static str,
}

impl AuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Private => "private",
            Self::MultiUser => "multi-user",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "open" | "public" | "none" | "off" | "disabled" | "no-auth" | "noauth" => {
                Some(Self::Open)
            }
            "private" | "on" | "enabled" | "token" | "bearer" => Some(Self::Private),
            "multi-user" | "multi" | "multiuser" | "multi_user" => Some(Self::MultiUser),
            _ => None,
        }
    }

    /// `TOFU_AUTH_MODE` wins, then `data/config/auth.json`, then `open`.
    pub fn current() -> Self {
        Self::current_state().mode
    }

    /// Resolve the full auth-mode state (`packages/tofu-front-rs/host/src/auth_mode.rs`).
    ///
    /// Fails closed to [`AuthMode::Private`] whenever `auth.json` exists but is
    /// corrupt, unreadable, oversized, or non-regular (symlink/FIFO/directory).
    /// Defaults to [`AuthMode::Open`] only when `auth.json` is genuinely absent.
    pub fn current_state() -> AuthModeState {
        if let Ok(value) = std::env::var("TOFU_AUTH_MODE") {
            if let Some(mode) = Self::parse(&value) {
                return AuthModeState {
                    mode,
                    since: 0.0,
                    set_by: "env".to_owned(),
                    source: "env",
                };
            }
        }
        match read_file_state_result() {
            AuthFileLoad::Loaded(state) => state,
            AuthFileLoad::Missing => AuthModeState {
                mode: Self::Open,
                since: 0.0,
                set_by: "default".to_owned(),
                source: "default",
            },
            AuthFileLoad::Invalid => AuthModeState {
                mode: Self::Private,
                since: 0.0,
                set_by: "corrupt_auth_config".to_owned(),
                source: "fail_closed",
            },
        }
    }

    pub fn requires_credential(self) -> bool {
        matches!(self, Self::Private | Self::MultiUser)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AuthFileStamp {
    Missing,
    Regular { modified_nanos: u128, len: u64 },
    Invalid,
}

impl AuthFileStamp {
    fn read(path: &Path) -> Self {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() || !ft.is_file() {
                    return Self::Invalid;
                }
                let modified_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                Self::Regular {
                    modified_nanos,
                    len: meta.len(),
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Invalid,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AuthFileLoad {
    Missing,
    Loaded(AuthModeState),
    Invalid,
}

struct CachedAuthFileState {
    path: PathBuf,
    stamp: AuthFileStamp,
    load: AuthFileLoad,
}

fn read_file_state_result() -> AuthFileLoad {
    let path = auth_config_path();
    read_file_state_result_cached(&path)
}

/// Exact-invalidation cached read of `auth.json` keyed by `(path, mtime, len)`,
/// preserving the security boundary between a genuinely absent config file
/// (`Missing` -> default `Open`) and a corrupt/unreadable/non-regular file
/// (`Invalid` -> fail closed to `Private`).
pub(crate) fn read_file_state_result_cached(path: &Path) -> AuthFileLoad {
    static CACHE: OnceLock<Mutex<Option<CachedAuthFileState>>> = OnceLock::new();
    let stamp = AuthFileStamp::read(path);
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.path == path && entry.stamp == stamp {
                return entry.load.clone();
            }
        }
    }
    let load = match stamp {
        AuthFileStamp::Regular { .. } => match read_file_state_from_path(path) {
            Some(state) => AuthFileLoad::Loaded(state),
            None => AuthFileLoad::Invalid,
        },
        AuthFileStamp::Missing => AuthFileLoad::Missing,
        AuthFileStamp::Invalid => AuthFileLoad::Invalid,
    };
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(CachedAuthFileState {
            path: path.to_path_buf(),
            stamp,
            load: load.clone(),
        });
    }
    load
}

/// Exact-invalidation cached read of `auth.json` keyed by `(path, mtime, len)`.
/// Returns `Some(state)` when validly loaded; callers resolving runtime mode
/// must prefer [`read_file_state_result_cached`] so invalid files fail closed.
#[allow(dead_code)]
pub(crate) fn read_file_state_cached(path: &Path) -> Option<AuthModeState> {
    match read_file_state_result_cached(path) {
        AuthFileLoad::Loaded(state) => Some(state),
        AuthFileLoad::Missing | AuthFileLoad::Invalid => None,
    }
}

fn read_file_state_from_path(path: &std::path::Path) -> Option<AuthModeState> {
    let text =
        read_regular_nofollow_to_string_bounded(path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
    let document: Value = serde_json::from_str(&text).ok()?;
    let obj = document.as_object()?;
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .and_then(AuthMode::parse)?;
    let since = match obj.get("since") {
        Some(Value::Number(num)) => num.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let since = if since.is_finite() { since } else { 0.0 };
    let set_by: String = match obj.get("set_by") {
        Some(Value::String(text)) => text.chars().take(80).collect(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().chars().take(80).collect(),
    };
    Some(AuthModeState {
        mode,
        since,
        set_by,
        source: "file",
    })
}

fn dir_is_populated(path: &std::path::Path) -> bool {
    std::fs::read_dir(path)
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some()
}

/// Mirror `runtime_path_policy:resolve_runtime_base` + `packages/tofu-runtime/src`.
/// The one runtime data root: `TOFU_DATA_DIR`, then the populated in-tree
/// `data/`, then the platform per-user root (`%LOCALAPPDATA%\Tofu\data` on
/// Windows, `$XDG_DATA_HOME/Tofu/data` on Unix). Shared with the composition
/// binary so the instance lock, auth-mode document and storage connection agree.
pub fn data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_DATA_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = tofu_bytes_util::path_norm::normalize_path(PathBuf::from(trimmed));
            return if path.file_name().is_some_and(|name| name == "data") {
                path
            } else {
                path.join("data")
            };
        }
    }
    let layout = std::env::var("TOFU_DATA_LAYOUT")
        .unwrap_or_else(|_| "auto".to_owned())
        .trim()
        .to_ascii_lowercase();
    let intree = PathBuf::from("data");
    if layout == "intree" || (layout != "xdg" && dir_is_populated(&intree)) {
        return intree;
    }
    per_user_data_dir_for(cfg!(windows))
}

fn per_user_data_dir_for(is_windows: bool) -> PathBuf {
    if is_windows {
        let base = std::env::var("LOCALAPPDATA")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("USERPROFILE")
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join("AppData").join("Local"))
            })
            .unwrap_or_else(|| std::env::temp_dir().join("TofuLocalAppData"));
        return tofu_bytes_util::path_norm::normalize_path(base)
            .join("Tofu")
            .join("data");
    }
    let xdg_base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
            PathBuf::from(home).join(".local").join("share")
        });
    xdg_base.join("Tofu").join("data")
}

/// Mirror `packages/tofu-core-utils/src`.
pub(crate) fn config_dir() -> PathBuf {
    data_dir().join("config")
}

/// Mirror `runtime_path_policy:resolve_runtime_base` + `packages/tofu-core-utils/src`.
pub(crate) fn auth_config_path() -> PathBuf {
    config_dir().join("auth.json")
}

pub fn open_mode_allows_remote() -> bool {
    tofu_bytes_util::env_truthy("TOFU_OPEN_MODE_ALLOW_REMOTE")
}

pub fn address_is_loopback(peer: SocketAddr) -> bool {
    is_loopback_ip(peer.ip())
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    tofu_contracts::net::is_loopback_or_mapped(ip)
}

const SAFE_METHODS: [&str; 3] = ["GET", "HEAD", "OPTIONS"];

/// Whether a browser reports another site as the initiator.
///
/// Fetch Metadata wins when present; otherwise `Origin` is compared with the
/// request Host. Headless clients send neither and are not cross-site.
pub fn browser_request_is_cross_site(headers: &HeaderMap, host: &str) -> bool {
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let site = site.to_ascii_lowercase();
        return site != "same-origin" && site != "none";
    }
    let Some(origin) = headers
        .get(http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let Ok(uri) = origin.parse::<http::Uri>() else {
        return true;
    };
    let origin_host = uri
        .authority()
        .map(|authority| authority.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    origin_host != host.trim().to_ascii_lowercase()
}

pub fn is_safe_method(method: &str) -> bool {
    SAFE_METHODS
        .iter()
        .any(|safe| method.eq_ignore_ascii_case(safe))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn mode_aliases_and_loopback_match_python() {
        assert_eq!(AuthMode::parse("public"), Some(AuthMode::Open));
        assert_eq!(AuthMode::parse("bearer"), Some(AuthMode::Private));
        assert_eq!(AuthMode::parse("multi_user"), Some(AuthMode::MultiUser));
        assert_eq!(AuthMode::parse("unknown"), None);
        assert!(is_loopback_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_loopback_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_loopback_ip("::ffff:127.255.255.254".parse().unwrap()));
        assert!(!is_loopback_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))));
        assert!(!is_loopback_ip("::ffff:1.1.1.1".parse().unwrap()));
        assert!(!is_loopback_ip("::ffff:10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn cross_site_fetch_metadata_wins_then_origin() {
        let mut headers = HeaderMap::new();
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(browser_request_is_cross_site(&headers, "example.test"));
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(!browser_request_is_cross_site(&headers, "example.test"));
        headers.remove("sec-fetch-site");
        headers.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("http://evil.test"),
        );
        assert!(browser_request_is_cross_site(&headers, "example.test"));
        headers.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("http://example.test"),
        );
        assert!(!browser_request_is_cross_site(&headers, "example.test"));
    }

    #[test]
    fn read_file_state_rejects_symlink_and_oversized_and_preserves_normal() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            read_file_state_from_path(&tmp.path().join("missing.json")),
            None
        );

        let normal = tmp.path().join("auth.json");
        std::fs::write(
            &normal,
            r#"{"mode":"private","since":42.5,"set_by":"owner"}"#,
        )
        .unwrap();
        let loaded = read_file_state_from_path(&normal).expect("regular auth.json loads");
        assert_eq!(loaded.mode, AuthMode::Private);
        assert_eq!(loaded.source, "file");
        assert_eq!(loaded.set_by, "owner");

        let oversized = tmp.path().join("oversized.json");
        let prefix = r#"{"mode":"private","pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&oversized, format!("{prefix}{pad}{suffix}")).unwrap();
        assert_eq!(
            read_file_state_from_path(&oversized),
            None,
            "oversized auth.json must be rejected"
        );

        #[cfg(unix)]
        {
            let link = tmp.path().join("auth-link.json");
            std::os::unix::fs::symlink(&normal, &link).unwrap();
            assert_eq!(
                read_file_state_from_path(&link),
                None,
                "symlinked auth.json must be rejected"
            );
        }
    }

    #[test]
    fn windows_per_user_data_dir_resolves_to_tofu_data_leaf() {
        let dir = per_user_data_dir_for(true);
        assert_eq!(dir.file_name().and_then(|v| v.to_str()), Some("data"));
        assert_eq!(
            dir.parent()
                .and_then(|p| p.file_name())
                .and_then(|v| v.to_str()),
            Some("Tofu")
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_file_state_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("auth.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let fifo_bg = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_file_state_from_path(&fifo_bg).is_none());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(is_none) => assert!(is_none, "FIFO auth.json must be rejected"),
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("read_file_state_from_path blocked on FIFO");
            }
        }
    }

    #[test]
    fn cached_file_load_distinguishes_missing_from_invalid_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing.json");
        assert_eq!(
            read_file_state_result_cached(&missing),
            AuthFileLoad::Missing
        );

        let corrupt = tmp.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not valid json").unwrap();
        assert_eq!(
            read_file_state_result_cached(&corrupt),
            AuthFileLoad::Invalid
        );

        let unknown_mode = tmp.path().join("unknown_mode.json");
        std::fs::write(&unknown_mode, r#"{"mode":"bogus"}"#).unwrap();
        assert_eq!(
            read_file_state_result_cached(&unknown_mode),
            AuthFileLoad::Invalid
        );

        let dir_path = tmp.path().join("auth_dir");
        std::fs::create_dir(&dir_path).unwrap();
        assert_eq!(
            read_file_state_result_cached(&dir_path),
            AuthFileLoad::Invalid
        );

        let valid = tmp.path().join("valid.json");
        std::fs::write(&valid, r#"{"mode":"private","since":1.0,"set_by":"cli"}"#).unwrap();
        assert!(matches!(
            read_file_state_result_cached(&valid),
            AuthFileLoad::Loaded(state) if state.mode == AuthMode::Private
        ));

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert_eq!(read_file_state_result_cached(&link), AuthFileLoad::Invalid);
        }
    }
}
