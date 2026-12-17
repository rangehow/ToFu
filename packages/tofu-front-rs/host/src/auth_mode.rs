//! Auth mode and open-mode peer policy, ported from `packages/tofu-front-rs/host/src/auth_mode.rs` and
//! `packages/tofu-front-rs/host/src/routes`.
//!
//! The gate must follow the running application's mode, not a host-local
//! default: `open` synthesizes a local-admin principal for loopback peers,
//! `private`/`multi-user` require a credential, and cross-site unsafe requests
//! never receive the open-mode grant.

use http::HeaderMap;
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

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
        if let Some(state) = read_file_state() {
            return state;
        }
        AuthModeState {
            mode: Self::Open,
            since: 0.0,
            set_by: "default".to_owned(),
            source: "default",
        }
    }

    pub fn requires_credential(self) -> bool {
        matches!(self, Self::Private | Self::MultiUser)
    }
}

fn read_file_state() -> Option<AuthModeState> {
    let path = auth_config_path();
    let text = std::fs::read_to_string(path).ok()?;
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
/// `data/`, then the XDG per-user root. Shared with the composition binary so
/// the instance lock, auth-mode document and storage connection agree.
pub fn data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_DATA_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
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
    std::env::var("TOFU_OPEN_MODE_ALLOW_REMOTE")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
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
}
