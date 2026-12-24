//! Shared IP address publicity and loopback classification for SSRF guards.
//!
//! Single workspace authority consumed by outbound HTTP, webhook validation,
//! installer redirects, and bootstrap provider checks. Uses an explicit IPv6
//! global-unicast allowlist (`2000::/3`) after unwrapping IPv4 transition
//! encodings so unallocated or reserved ranges fail closed.

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn ipv4_from_segments(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

fn ipv4_is_public(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    !v4.is_loopback()
        && !v4.is_private()
        && !v4.is_link_local()
        && !v4.is_broadcast()
        && !v4.is_multicast()
        && !v4.is_unspecified()
        && !v4.is_documentation()
        && !(o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10 (RFC 6598)
        && !(o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments 192.0.0.0/24 (RFC 6890)
        && !(o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18.0.0/15 (RFC 2544)
        && o[0] != 0 // "this network" 0.0.0.0/8 (RFC 1122)
        && o[0] < 240 // reserved 240.0.0.0/4 + broadcast
}

fn ipv6_is_public(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return ipv4_is_public(mapped);
    }
    let s = v6.segments();
    // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`, `::/96` excluding `::` and `::1`).
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        if s[6] == 0 && s[7] <= 1 {
            return false;
        }
        return ipv4_is_public(ipv4_from_segments(s[6], s[7]));
    }
    // 6to4 `2002::/16` (RFC 3056): validate embedded IPv4 in segments 1..=2.
    if s[0] == 0x2002 {
        return ipv4_is_public(ipv4_from_segments(s[1], s[2]));
    }
    // NAT64 well-known prefix `64:ff9b::/96` (RFC 6052): validate embedded IPv4.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        return ipv4_is_public(ipv4_from_segments(s[6], s[7]));
    }
    if v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (s[0] & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0) // discard 100::/64
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001) // NAT64 local 64:ff9b:1::/48
        || (s[0] == 0x2001 && s[1] == 0x0000) // Teredo 2001::/32
        || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0x0000) // benchmarking 2001:2::/48
        || (s[0] == 0x2001 && (0x0010..=0x001f).contains(&s[1])) // ORCHID 2001:10::/28
        || (s[0] == 0x2001 && (0x0020..=0x002f).contains(&s[1])) // ORCHIDv2 2001:20::/28
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation 2001:db8::/32
        || (s[0] == 0x3fff && (s[1] & 0xf000) == 0x0000)
    // documentation 3fff::/20 (RFC 9637)
    {
        return false;
    }
    // Global unicast allowlist `2000::/3` (rejects SIIT `::ffff:0:0:0/96` and non-global space).
    (s[0] & 0xe000) == 0x2000
}

/// Returns `true` when `ip` is globally routable (not loopback, private,
/// link-local, multicast, unspecified, reserved, documentation, special-use,
/// or wrapping a non-public IPv4 address).
pub fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_public(v4),
        IpAddr::V6(v6) => ipv6_is_public(v6),
    }
}

/// Returns `true` for IPv4 loopback (`127.0.0.0/8`), IPv6 loopback (`::1`),
/// and IPv4-mapped IPv6 loopback (`::ffff:127.0.0.0/104`).
pub fn is_loopback_or_mapped(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Returns `true` when a hostname or IP literal (optionally bracketed IPv6 or
/// trailing-dot `localhost.`) targets loopback (`localhost`, `127.0.0.0/8`,
/// `::1`, or IPv4-mapped IPv6 `::ffff:127.0.0.0/104`).
pub fn is_loopback_host(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let lowered = unbracketed.to_ascii_lowercase();
    if lowered == "localhost" || lowered == "localhost." {
        return true;
    }
    let ip_candidate = unbracketed.split('%').next().unwrap_or(unbracketed);
    ip_candidate
        .parse::<IpAddr>()
        .is_ok_and(is_loopback_or_mapped)
}

/// Returns `true` when an `http(s)` / `ws(s)` URL's authority host targets
/// loopback (including `localhost`, `127.0.0.0/8`, `[::1]`, and
/// `[::ffff:127.0.0.0/104]`). Rejects malformed or non-HTTP/WS schemes.
pub fn is_loopback_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "ws" | "wss"
    ) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(after_open) = hostport.strip_prefix('[') {
        let Some((inside, after_close)) = after_open.split_once(']') else {
            return false;
        };
        if !after_close.is_empty() && !after_close.starts_with(':') {
            return false;
        }
        inside
    } else if hostport.matches(':').count() == 1 {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    } else {
        hostport
    };
    is_loopback_host(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_is_public_rejects_special_use_and_non_global_ranges() {
        for blocked in [
            // IPv4 special-use
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.0.9",
            "192.0.0.10",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            // IPv6 loopback, unspecified, multicast, local, discard, NAT64-local
            "::",
            "::1",
            "::0.0.0.2",
            "::127.0.0.1",
            "::10.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0:8.8.8.8", // SIIT
            "::ffff:0:127.0.0.1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "100::1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "64:ff9b:1::8.8.8.8",
            "64:ff9b:2::1", // outside 2000::/3
            "100:0:0:1::1", // outside 2000::/3
            // 2001::/23 special-use & 2001:db8::/32
            "2001::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2", // Teredo
            "2001:2::1",                               // benchmarking
            "2001:10::1",                              // ORCHID
            "2001:1f:ffff::1",                         // ORCHID upper
            "2001:20::1",                              // ORCHIDv2
            "2001:2f:ffff::1",                         // ORCHIDv2 upper
            "2001:db8::1",                             // documentation
            // RFC 9637 documentation prefix 3fff::/20
            "3fff::",
            "3fff::1",
            "3fff:0fff:ffff::1",
            "3fff:0fff:ffff:ffff:ffff:ffff:ffff:ffff",
            // 6to4 wrapping non-public IPv4
            "2002:7f00:0001::1",
            "2002:0a00:0001::1",
            "2002:a9fe:a9fe::1",
            "2002:c612:0001::1",
            // Non-2000::/3 unallocated/reserved
            "1fff::1",
            "4000::1",
            "5f00::1",
            "e000::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!ip_is_public(ip), "expected {blocked} to be rejected");
        }

        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "172.32.0.1",
            "198.17.255.255",
            "198.20.0.1",
            "::8.8.8.8",
            "::ffff:8.8.8.8",
            "2000::1",
            "2001:2:1::1",
            "2001:30::1",
            "2001:4860:4860::8888",
            "2002:0101:0101::1",
            "2606:4700:4700::1111",
            "3000::1",
            "3ffe:ffff::1",
            "3fff:1000::1",
            "64:ff9b::1.1.1.1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(ip_is_public(ip), "expected {allowed} to be public");
        }
    }

    #[test]
    fn is_loopback_or_mapped_matches_v4_v6_and_mapped() {
        for lb in ["127.0.0.1", "127.255.255.254", "::1", "::ffff:127.0.0.1"] {
            assert!(is_loopback_or_mapped(lb.parse().unwrap()), "{lb}");
        }
        for other in [
            "0.0.0.0",
            "10.0.0.1",
            "::",
            "::2",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
        ] {
            assert!(!is_loopback_or_mapped(other.parse().unwrap()), "{other}");
        }
    }

    #[test]
    fn is_loopback_host_and_url_cover_mapped_ipv6_and_reject_spoofs() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(is_loopback_host(host), "expected loopback host: {host}");
        }
        for host in ["", "example.com", "127.0.0.1.evil.com", "0.0.0.0", "::2"] {
            assert!(
                !is_loopback_host(host),
                "expected non-loopback host: {host}"
            );
        }
        for url in [
            "http://127.0.0.1:15000/v1",
            "https://localhost./api",
            "ws://[::1]:8080/ws",
            "http://user:pass@[::ffff:127.0.0.1]:9000/x",
        ] {
            assert!(is_loopback_url(url), "expected loopback url: {url}");
        }
        for url in [
            "",
            "file:///etc/passwd",
            "http://evil.com/http://localhost",
            "http://localhost.evil.com:8080",
            "http://[::ffff:10.0.0.1]:8080",
            "http://[::1]extra/x",
        ] {
            assert!(!is_loopback_url(url), "expected non-loopback url: {url}");
        }
    }
}
