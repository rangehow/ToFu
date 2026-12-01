//! Auth mode and open-mode peer policy, ported from `lib/auth_mode.py` and
//! `routes/api_v1/auth.py`.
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

impl AuthMode {
    fn parse(value: &str) -> Option<Self> {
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
        if let Ok(value) = std::env::var("TOFU_AUTH_MODE") {
            if let Some(mode) = Self::parse(&value) {
                return mode;
            }
        }
        if let Some(mode) = read_file_mode() {
            return mode;
        }
        Self::Open
    }

    pub fn requires_credential(self) -> bool {
        matches!(self, Self::Private | Self::MultiUser)
    }
}

fn read_file_mode() -> Option<AuthMode> {
    let path = auth_config_path();
    let text = std::fs::read_to_string(path).ok()?;
    let document: Value = serde_json::from_str(&text).ok()?;
    document
        .get("mode")
        .and_then(Value::as_str)
        .and_then(AuthMode::parse)
}

fn auth_config_path() -> PathBuf {
    let base = std::env::var("TOFU_DATA_DIR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"));
    base.join("config").join("auth.json")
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
    match ip {
        IpAddr::V4(value) => value.is_loopback(),
        IpAddr::V6(value) => {
            value.is_loopback()
                || value
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
    }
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
        assert!(!is_loopback_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))));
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
