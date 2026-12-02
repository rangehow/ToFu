//! URL normalization, endpoint parsing, and local-endpoint classification.
//!
//! Classification mirrors CPython 3.12 `ipaddress.is_private/is_loopback/
//! is_link_local` plus the operator `TOFU_LOCAL_CIDRS` escape hatch.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const CHAT_SUFFIXES: [&str; 5] = [
    "/responses",
    "/messages",
    "/chat/completions",
    "/completions",
    "/embeddings",
];

const V4_PRIVATE: [(u32, u8); 14] = [
    (0x00000000, 8),
    (0x0a000000, 8),
    (0x7f000000, 8),
    (0xa9fe0000, 16),
    (0xac100000, 12),
    (0xc0000000, 29),
    (0xc00000aa, 31),
    (0xc0000200, 24),
    (0xc0a80000, 16),
    (0xc6120000, 15),
    (0xc6336400, 24),
    (0xcb007100, 24),
    (0xf0000000, 4),
    (0xffffffff, 32),
];

const V6_PRIVATE: [(u128, u8); 10] = [
    (0x00000000000000000000000000000001, 128),
    (0x00000000000000000000000000000000, 128),
    (0x00000000000000000000ffff00000000, 96),
    (0x01000000000000000000000000000000, 64),
    (0x20010000000000000000000000000000, 23),
    (0x20010002000000000000000000000000, 48),
    (0x20010db8000000000000000000000000, 32),
    (0x20010010000000000000000000000000, 28),
    (0xfc000000000000000000000000000000, 7),
    (0xfe800000000000000000000000000000, 10),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cidr {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

fn mask_v4(addr: u32, prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        addr & (!0u32 << (32 - u32::from(prefix)))
    }
}

fn mask_v6(addr: u128, prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        addr & (!0u128 << (128 - u32::from(prefix)))
    }
}

/// Parse one `ip_network(value, strict=False)` entry.
pub fn parse_cidr(value: &str) -> Option<Cidr> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (host, prefix) = match trimmed.split_once('/') {
        Some((host, prefix)) => (host, Some(prefix)),
        None => (trimmed, None),
    };
    let addr: IpAddr = host.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    let prefix = match prefix {
        Some(prefix) => prefix.parse::<u8>().ok()?,
        None => max,
    };
    if prefix > max {
        return None;
    }
    let addr = match addr {
        IpAddr::V4(addr) => IpAddr::V4(Ipv4Addr::from(mask_v4(u32::from(addr), prefix))),
        IpAddr::V6(addr) => IpAddr::V6(Ipv6Addr::from(mask_v6(u128::from(addr), prefix))),
    };
    Some(Cidr { addr, prefix })
}

/// Parse comma-separated `TOFU_LOCAL_CIDRS`, returning `(valid_cidrs, invalid_tokens)`.
pub fn parse_cidrs_csv(raw: &str) -> (Vec<Cidr>, Vec<String>) {
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for tok in raw.split(',') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        match parse_cidr(tok) {
            Some(c) => valid.push(c),
            None => invalid.push(tok.to_owned()),
        }
    }
    (valid, invalid)
}

pub fn parse_cidr_slice(values: &[String]) -> Vec<Cidr> {
    values.iter().filter_map(|v| parse_cidr(v)).collect()
}

pub fn cidr_contains(cidr: Cidr, addr: IpAddr) -> bool {
    match (cidr.addr, addr) {
        (IpAddr::V4(net), IpAddr::V4(addr)) => {
            mask_v4(u32::from(addr), cidr.prefix) == u32::from(net)
        }
        (IpAddr::V6(net), IpAddr::V6(addr)) => {
            mask_v6(u128::from(addr), cidr.prefix) == u128::from(net)
        }
        _ => false,
    }
}

pub fn is_private(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => {
            let value = u32::from(addr);
            V4_PRIVATE
                .iter()
                .any(|(net, prefix)| mask_v4(value, *prefix) == *net)
        }
        IpAddr::V6(addr) => {
            // CPython classifies an IPv4-mapped address by its IPv4 identity,
            // not by the enclosing `::ffff:0:0/96` private range.
            if let Some(mapped) = addr.to_ipv4_mapped() {
                return is_private(IpAddr::V4(mapped));
            }
            let value = u128::from(addr);
            V6_PRIVATE
                .iter()
                .any(|(net, prefix)| mask_v6(value, *prefix) == *net)
        }
    }
}

pub fn is_loopback(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => u32::from(addr) & 0xff00_0000 == 0x7f00_0000,
        IpAddr::V6(addr) => addr == Ipv6Addr::LOCALHOST,
    }
}

pub fn is_link_local(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => u32::from(addr) & 0xffff_0000 == 0xa9fe_0000,
        IpAddr::V6(addr) => {
            u128::from(addr) & 0xffc0_0000_0000_0000_0000_0000_0000_0000
                == 0xfe80_0000_0000_0000_0000_0000_0000_0000
        }
    }
}

pub fn is_local_ip(addr: IpAddr, cidrs: &[Cidr]) -> bool {
    is_private(addr)
        || is_loopback(addr)
        || is_link_local(addr)
        || cidrs.iter().any(|cidr| cidr_contains(*cidr, addr))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub netloc: String,
    pub hostname: Option<String>,
    pub port: Option<u16>,
    pub port_invalid: bool,
    pub path: String,
}

/// CPython `urllib.parse.urlsplit` compatible parser for scheme/netloc/host/port/path.
pub fn parse_url(url: &str) -> ParsedUrl {
    let trimmed = url.trim_matches(|c: char| u32::from(c) <= 0x20);
    let cleaned: String = trimmed
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();

    let (scheme, after_scheme) = if let Some(colon) = cleaned.find(':') {
        let cand = &cleaned[..colon];
        let mut chars = cand.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid {
            (cand.to_ascii_lowercase(), &cleaned[colon + 1..])
        } else {
            (String::new(), cleaned.as_str())
        }
    } else {
        (String::new(), cleaned.as_str())
    };

    let (netloc, rest) = if let Some(after_slashes) = after_scheme.strip_prefix("//") {
        let end = after_slashes
            .find(['/', '?', '#'])
            .unwrap_or(after_slashes.len());
        (&after_slashes[..end], &after_slashes[end..])
    } else {
        ("", after_scheme)
    };

    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let path = rest[..path_end].to_owned();

    let host_port = netloc.rsplit('@').next().unwrap_or(netloc);
    let (hostname, port_str) = if host_port.is_empty() {
        (None, None)
    } else if let Some(bracket_rest) = host_port.strip_prefix('[') {
        if let Some(end) = bracket_rest.find(']') {
            let h = &bracket_rest[..end];
            let after = &bracket_rest[end + 1..];
            let p = after.strip_prefix(':');
            ((!h.is_empty()).then(|| h.to_lowercase()), p)
        } else {
            (None, None)
        }
    } else if let Some((h, p)) = host_port.split_once(':') {
        ((!h.is_empty()).then(|| h.to_lowercase()), Some(p))
    } else {
        (Some(host_port.to_lowercase()), None)
    };

    let mut port = None;
    let mut port_invalid = false;
    if let Some(ps) = port_str {
        if !ps.is_empty() {
            if ps.bytes().all(|b| b.is_ascii_digit()) {
                match ps.parse::<u16>() {
                    Ok(v) => port = Some(v),
                    Err(_) => port_invalid = true,
                }
            } else {
                port_invalid = true;
            }
        }
    }

    ParsedUrl {
        scheme,
        netloc: netloc.to_owned(),
        hostname,
        port,
        port_invalid,
        path,
    }
}

/// Python `urlparse(url).hostname` for all URL forms dispatch accepts.
pub fn hostname(url: &str) -> Option<String> {
    let parsed = parse_url(url);
    if parsed.netloc.is_empty() {
        return None;
    }
    parsed.hostname
}

pub fn is_local_endpoint(url: &str, cidrs: &[Cidr]) -> bool {
    let Some(host) = hostname(url) else {
        return false;
    };
    if host == "localhost"
        || [".local", ".internal", ".lan", ".intranet"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
    {
        return true;
    }
    let Ok(addr) = host.parse::<IpAddr>() else {
        return false;
    };
    is_local_ip(addr, cidrs)
}

pub fn is_raw_ip_host(url: &str) -> bool {
    hostname(url).is_some_and(|host| host.parse::<IpAddr>().is_ok())
}

pub fn should_bypass_proxy(url: &str, cidrs: &[Cidr]) -> bool {
    is_local_endpoint(url, cidrs) || is_raw_ip_host(url)
}

pub fn normalize_base_url(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    let mut cleaned = url.trim_end_matches(['/', ' ']).to_owned();
    for suffix in CHAT_SUFFIXES {
        if cleaned.len() >= suffix.len() {
            let start = cleaned.len() - suffix.len();
            if cleaned.is_char_boundary(start) && cleaned[start..].eq_ignore_ascii_case(suffix) {
                cleaned.truncate(start);
                break;
            }
        }
    }
    cleaned.trim_end_matches('/').to_owned()
}

pub fn is_local_inference(
    protocol: &str,
    credential_kind: &str,
    brand: &str,
    base_url: &str,
    cidrs: &[Cidr],
) -> bool {
    if protocol == "local" || credential_kind == "local_identity" || brand == "local" {
        return true;
    }
    if !brand.is_empty() || matches!(credential_kind, "oauth" | "subscription") {
        return false;
    }
    !base_url.is_empty() && should_bypass_proxy(base_url, cidrs)
}

/// `(host, port)` that a connection to `url` opens; `None` if unnamed or invalid port.
/// Mirrors `lib/llm_dispatch/_endpoint_outage.py::network_endpoint`.
pub fn network_endpoint(url: &str) -> Option<(String, Option<u16>)> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = parse_url(trimmed);
    if parsed.port_invalid {
        return None;
    }
    let host = parsed.hostname?;
    if host.is_empty() {
        return None;
    }
    let default_port = match parsed.scheme.as_str() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    let port = match parsed.port {
        Some(0) | None => default_port,
        Some(p) => Some(p),
    };
    Some((host, port))
}

/// Canonical `host:port` identity — all loopback spellings fold to `127.0.0.1`.
/// Mirrors `lib/llm_dispatch/autodiscover_local.py::_port_key`.
pub fn port_key(host: &str, port: u16) -> String {
    let mut h = host.trim().to_ascii_lowercase();
    if matches!(h.as_str(), "" | "localhost" | "::1" | "0.0.0.0" | "::") {
        h = "127.0.0.1".to_owned();
    }
    format!("{h}:{port}")
}

/// Parse `'host[:port]'` / `'scheme://host[:port]'` -> `(host, port)`. `("", 0)` on garbage.
/// Mirrors `lib/llm_dispatch/autodiscover_local.py::_parse_host_port`.
pub fn parse_host_port(raw: &str, default_port: u16) -> (String, u16) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), 0);
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = parse_url(&candidate);
    if parsed.port_invalid {
        return (String::new(), 0);
    }
    let host = parsed.hostname.unwrap_or_default().trim().to_owned();
    if host.is_empty() {
        return (String::new(), 0);
    }
    let port = match parsed.port {
        Some(0) | None => default_port,
        Some(p) => p,
    };
    (host, port)
}

/// Lightweight URL syntax normalization for ephemeral slots (`ephemeral.py::_normalise_base_url`).
pub fn normalise_ephemeral_base_url_syntax(raw: &str) -> Result<String, String> {
    let cleaned = raw.trim().trim_end_matches('/');
    if cleaned.is_empty() {
        return Err("base_url is empty".to_owned());
    }
    if !(cleaned.starts_with("http://") || cleaned.starts_with("https://")) {
        return Err("base_url must start with http:// or https://".to_owned());
    }
    Ok(cleaned.to_owned())
}

/// Extract `scheme://netloc` origin of a URL.
pub fn origin_of(base_url: &str) -> String {
    let parsed = parse_url(base_url.trim_end_matches('/'));
    format!("{}://{}", parsed.scheme, parsed.netloc)
}

/// Plan the `/models` URL and effective base URL for discovery.
pub fn plan_models_url(
    base_url: &str,
    models_path: &str,
    protocol: &str,
) -> Option<(String, String)> {
    let mut normalized = normalize_base_url(base_url);
    if !matches!(
        protocol,
        "openai" | "openai_responses" | "responses" | "anthropic" | "local"
    ) {
        return None;
    }
    if protocol == "anthropic" && models_path.is_empty() {
        let parsed = parse_url(&normalized);
        if parsed.path.is_empty() || parsed.path == "/" {
            normalized.push_str("/v1");
        }
    }
    let effective_base = normalized.trim_end_matches('/').to_owned();
    let models_url = if !models_path.is_empty() {
        let origin = origin_of(&effective_base);
        if models_path.starts_with('/') {
            format!("{origin}{models_path}")
        } else {
            format!("{effective_base}/{}", models_path.trim_start_matches('/'))
        }
    } else {
        format!("{effective_base}/models")
    };
    Some((models_url, effective_base))
}

/// When a bare-origin URL returns HTTP 404 on `/models` with no custom `models_path`,
/// return `(alt_base, alt_models_url)` under `/v1`.
pub fn bare_origin_v1_fallback(
    effective_base: &str,
    models_path: &str,
) -> Option<(String, String)> {
    if !models_path.is_empty() {
        return None;
    }
    let parsed = parse_url(effective_base);
    if parsed.path.is_empty() || parsed.path == "/" {
        let alt_base = format!("{effective_base}/v1");
        let alt_url = format!("{alt_base}/models");
        Some((alt_base, alt_url))
    } else {
        None
    }
}

/// Percent-encode a single query parameter value (matching `urllib.parse.urlencode`).
pub fn urlencode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn cidrs_normalize_like_python_strict_false() {
        let cidr = parse_cidr("33.1.2.3/8").unwrap();
        assert_eq!(cidr.addr, addr("33.0.0.0"));
        assert!(cidr_contains(cidr, addr("33.200.1.1")));
        assert!(!cidr_contains(cidr, addr("34.0.0.1")));
        assert_eq!(
            parse_cidr("2001:db8::1/32").unwrap().addr,
            addr("2001:db8::")
        );
        assert_eq!(parse_cidr("not-a-cidr"), None);
    }

    #[test]
    fn private_ranges_match_cpython_boundaries() {
        for (value, expected) in [
            ("10.0.0.1", true),
            ("172.31.255.255", true),
            ("172.32.0.1", false),
            ("100.64.0.1", false),
            ("0.1.2.3", true),
            ("198.18.0.1", true),
            ("203.0.113.1", true),
            ("255.255.255.255", true),
            ("::1", true),
            ("::", true),
            ("fc00::1", true),
            ("2001:db8::1", true),
            ("::ffff:10.0.0.1", true),
            ("::ffff:8.8.8.8", false),
        ] {
            assert_eq!(is_private(addr(value)), expected, "{value}");
        }
    }

    #[test]
    fn hostname_extraction_matches_urlparse_for_supported_forms() {
        for (url, expected) in [
            ("http://LOCALHOST:8080/x", Some("localhost")),
            ("localhost:8080", None),
            ("//localhost:80", Some("localhost")),
            ("http://user:pass@localhost:80/a", Some("localhost")),
            ("http://[::1]:8080", Some("::1")),
            ("http://127.0.0.1:bad/", Some("127.0.0.1")),
            ("http://foo.local.", Some("foo.local.")),
            ("http://::1/", None),
            ("http:///path", None),
            ("http://", None),
            ("http://user@@host", Some("host")),
            ("http://[::1]x", Some("::1")),
            (" http://localhost:80 ", Some("localhost")),
            ("http://localhost\n:80", Some("localhost")),
        ] {
            assert_eq!(hostname(url).as_deref(), expected, "{url}");
        }
    }

    #[test]
    fn local_classification_uses_suffix_ip_and_operator_cidrs() {
        assert!(is_local_endpoint("http://localhost:8080", &[]));
        assert!(is_local_endpoint("http://box.internal", &[]));
        assert!(is_local_endpoint("http://127.0.0.1", &[]));
        assert!(is_local_endpoint("http://[fe80::1]", &[]));
        assert!(!is_local_endpoint("http://example.com", &[]));
        assert!(!is_local_endpoint("http://100.64.0.1", &[]));
        let cidr = parse_cidr("33.0.0.0/8").unwrap();
        assert!(is_local_endpoint("http://33.1.2.3", &[cidr]));
        assert!(is_raw_ip_host("http://100.64.0.1"));
        assert!(!is_raw_ip_host("http://example.com"));
    }

    #[test]
    fn base_url_normalization_strips_known_chat_suffixes() {
        assert_eq!(
            normalize_base_url("http://10.0.0.5:8080/v1/chat/completions"),
            "http://10.0.0.5:8080/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.example.com/v1/embeddings/ "),
            "https://api.example.com/v1"
        );
        assert_eq!(normalize_base_url(""), "");
        assert_eq!(normalize_base_url("https://x/y/"), "https://x/y");
    }

    #[test]
    fn network_endpoint_and_port_key() {
        assert_eq!(
            network_endpoint("https://api.example.com/v1"),
            Some(("api.example.com".to_owned(), Some(443)))
        );
        assert_eq!(
            network_endpoint("http://127.0.0.1:8080/v1"),
            Some(("127.0.0.1".to_owned(), Some(8080)))
        );
        assert_eq!(network_endpoint("http://127.0.0.1:bad/v1"), None);
        assert_eq!(port_key("localhost", 11434), "127.0.0.1:11434");
        assert_eq!(port_key("::1", 8000), "127.0.0.1:8000");
        assert_eq!(
            parse_host_port("0.0.0.0:11434", 11434),
            ("0.0.0.0".to_owned(), 11434)
        );
    }
}
