//! URL normalization and local-endpoint classification, ported from
//! `lib/llm_dispatch/discovery/_url.py`.
//!
//! The native path accepts ASCII URLs; the Python owner keeps non-ASCII input
//! and its CIDR environment parsing/cache. Classification mirrors CPython
//! 3.12 `ipaddress.is_private/is_loopback/is_link_local` plus the operator
//! `TOFU_LOCAL_CIDRS` escape hatch.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const CHAT_SUFFIXES: [&str; 5] = [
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
    let (host, prefix) = match value.split_once('/') {
        Some((host, prefix)) => (host, Some(prefix)),
        None => (value, None),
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

fn is_local_ip(addr: IpAddr, cidrs: &[Cidr]) -> bool {
    is_private(addr)
        || is_loopback(addr)
        || is_link_local(addr)
        || cidrs.iter().any(|cidr| cidr_contains(*cidr, addr))
}

/// Python `urlparse(url).hostname` for the ASCII forms dispatch accepts.
pub fn hostname(url: &str) -> Option<String> {
    let trimmed = url.trim_matches(|c: char| u32::from(c) <= 0x20);
    let cleaned = trimmed
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect::<String>();
    let rest = if let Some(rest) = cleaned.strip_prefix("//") {
        rest
    } else {
        let colon = cleaned.find(':')?;
        let scheme = &cleaned[..colon];
        let mut chars = scheme.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !valid || !cleaned[colon + 1..].starts_with("//") {
            return None;
        }
        &cleaned[colon + 3..]
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        &rest[..end]
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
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
    let lower = cleaned.to_ascii_lowercase();
    for suffix in CHAT_SUFFIXES {
        if lower.ends_with(suffix) {
            cleaned.truncate(cleaned.len() - suffix.len());
            break;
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
}
