//! Pure domain models, URL/config validation, and secret scrubbing for Public
//! Remote Access & Mobile Connect (Cloudflare Quick/Named Tunnel, Tailscale,
//! FRP, or custom reverse-proxy public URL).
//!
//! Zero I/O: the host supervisor spawns/stops tunnel processes and persists
//! Fernet-sealed tokens using this crate's validated types.

use serde::{Deserialize, Serialize};
use url::Url;

pub const CONFIG_NAMESPACE: &str = "resource_fabric.remote_access.config.v1";
pub const SECRET_PURPOSE: &str = "remote_access.tunnel_secret";
pub const MOBILE_TOKEN_PREFIX: &str = "Mobile / Remote Access";
pub const ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED: &str = "quick_tunnel_rate_limited";
pub const QUICK_TUNNEL_RATE_LIMITED_DETAIL: &str =
    "Cloudflare Quick Tunnel (trycloudflare.com) temporarily rate-limited this egress IP (HTTP 429).";
pub const QUICK_TUNNEL_RATE_LIMITED_DIRECT_TIMEOUT_DETAIL: &str =
    "Cloudflare Quick Tunnel hit HTTP 429 via the outbound proxy, and the direct fallback timed out without connecting. Switch to a Cloudflare Named Tunnel or Tailscale.";
pub const ERROR_CODE_TAILSCALE_SERVE_NOT_ENABLED: &str = "tailscale_serve_not_enabled";
pub const ERROR_CODE_TAILSCALE_SERVE_FAILED: &str = "tailscale_serve_failed";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelProvider {
    #[default]
    CloudflareQuick,
    CloudflareNamed,
    Tailscale,
    Frp,
    CustomUrl,
}

impl TunnelProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CloudflareQuick => "cloudflare_quick",
            Self::CloudflareNamed => "cloudflare_named",
            Self::Tailscale => "tailscale",
            Self::Frp => "frp",
            Self::CustomUrl => "custom_url",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cloudflare_quick" | "cloudflare" | "trycloudflare" | "quick" => {
                Some(Self::CloudflareQuick)
            }
            "cloudflare_named" | "named" => Some(Self::CloudflareNamed),
            "tailscale" | "ts" => Some(Self::Tailscale),
            "frp" | "frpc" => Some(Self::Frp),
            "custom_url" | "custom" | "manual" => Some(Self::CustomUrl),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudflareProtocol {
    /// HTTP/2 over TCP 443: most reliable behind campus/corporate NATs that drop UDP QUIC.
    #[default]
    Http2,
    Auto,
    Quic,
}

impl CloudflareProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http2 => "http2",
            Self::Auto => "auto",
            Self::Quic => "quic",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "http2" | "h2" => Some(Self::Http2),
            "auto" => Some(Self::Auto),
            "quic" => Some(Self::Quic),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAccessBinary {
    Cloudflared,
    Tailscale,
    Frpc,
}

impl RemoteAccessBinary {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloudflared => "cloudflared",
            Self::Tailscale => "tailscale",
            Self::Frpc => "frpc",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cloudflared" | "cloudflare" => Some(Self::Cloudflared),
            "tailscale" | "tailscaled" | "ts" => Some(Self::Tailscale),
            "frpc" | "frp" => Some(Self::Frpc),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelState {
    #[default]
    Stopped,
    Starting,
    NeedsAuth,
    Running,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAccessConfig {
    #[serde(default)]
    pub provider: TunnelProvider,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub cloudflare_protocol: CloudflareProtocol,
    /// When true, Cloudflare Quick Tunnel bypasses saved/inherited outbound
    /// proxy environment variables and connects directly to Cloudflare.
    #[serde(default)]
    pub direct_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_cloudflare_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_server_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_server_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_remote_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_custom_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_frp_token: Option<String>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl RemoteAccessConfig {
    /// Project a secret-free view for HTTP responses.
    pub fn to_public_view(&self) -> RemoteAccessConfigView {
        RemoteAccessConfigView {
            provider: self.provider,
            auto_start: self.auto_start,
            cloudflare_protocol: self.cloudflare_protocol,
            direct_mode: self.direct_mode,
            custom_public_url: self.custom_public_url.clone(),
            has_cloudflare_token: self
                .sealed_cloudflare_token
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            frp_server_addr: self.frp_server_addr.clone(),
            frp_server_port: self.frp_server_port,
            frp_remote_port: self.frp_remote_port,
            frp_custom_domain: self.frp_custom_domain.clone(),
            has_frp_token: self
                .sealed_frp_token
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            updated_at_ms: self.updated_at_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAccessConfigView {
    pub provider: TunnelProvider,
    pub auto_start: bool,
    pub cloudflare_protocol: CloudflareProtocol,
    #[serde(default)]
    pub direct_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_public_url: Option<String>,
    pub has_cloudflare_token: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_server_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_server_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_remote_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frp_custom_domain: Option<String>,
    pub has_frp_token: bool,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryStatus {
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub auto_install_supported: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailscaleProbe {
    pub installed: bool,
    #[serde(default)]
    pub daemon_installed: bool,
    pub running: bool,
    #[serde(default)]
    pub managed_userspace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRuntimeSnapshot {
    pub state: TunnelState,
    pub provider: TunnelProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_qr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve_enable_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_logs: Vec<String>,
}

/// Validate a user-supplied public origin URL (`https://...`, or `http://` for
/// Tailscale/LAN/custom-port FRP links; zero credentials, query, or fragment).
pub fn normalize_public_url(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return Err("Public URL must be between 1 and 1024 characters.");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Public URL must not contain whitespace or control characters.");
    }
    let parsed = Url::parse(trimmed).map_err(|_| "Public URL must be a valid http(s) URL.")?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err("Public URL scheme must be https:// or http://.");
    }
    if parsed.host_str().is_none() {
        return Err("Public URL must include a hostname.");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Public URL must not embed credentials.");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Public URL must not contain query parameters or fragments.");
    }
    let mut normalized = parsed.to_string();
    while normalized.ends_with('/') {
        normalized.pop();
    }
    Ok(normalized)
}

/// Extract the lowercase hostname (without port) from a URL.
pub fn extract_host(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    parsed
        .host_str()
        .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
}

/// Extract a live `https://<slug>.trycloudflare.com` URL from a `cloudflared` stderr line.
pub fn extract_trycloudflare_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let tail = &line[start..];
    let candidate: String = tail
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '|' && *c != '"' && *c != '\'' && *c != ')')
        .collect();
    let parsed = Url::parse(&candidate).ok()?;
    if parsed.scheme() != "https" || parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !host.ends_with(".trycloudflare.com") {
        return None;
    }
    let prefix = host.strip_suffix(".trycloudflare.com")?;
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    Some(format!("https://{host}"))
}

/// Extract a Tailscale interactive login URL (`https://login.tailscale.com/...`)
/// from `tailscale up` output or status JSON.
pub fn extract_tailscale_auth_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let tail = &line[start..];
    let candidate: String = tail
        .chars()
        .take_while(|c| {
            !c.is_whitespace() && !matches!(*c, '"' | '\'' | ')' | ']' | '>' | ',' | ';')
        })
        .collect();
    let parsed = Url::parse(&candidate).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "login.tailscale.com" && !host.ends_with(".tailscale.com") {
        return None;
    }
    if parsed.path().len() <= 1 {
        return None;
    }
    Some(candidate)
}

/// Extract a Tailscale Serve activation URL (`https://login.tailscale.com/f/serve...`)
/// from `tailscale serve` stdout/stderr when Serve is not enabled on the tailnet.
pub fn extract_tailscale_serve_enable_url(text: &str) -> Option<String> {
    for (start, _) in text.match_indices("https://") {
        let tail = &text[start..];
        let raw_candidate: String = tail
            .chars()
            .take_while(|c| {
                !c.is_whitespace() && !matches!(*c, '"' | '\'' | ')' | ']' | '>' | ',' | ';')
            })
            .collect();
        let candidate = raw_candidate.trim_end_matches('.');
        let Ok(parsed) = Url::parse(candidate) else {
            continue;
        };
        if parsed.scheme() != "https"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            continue;
        }
        let Some(host) = parsed.host_str() else {
            continue;
        };
        if !host.eq_ignore_ascii_case("login.tailscale.com") {
            continue;
        }
        let path = parsed.path();
        if path == "/f/serve" || path.starts_with("/f/serve/") {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// Official Tailscale static tarball architecture key under
/// `https://pkgs.tailscale.com/stable/?mode=json` (`Tarballs.<arch>`).
pub fn tailscale_static_arch(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("amd64"),
        ("linux", "aarch64") => Some("arm64"),
        ("linux", "arm") => Some("arm"),
        ("linux", "x86") => Some("386"),
        _ => None,
    }
}

/// Official `fatedier/frp` GitHub Release tarball filename suffix for the host
/// OS/architecture.
pub fn frpc_release_asset_suffix(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("_linux_amd64.tar.gz"),
        ("linux", "aarch64") => Some("_linux_arm64.tar.gz"),
        ("macos", "x86_64") => Some("_darwin_amd64.tar.gz"),
        ("macos", "aarch64") => Some("_darwin_arm64.tar.gz"),
        _ => None,
    }
}

/// Official Tailscale mobile client download URLs for phone QR scanning.
pub const TAILSCALE_DOWNLOAD_UNIVERSAL_URL: &str = "https://tailscale.com/download";
pub const TAILSCALE_DOWNLOAD_IOS_URL: &str = "https://apps.apple.com/app/tailscale/id1475387142";
pub const TAILSCALE_DOWNLOAD_ANDROID_URL: &str =
    "https://play.google.com/store/apps/details?id=com.tailscale.ipn";

/// Validate an FRP hostname/IP string cleanly against control chars and TOML quotes.
pub fn validate_hostname(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err("Host address must be 1..=253 characters.");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return Err("Host address contains invalid characters.");
    }
    Ok(trimmed.to_owned())
}

/// Render a strict `frpc.toml` configuration for forwarding the local Tofu HTTP port.
pub fn build_frpc_toml(
    local_port: u16,
    server_addr: &str,
    server_port: u16,
    auth_token: Option<&str>,
    custom_domain: Option<&str>,
    remote_port: Option<u16>,
    proxy_name: &str,
) -> Result<String, &'static str> {
    let server = validate_hostname(server_addr)?;
    if server_port == 0 {
        return Err("FRP server port must be positive.");
    }
    let safe_name: String = proxy_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    let safe_name = if safe_name.is_empty() {
        "tofu-web".to_owned()
    } else {
        safe_name
    };
    let mut out = format!("serverAddr = \"{server}\"\nserverPort = {server_port}\n",);
    if let Some(tok) = auth_token.map(str::trim).filter(|s| !s.is_empty()) {
        if tok.chars().any(|c| c.is_control() || c == '"' || c == '\\') {
            return Err("FRP token contains unsupported control or quote characters.");
        }
        out.push_str(&format!(
            "auth.method = \"token\"\nauth.token = \"{tok}\"\n"
        ));
    }
    out.push_str("\n[[proxies]]\n");
    out.push_str(&format!("name = \"{safe_name}\"\n"));
    out.push_str("localIP = \"127.0.0.1\"\n");
    out.push_str(&format!("localPort = {local_port}\n"));
    if let Some(domain) = custom_domain.map(str::trim).filter(|s| !s.is_empty()) {
        let valid_domain = validate_hostname(domain)?;
        out.push_str("type = \"http\"\n");
        out.push_str(&format!("customDomains = [\"{valid_domain}\"]\n"));
    } else if let Some(rport) = remote_port.filter(|p| *p > 0) {
        out.push_str("type = \"tcp\"\n");
        out.push_str(&format!("remotePort = {rport}\n"));
    } else {
        return Err("FRP requires either a custom domain or a remote port.");
    }
    Ok(out)
}

/// Official Cloudflare `cloudflared` release binary URL for the host OS/architecture.
/// Returns `(download_url, is_tgz_archive)`.
pub fn cloudflared_release_download(os: &str, arch: &str) -> Option<(&'static str, bool)> {
    match (os, arch) {
        (
            "linux",
            "x86_64",
        ) => Some((
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64",
            false,
        )),
        (
            "linux",
            "aarch64",
        ) => Some((
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64",
            false,
        )),
        (
            "macos",
            "x86_64",
        ) => Some((
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-amd64.tgz",
            true,
        )),
        (
            "macos",
            "aarch64",
        ) => Some((
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-arm64.tgz",
            true,
        )),
        _ => None,
    }
}

/// Detect Cloudflare Quick Tunnel (`api.trycloudflare.com`) HTTP 429 /
/// rate-limit errors in `cloudflared` output lines.
pub fn is_quick_tunnel_rate_limited(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let has_429_or_limit = lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("rate-limit");
    if !has_429_or_limit {
        return false;
    }
    lower.contains("quick tunnel")
        || lower.contains("trycloudflare")
        || lower.contains("status 429")
        || lower.contains("status code 429")
        || lower.contains("http 429")
        || lower.contains("429 too many requests")
}

/// Inspect diagnostic logs for a known structured tunnel error code and clean
/// human-readable summary.
pub fn classify_tunnel_logs<'a, I>(
    provider: TunnelProvider,
    logs: I,
) -> Option<(&'static str, &'static str)>
where
    I: IntoIterator<Item = &'a str>,
{
    if provider == TunnelProvider::CloudflareQuick {
        for line in logs {
            if is_quick_tunnel_rate_limited(line) {
                return Some((
                    ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED,
                    QUICK_TUNNEL_RATE_LIMITED_DETAIL,
                ));
            }
        }
    }
    None
}

/// Scrub accidental tokens/bearer strings from child tunnel logs before storing in memory.
pub fn scrub_log_line(raw: &str) -> String {
    let trimmed = raw.trim();
    let clipped: String = trimmed.chars().take(280).collect();
    if clipped.to_ascii_lowercase().contains("token=")
        || clipped.contains("eyJhIjoi")
        || clipped.contains("tofu_admin_")
        || clipped.contains("tofu_live_")
    {
        "[redacted sensitive tunnel log line]".to_owned()
    } else {
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_trycloudflare_url_from_cloudflared_banner() {
        let line = "2026-12-09T03:00:00Z INF |  https://gentle-river-42ab.trycloudflare.com  |";
        assert_eq!(
            extract_trycloudflare_url(line).as_deref(),
            Some("https://gentle-river-42ab.trycloudflare.com")
        );
        assert_eq!(extract_trycloudflare_url("https://evil.example.com"), None);
        assert_eq!(
            extract_trycloudflare_url("https://bad_host.trycloudflare.com"),
            None
        );
    }

    #[test]
    fn normalizes_public_url_and_rejects_credentials() {
        assert_eq!(
            normalize_public_url("https://tofu.example.com/").unwrap(),
            "https://tofu.example.com"
        );
        assert!(normalize_public_url("https://user:pass@tofu.example.com").is_err());
        assert!(normalize_public_url("https://tofu.example.com/?token=abc").is_err());
        assert!(normalize_public_url("ftp://tofu.example.com").is_err());
    }

    #[test]
    fn builds_safe_frpc_toml() {
        let toml = build_frpc_toml(
            15000,
            "vps.example.com",
            7000,
            Some("secret-tok"),
            Some("tofu.example.com"),
            None,
            "tofu-home",
        )
        .unwrap();
        assert!(toml.contains("serverAddr = \"vps.example.com\""));
        assert!(toml.contains("localPort = 15000"));
        assert!(toml.contains("customDomains = [\"tofu.example.com\"]"));
        assert!(build_frpc_toml(15000, "bad\nhost", 7000, None, Some("a.com"), None, "x").is_err());
        assert!(build_frpc_toml(15000, "vps.example.com", 7000, None, None, None, "x").is_err());
    }

    #[test]
    fn scrubs_sensitive_log_lines() {
        assert_eq!(
            scrub_log_line("using token=abc123"),
            "[redacted sensitive tunnel log line]"
        );
        assert_eq!(
            scrub_log_line("INF Registered tunnel connection connIndex=0"),
            "INF Registered tunnel connection connIndex=0"
        );
    }

    #[test]
    fn detects_quick_tunnel_429_and_classifies_logs() {
        assert!(is_quick_tunnel_rate_limited(
            "quick tunnel provisioning failed with status 429"
        ));
        assert!(is_quick_tunnel_rate_limited(
            "2026-12-16T14:26:09Z ERR failed to request quick Tunnel: 429 Too Many Requests"
        ));
        assert!(is_quick_tunnel_rate_limited(
            "api.trycloudflare.com returned status code 429"
        ));
        assert!(!is_quick_tunnel_rate_limited(
            "2026-12-16T14:26:09Z INF Requesting new quick Tunnel on trycloudflare.com..."
        ));
        assert!(!is_quick_tunnel_rate_limited(
            "INF Registered tunnel connection connIndex=0"
        ));

        let logs = [
            "2026-12-16T14:26:09Z INF Requesting new quick Tunnel on trycloudflare.com...",
            "quick tunnel provisioning failed with status 429",
        ];
        let classified = classify_tunnel_logs(TunnelProvider::CloudflareQuick, logs);
        assert_eq!(
            classified,
            Some((
                ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED,
                QUICK_TUNNEL_RATE_LIMITED_DETAIL
            ))
        );
        assert_eq!(
            classify_tunnel_logs(TunnelProvider::CloudflareNamed, logs),
            None
        );

        // Legacy persisted config without `direct_mode` defaults to false.
        let legacy: RemoteAccessConfig =
            serde_json::from_str(r#"{"provider":"cloudflare_quick"}"#).unwrap();
        assert!(!legacy.direct_mode);
        assert!(!legacy.to_public_view().direct_mode);
    }

    #[test]
    fn extracts_tailscale_auth_url_and_maps_release_targets() {
        let line = "To authenticate, visit:\n\thttps://login.tailscale.com/a/12345abcdef6789";
        assert_eq!(
            extract_tailscale_auth_url(line).as_deref(),
            Some("https://login.tailscale.com/a/12345abcdef6789")
        );
        assert_eq!(
            extract_tailscale_auth_url("https://evil.example.com/a/12345"),
            None
        );
        assert_eq!(
            extract_tailscale_auth_url("https://login.tailscale.com/"),
            None
        );

        assert_eq!(tailscale_static_arch("linux", "x86_64"), Some("amd64"));
        assert_eq!(tailscale_static_arch("linux", "aarch64"), Some("arm64"));
        assert_eq!(tailscale_static_arch("windows", "x86_64"), None);

        assert_eq!(
            frpc_release_asset_suffix("linux", "x86_64"),
            Some("_linux_amd64.tar.gz")
        );
        assert_eq!(
            frpc_release_asset_suffix("macos", "aarch64"),
            Some("_darwin_arm64.tar.gz")
        );
        assert_eq!(
            RemoteAccessBinary::parse("tailscale"),
            Some(RemoteAccessBinary::Tailscale)
        );
        assert_eq!(
            RemoteAccessBinary::parse("frpc"),
            Some(RemoteAccessBinary::Frpc)
        );
        assert_eq!(
            RemoteAccessBinary::parse("cloudflared"),
            Some(RemoteAccessBinary::Cloudflared)
        );
    }

    #[test]
    fn extracts_tailscale_serve_enable_url_and_keeps_snapshot_json_compatible() {
        let output = "See https://tailscale.com/kb/1312/serve first.\nServe is not enabled on your tailnet.\nTo enable, visit:\n\n\thttps://login.tailscale.com/f/serve?node=n12345CNTRL.\n";
        assert_eq!(
            extract_tailscale_serve_enable_url(output).as_deref(),
            Some("https://login.tailscale.com/f/serve?node=n12345CNTRL")
        );
        assert_eq!(
            extract_tailscale_serve_enable_url("https://login.tailscale.com/f/serve/n99"),
            Some("https://login.tailscale.com/f/serve/n99".to_owned())
        );
        assert_eq!(
            extract_tailscale_serve_enable_url("https://login.tailscale.com/a/not-serve"),
            None
        );
        assert_eq!(
            extract_tailscale_serve_enable_url("https://evil.example.com/f/serve?node=n1"),
            None
        );
        assert_eq!(
            extract_tailscale_serve_enable_url("https://user:pass@login.tailscale.com/f/serve"),
            None
        );

        let legacy: TunnelRuntimeSnapshot =
            serde_json::from_str(r#"{"state":"stopped","provider":"tailscale"}"#).unwrap();
        assert_eq!(legacy.serve_enable_url, None);
        let serialized = serde_json::to_string(&legacy).unwrap();
        assert!(!serialized.contains("serve_enable_url"));
    }
}
