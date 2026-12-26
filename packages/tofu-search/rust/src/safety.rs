//! URL blocklist, SSRF / private-IP guard, fetch admission & domain circuit breaker.
//!
//! Matches `packages/tofu-search/rust/src`
//! (authority `packages/tofu-search/rust/src`) and `tofu_search/fetch/utils`.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use percent_encoding::percent_decode_str;

use crate::pyurl;

// Control-character sentinels distinguishing pattern wildcards from percent-encoded `*`.
const WILDCARD: char = '\x01';
const LITERAL_STAR: char = '\x02';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Indeterminate(pub String);

fn decode_strict_utf8(value: &str) -> Result<String, Indeterminate> {
    if !value.contains('%') {
        return Ok(value.to_string());
    }
    percent_decode_str(value)
        .decode_utf8()
        .map(|cow| cow.into_owned())
        .map_err(|_| Indeterminate("invalid percent-encoded UTF-8".to_string()))
}

fn is_numeric_ipv4_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if let Some(hex) = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
    {
        !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        label.bytes().all(|b| b.is_ascii_digit())
    }
}

fn is_numeric_ipv4_like(host: &str) -> bool {
    let trimmed = host.trim_end_matches('.');
    !trimmed.is_empty() && trimmed.split('.').all(is_numeric_ipv4_label)
}

/// Unconditionally reject ASCII control characters in URLs, ambiguous HTTP(S)
/// scheme prefixes without `//`, and backslashes in URL authorities before any
/// blocklist early-return or host check.
pub(crate) fn validate_url_authority_and_controls(url: &str) -> Result<(), Indeterminate> {
    let trimmed = url.trim_matches(' ');
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.chars().any(|c| (c as u32) < 32 || c == '\x7f') {
        return Err(Indeterminate("control character in URL".to_string()));
    }
    let lowered = trimmed.to_ascii_lowercase();
    if (lowered.starts_with("http:") || lowered.starts_with("https:"))
        && !(lowered.starts_with("http://") || lowered.starts_with("https://"))
    {
        return Err(Indeterminate("ambiguous HTTP URL".to_string()));
    }
    if let Some((_, after_scheme)) = trimmed.split_once("://") {
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('\\') {
            return Err(Indeterminate("backslash in URL authority".to_string()));
        }
    } else if let Some(after_slashes) = trimmed.strip_prefix("//") {
        let authority = after_slashes.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('\\') {
            return Err(Indeterminate("backslash in URL authority".to_string()));
        }
    } else if !trimmed.starts_with('/')
        && !trimmed.contains(':')
        && trimmed
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|auth| auth.contains('\\'))
    {
        return Err(Indeterminate("backslash in URL authority".to_string()));
    }
    Ok(())
}

fn normalize_host(raw: &str) -> Result<String, Indeterminate> {
    let mut host = raw.to_string();
    while host.contains('%') {
        let decoded = decode_strict_utf8(&host)?;
        if decoded == host {
            return Err(Indeterminate("ambiguous hostname encoding".to_string()));
        }
        host = decoded;
    }
    let mut host = host.trim_end_matches('.').to_lowercase();
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return Err(Indeterminate("missing or invalid hostname".to_string()));
    }
    if host.contains(':') {
        return host
            .parse::<Ipv6Addr>()
            .map(|ip| ip.to_string())
            .map_err(|_| Indeterminate("invalid IPv6 address".to_string()));
    }
    if host
        .chars()
        .any(|c| matches!(c, '/' | '\\' | '@' | '[' | ']' | '?' | '#'))
    {
        return Err(Indeterminate("ambiguous hostname".to_string()));
    }
    if !host.is_ascii() {
        host = idna::domain_to_ascii(&host)
            .map(|ascii| ascii.to_lowercase().trim_end_matches('.').to_string())
            .map_err(|_| Indeterminate("IDNA hostname cannot be represented safely".to_string()))?;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().all(|l| is_numeric_ipv4_label(l)) {
        // Strict canonical dotted-quad check matching Python `ipaddress.IPv4Address`:
        // rejects leading zeros (e.g. "0177.0.0.1"), hex ("0x7f.0.0.1"), and <4 labels.
        let valid_canonical_quad = labels.len() == 4
            && labels.iter().all(|l| {
                !l.is_empty()
                    && (l.len() == 1 || !l.starts_with('0'))
                    && l.bytes().all(|b| b.is_ascii_digit())
            });
        if !valid_canonical_quad {
            return Err(Indeterminate("ambiguous numeric IPv4 hostname".to_string()));
        }
        host = host
            .parse::<Ipv4Addr>()
            .map(|ip| ip.to_string())
            .map_err(|_| Indeterminate("ambiguous numeric IPv4 hostname".to_string()))?;
    }
    if host.split('.').any(|l| l.is_empty()) {
        return Err(Indeterminate("empty hostname label".to_string()));
    }
    Ok(host)
}

/// Port of Python `posixpath.normpath` + leading/trailing slash preservation.
fn remove_dot_segments(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2usize
        } else {
            1usize
        }
    } else {
        0usize
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && comps.is_empty())
            || comps.last().copied() == Some("..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut normalized = String::new();
    for _ in 0..initial_slashes {
        normalized.push('/');
    }
    normalized.push_str(&comps.join("/"));
    if normalized.is_empty() {
        normalized.push('.');
    }
    if path.starts_with('/') && !normalized.starts_with('/') {
        normalized.insert(0, '/');
    }
    if path.ends_with('/') && !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

fn expand_paths(raw_path: &str, pattern: bool) -> Result<Vec<String>, Indeterminate> {
    if raw_path.chars().any(|c| (c as u32) < 32) {
        return Err(Indeterminate("control character in path".to_string()));
    }
    let mut path = if pattern {
        raw_path.replace('*', &WILDCARD.to_string())
    } else {
        raw_path.to_string()
    };
    let mut variants: HashSet<String> = HashSet::new();
    loop {
        for candidate in [path.clone(), path.replace('\\', "/")] {
            variants.insert(candidate.to_lowercase());
            variants.insert(remove_dot_segments(&candidate).to_lowercase());
        }
        let decoded = decode_strict_utf8(&path)?;
        if decoded == path {
            break;
        }
        path = decoded;
    }
    if variants
        .iter()
        .any(|v| v.chars().any(|c| (c as u32) < 32 && c != WILDCARD))
    {
        return Err(Indeterminate(
            "encoded control character in path".to_string(),
        ));
    }
    let mut out: Vec<String> = if pattern {
        variants
            .into_iter()
            .map(|v| {
                v.replace('*', &LITERAL_STAR.to_string())
                    .replace(WILDCARD, "*")
            })
            .collect()
    } else {
        variants.into_iter().collect()
    };
    out.sort();
    out.dedup();
    Ok(out)
}

fn split_authority_and_port(
    url_for_split: &str,
) -> Result<(String, Option<u16>, String, String), Indeterminate> {
    let split = pyurl::urlsplit(url_for_split, "")
        .map_err(|_| Indeterminate("invalid URL authority or port".to_string()))?;
    let port = match pyurl::port(&split.netloc) {
        Ok(Some(p)) if p <= 65535 => Some(p as u16),
        Ok(Some(_)) => return Err(Indeterminate("invalid URL authority or port".to_string())),
        Ok(None) => None,
        Err(_) => return Err(Indeterminate("invalid URL authority or port".to_string())),
    };
    let hostname = pyurl::hostname(&split.netloc).unwrap_or_default();
    Ok((hostname, port, split.scheme, split.path))
}

type ParsedUrlParts = (String, Option<u16>, Vec<String>);

fn parse_url_parts(url: &str) -> Result<Option<ParsedUrlParts>, Indeterminate> {
    validate_url_authority_and_controls(url)?;
    let text = url.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let lowered = text.to_lowercase();
    if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
        if text.starts_with('/') && !text.starts_with("//") {
            return Ok(None);
        }
        if lowered.starts_with("http:") || lowered.starts_with("https:") {
            return Err(Indeterminate("ambiguous HTTP URL".to_string()));
        }
        if text.contains("://")
            || lowered.starts_with("mailto:")
            || lowered.starts_with("file:")
            || lowered.starts_with("ftp:")
            || lowered.starts_with("data:")
            || lowered.starts_with("javascript:")
        {
            return Ok(None);
        }
    }
    let for_split = if text.contains("://") || text.starts_with("//") {
        text.to_string()
    } else {
        format!("//{text}")
    };
    let (raw_host, mut port, scheme, path) = split_authority_and_port(&for_split)?;
    let host = normalize_host(&raw_host)?;
    if port.is_none() {
        port = match scheme.to_ascii_lowercase().as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        };
    }
    let norm_path = if path.is_empty() { "/" } else { path.as_str() };
    let paths = expand_paths(norm_path, false)?;
    Ok(Some((host, port, paths)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryParts {
    host: String,
    port: Option<u16>,
    prefixes: Vec<String>,
    wildcard: bool,
}

fn parse_entry_parts(entry: &str) -> Result<Option<EntryParts>, Indeterminate> {
    let mut text = entry.trim().to_string();
    if text.is_empty() {
        return Ok(None);
    }
    let lowered = text.to_lowercase();
    if lowered.starts_with("http://") || lowered.starts_with("https://") {
        if let Some((_, rest)) = text.split_once("://") {
            text = rest.to_string();
        }
    } else if text.contains("://") {
        return Ok(None);
    }
    if let Some((before, _)) = text.split_once('?') {
        text = before.to_string();
    }
    if let Some((before, _)) = text.split_once('#') {
        text = before.to_string();
    }
    let text = text.trim_start_matches('/');
    if text.is_empty() {
        return Ok(None);
    }
    let (authority, path) = match text.split_once('/') {
        Some((a, p)) => (a, p),
        None => (text, ""),
    };
    if authority == "*" && path.is_empty() {
        return Ok(None);
    }
    if authority.contains('@')
        || authority.contains('\\')
        || authority.ends_with(':')
        || text.chars().any(|c| (c as u32) < 32)
    {
        return Err(Indeterminate(
            "invalid blocklist entry authority".to_string(),
        ));
    }
    let for_split = format!("//{authority}");
    let (raw_host, port, _, _) = split_authority_and_port(&for_split)
        .map_err(|_| Indeterminate("invalid blocklist entry host or port".to_string()))?;
    let entry_host = if raw_host == "*" {
        "*".to_string()
    } else {
        normalize_host(&raw_host)?
    };
    if entry_host.contains('*') && entry_host != "*" {
        return Err(Indeterminate("unsupported host wildcard".to_string()));
    }
    let prefixes = if path.is_empty() {
        Vec::new()
    } else {
        expand_paths(&format!("/{path}"), true)?
    };
    Ok(Some(EntryParts {
        host: entry_host,
        port,
        prefixes,
        wildcard: path.contains('*'),
    }))
}

pub fn valid_blocklist_entry(entry: &str) -> bool {
    matches!(parse_entry_parts(entry), Ok(Some(_)))
}

pub fn blocklist_entry_error(entry: &str) -> Option<String> {
    match parse_entry_parts(entry) {
        Ok(_) => None,
        Err(Indeterminate(msg)) => Some(msg),
    }
}

pub fn same_blocklist_entry(first: &str, second: &str) -> bool {
    let (Ok(Some(left)), Ok(Some(right))) = (parse_entry_parts(first), parse_entry_parts(second))
    else {
        return false;
    };
    left.host == right.host
        && left.port == right.port
        && left.wildcard == right.wildcard
        && left.prefixes == right.prefixes
}

fn segment_matches(pattern: &str, segment: &str) -> bool {
    if pattern == "*" {
        return !segment.is_empty();
    }
    // Wildcard match with `*` matching any substring within the segment; LITERAL_STAR matches `*`.
    let parts: Vec<String> = pattern
        .split('*')
        .map(|p| p.replace(LITERAL_STAR, "*"))
        .collect();
    if parts.len() == 1 {
        return segment == parts[0];
    }
    let mut rem = segment;
    if !parts[0].is_empty() {
        let Some(after) = rem.strip_prefix(&parts[0]) else {
            return false;
        };
        rem = after;
    }
    let last = &parts[parts.len() - 1];
    if !last.is_empty() {
        let Some(before) = rem.strip_suffix(last.as_str()) else {
            return false;
        };
        rem = before;
    }
    for mid in &parts[1..parts.len() - 1] {
        if mid.is_empty() {
            continue;
        }
        let Some(pos) = rem.find(mid.as_str()) else {
            return false;
        };
        rem = &rem[pos + mid.len()..];
    }
    true
}

fn segments_match(pattern: &[&str], segments: &[&str], require_separator: bool) -> bool {
    if pattern.is_empty() {
        return if require_separator {
            !segments.is_empty()
        } else {
            true
        };
    }
    let head = pattern[0];
    let rest = &pattern[1..];
    if head == "**" {
        for start in 0..=segments.len() {
            if segments_match(rest, &segments[start..], require_separator) {
                return true;
            }
        }
        return false;
    }
    !segments.is_empty()
        && segment_matches(head, segments[0])
        && segments_match(rest, &segments[1..], require_separator)
}

fn path_matches(path: &str, prefix: &str, wildcard: bool) -> bool {
    if !wildcard {
        return path.starts_with(&prefix.replace(LITERAL_STAR, "*"));
    }
    if prefix.trim_matches('/').is_empty() {
        let pat: Vec<&str> = prefix.split('/').skip(1).collect();
        let segs: Vec<&str> = path.split('/').skip(1).collect();
        return segments_match(&pat, &segs, false);
    }
    let require_separator = prefix.ends_with('/');
    let trimmed = if require_separator {
        &prefix[..prefix.len() - 1]
    } else {
        prefix
    };
    let pat: Vec<&str> = trimmed.split('/').skip(1).collect();
    let segs: Vec<&str> = path.split('/').skip(1).collect();
    segments_match(&pat, &segs, require_separator)
}

/// Return the first matching ban entry or an explicit fail-closed indeterminate reason.
pub fn blocked_url<S: AsRef<str>>(url: &str, entries: &[S]) -> Option<String> {
    if let Err(Indeterminate(err)) = validate_url_authority_and_controls(url) {
        return Some(format!("indeterminate URL policy: {err}"));
    }
    let mut rules: Vec<(&str, Option<EntryParts>, Option<String>)> = Vec::new();
    for entry in entries {
        let raw = entry.as_ref();
        match parse_entry_parts(raw) {
            Ok(Some(parts)) => rules.push((raw, Some(parts), None)),
            Ok(None) => {}
            Err(Indeterminate(err)) => rules.push((raw, None, Some(err))),
        }
    }
    if rules.is_empty() {
        return None;
    }
    let parsed = match parse_url_parts(url) {
        Ok(Some(p)) => p,
        Ok(None) => return None,
        Err(Indeterminate(err)) => return Some(format!("indeterminate URL policy: {err}")),
    };
    let (host, port, paths) = parsed;
    for (entry, parts_opt, err_opt) in rules {
        if let Some(err) = err_opt {
            return Some(format!("indeterminate blocklist entry {entry:?}: {err}"));
        }
        let Some(parts) = parts_opt else { continue };
        if parts.host != "*" && host != parts.host && !host.ends_with(&format!(".{}", parts.host)) {
            continue;
        }
        if let Some(ep) = parts.port {
            if Some(ep) != port {
                continue;
            }
        }
        if parts.prefixes.is_empty()
            || paths.iter().any(|path| {
                parts
                    .prefixes
                    .iter()
                    .any(|prefix| path_matches(path, prefix, parts.wildcard))
            })
        {
            return Some(entry.to_string());
        }
    }
    None
}

pub fn url_is_blocked<S: AsRef<str>>(url: &str, entries: &[S]) -> bool {
    blocked_url(url, entries).is_some()
}

// ═══════════════════════════════════════════════════════
//  SSRF & Private-IP Guard
// ═══════════════════════════════════════════════════════

/// RFC 4380 Teredo prefix `2001::/32`.
pub fn is_teredo_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            segs[0] == 0x2001 && segs[1] == 0x0000
        }
        IpAddr::V4(_) => false,
    }
}

pub fn is_teredo_str(ip_str: &str) -> bool {
    ip_str
        .trim()
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(is_teredo_address)
}

fn ipv4_is_global(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 0.0.0.0/8 (unspecified / "this network")
    if o[0] == 0 {
        return false;
    }
    // 10.0.0.0/8 (RFC 1918)
    if o[0] == 10 {
        return false;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space)
    if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        return false;
    }
    // 127.0.0.0/8 (loopback)
    if o[0] == 127 {
        return false;
    }
    // 169.254.0.0/16 (link-local / cloud metadata)
    if o[0] == 169 && o[1] == 254 {
        return false;
    }
    // 172.16.0.0/12 (RFC 1918)
    if o[0] == 172 && (16..=31).contains(&o[1]) {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments; Python exceptions 192.0.0.9/10 stay global)
    if o[0] == 192 && o[1] == 0 && o[2] == 0 && o[3] != 9 && o[3] != 10 {
        return false;
    }
    // 192.0.2.0/24 (TEST-NET-1)
    if o[0] == 192 && o[1] == 0 && o[2] == 2 {
        return false;
    }
    // 192.168.0.0/16 (RFC 1918)
    if o[0] == 192 && o[1] == 168 {
        return false;
    }
    // 198.18.0.0/15 (benchmarking)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if o[0] == 198 && o[1] == 51 && o[2] == 100 {
        return false;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if o[0] == 203 && o[1] == 0 && o[2] == 113 {
        return false;
    }
    // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved + broadcast)
    if o[0] >= 224 {
        return false;
    }
    true
}

fn ipv4_from_segments(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

fn ipv6_is_global(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return ipv4_is_global(v4);
    }
    let s = ip.segments();
    // Unspecified (::) or loopback (::1)
    if ip.is_unspecified() || ip.is_loopback() {
        return false;
    }
    // Multicast ff00::/8
    if (s[0] & 0xff00) == 0xff00 {
        return false;
    }
    // Unique local fc00::/7
    if (s[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // Link-local fe80::/10 or site-local fec0::/10
    if (s[0] & 0xffc0) == 0xfe80 || (s[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // Discard-Only 100::/64
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }
    // NAT64 local 64:ff9b:1::/48
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 1 {
        return false;
    }
    // Special 2001::/23 (includes Teredo 2001::/32, benchmarking 2001:2::/48, ORCHID)
    // except 2001:1::1, 2001:1::2, 2001:3::/32, 2001:4:112::/48, 2001:20::/28, 2001:30::/28
    if s[0] == 0x2001 {
        if s[1] == 0x0db8 {
            return false; // documentation
        }
        if s[1] < 0x0200 {
            // 2001:0000::/23
            if s[1] == 0x0000 {
                return false; // Teredo
            }
            if s[1] == 0x0002 && s[2] == 0x0000 {
                return false; // benchmarking
            }
            if (0x0010..=0x001f).contains(&s[1]) {
                return false; // ORCHID
            }
        }
    }
    // 6to4 2002::/16 (RFC 3056): validate the embedded IPv4 address in segments 1..=2.
    if s[0] == 0x2002 {
        return ipv4_is_global(ipv4_from_segments(s[1], s[2]));
    }
    // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052): validate the embedded IPv4 address.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        return ipv4_is_global(ipv4_from_segments(s[6], s[7]));
    }
    // Global unicast is 2000::/3 (SIIT ::ffff:0:0:0/96 and ::/96 remain non-global).
    (s[0] & 0xe000) == 0x2000
}

/// True if `ip` is private / loopback / link-local / multicast / reserved / non-global.
pub fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !ipv4_is_global(v4),
        IpAddr::V6(v6) => !ipv6_is_global(v6),
    }
}

pub fn ip_str_is_blocked(ip_str: &str) -> bool {
    let trimmed = ip_str.trim().trim_matches(['[', ']']);
    let Ok(ip) = trimmed.parse::<IpAddr>() else {
        return true;
    };
    ip_is_blocked(ip)
}

/// Dot-boundary suffix match for `allow_private_hosts`.
pub fn host_is_allowlisted<S: AsRef<str>>(host: &str, allow_private_hosts: &[S]) -> bool {
    if allow_private_hosts.is_empty() {
        return false;
    }
    let h = host.trim().trim_end_matches('.').to_lowercase();
    if h.is_empty() {
        return false;
    }
    for entry in allow_private_hosts {
        let e = entry
            .as_ref()
            .trim()
            .trim_end_matches('.')
            .to_lowercase()
            .trim_start_matches('.')
            .to_string();
        if !e.is_empty() && (h == e || h.ends_with(&format!(".{e}"))) {
            return true;
        }
    }
    false
}

fn resolved_ips_are_safe(ips: impl IntoIterator<Item = IpAddr>) -> bool {
    let mut saw_any = false;
    for ip in ips {
        saw_any = true;
        if ip_is_blocked(ip) {
            return false;
        }
    }
    saw_any
}

/// True for hostnames reserved for loopback, link-local mDNS, or internal networks
/// (`localhost`, `.localhost`, `.local`, `.internal`, `.localdomain`, `.home.arpa`).
pub(crate) fn is_reserved_local_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h == "local"
        || h.ends_with(".local")
        || h == "internal"
        || h.ends_with(".internal")
        || h == "localdomain"
        || h.ends_with(".localdomain")
        || h == "home.arpa"
        || h.ends_with(".home.arpa")
}

fn host_has_forbidden_chars(h: &str) -> bool {
    h.is_empty()
        || h.chars().any(|c| {
            (c as u32) < 32
                || c == '\x7f'
                || c.is_whitespace()
                || matches!(c, '\\' | '/' | '@' | '?' | '#')
        })
}

/// Synchronous fail-closed SSRF check.
///
/// Rejects empty or failed DNS resolution and applies the same `ip_is_blocked`
/// rule to literal and resolved addresses. Callers that intentionally delegate
/// DNS resolution to a trusted local proxy must skip local DNS lookup only for
/// non-literal external hostnames.
pub fn check_host_safe_sync<S: AsRef<str>>(host: &str, allow_private_hosts: &[S]) -> bool {
    let h = host.trim().trim_matches(['[', ']']);
    if host_has_forbidden_chars(h) {
        return false;
    }
    let h_nodot = h.trim_end_matches('.');
    if h_nodot.is_empty() {
        return false;
    }
    if let Ok(ip) = h_nodot.parse::<IpAddr>() {
        return !ip_is_blocked(ip);
    }
    if is_numeric_ipv4_like(h_nodot) {
        return false;
    }
    if host_is_allowlisted(h_nodot, allow_private_hosts) {
        return true;
    }
    if is_reserved_local_host(h_nodot) {
        return false;
    }
    match (h_nodot, 80u16).to_socket_addrs() {
        Ok(iter) => resolved_ips_are_safe(iter.map(|sa| sa.ip())),
        Err(_) => false,
    }
}

/// Async fail-closed SSRF check.
///
/// Rejects empty or failed DNS resolution and applies the same `ip_is_blocked`
/// rule to literal and resolved addresses. Callers that intentionally delegate
/// DNS resolution to a trusted local proxy must skip local DNS lookup only for
/// non-literal external hostnames.
#[cfg(feature = "http-runtime")]
pub async fn check_host_safe_async<S: AsRef<str>>(host: &str, allow_private_hosts: &[S]) -> bool {
    let h = host.trim().trim_matches(['[', ']']);
    if host_has_forbidden_chars(h) {
        return false;
    }
    let h_nodot = h.trim_end_matches('.');
    if h_nodot.is_empty() {
        return false;
    }
    if let Ok(ip) = h_nodot.parse::<IpAddr>() {
        return !ip_is_blocked(ip);
    }
    if is_numeric_ipv4_like(h_nodot) {
        return false;
    }
    if host_is_allowlisted(h_nodot, allow_private_hosts) {
        return true;
    }
    if is_reserved_local_host(h_nodot) {
        return false;
    }
    match tokio::net::lookup_host((h_nodot, 80u16)).await {
        Ok(iter) => resolved_ips_are_safe(iter.map(|sa| sa.ip())),
        Err(_) => false,
    }
}

// ═══════════════════════════════════════════════════════
//  Fetch admission, asset classification & bot/login/SPA guards
// ═══════════════════════════════════════════════════════

pub const NO_TEXT_DOMAINS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "twitter.com",
    "x.com",
    "facebook.com",
    "instagram.com",
    "tiktok.com",
    "linkedin.com",
    "discord.com",
];

pub const SPA_DOMAINS: &[&str] = &[
    "feishu.cn",
    "open.feishu.cn",
    "larksuite.com",
    "notion.so",
    "notion.site",
    "yuque.com",
    "docs.google.com",
    "airtable.com",
    "figma.com",
    "miro.com",
    "app.slack.com",
    "web.telegram.org",
    "trello.com",
    "canva.com",
    "v0.dev",
    "volcengine.com",
];

const TEXT_ASSET_EXTS: &[&str] = &[
    ".svg",
    ".xml",
    ".json",
    ".yaml",
    ".yml",
    ".toml",
    ".ini",
    ".cfg",
    ".conf",
    ".csv",
    ".tsv",
    ".md",
    ".rst",
    ".css",
    ".scss",
    ".less",
    ".js",
    ".mjs",
    ".cjs",
    ".ts",
    ".tsx",
    ".jsx",
    ".py",
    ".rb",
    ".go",
    ".rs",
    ".java",
    ".kt",
    ".c",
    ".h",
    ".cpp",
    ".hpp",
    ".cc",
    ".cs",
    ".php",
    ".swift",
    ".scala",
    ".sh",
    ".bash",
    ".zsh",
    ".sql",
    ".lua",
    ".pl",
    ".r",
    ".patch",
    ".diff",
    ".gradle",
    ".properties",
    ".tf",
];

const BINARY_MEDIA_EXTS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".gif", ".mp4", ".mp3", ".zip", ".tar", ".gz", ".exe",
];

pub fn fetch_skip_entry<S: AsRef<str>>(url: &str, extra_skip: &[S]) -> Option<String> {
    if let Some(hit) = blocked_url(url, NO_TEXT_DOMAINS) {
        return Some(hit);
    }
    blocked_url(url, extra_skip)
}

pub fn is_text_asset_ct(ct: &str) -> bool {
    let ct = ct.to_ascii_lowercase();
    if ct.contains("html") {
        return false;
    }
    if ct.starts_with("text/") {
        return !ct.contains("plain");
    }
    [
        "image/svg",
        "+xml",
        "+json",
        "application/json",
        "application/xml",
        "application/javascript",
        "application/x-yaml",
        "application/x-yml",
        "application/toml",
    ]
    .iter()
    .any(|m| ct.contains(m))
}

pub fn looks_like_text_asset(url: &str) -> bool {
    let Ok(parsed) = pyurl::urlsplit(url, "") else {
        return false;
    };
    let path = parsed.path;
    let last_seg = path.rsplit('/').next().unwrap_or("");
    let Some(dot) = last_seg.rfind('.') else {
        return false;
    };
    if dot == 0 {
        return false;
    }
    let ext = last_seg[dot..].to_ascii_lowercase();
    TEXT_ASSET_EXTS.contains(&ext.as_str())
}

pub fn is_binary_media_url(url: &str) -> bool {
    let Ok(parsed) = pyurl::urlsplit(url, "") else {
        return false;
    };
    let lower = parsed.path.to_ascii_lowercase();
    BINARY_MEDIA_EXTS.iter().any(|ext| lower.ends_with(ext))
}

pub fn is_known_spa_domain(url: &str) -> bool {
    let Ok(parsed) = pyurl::urlsplit(url, "") else {
        return false;
    };
    let host = parsed.netloc.to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    SPA_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Rewrite arXiv wrappers (`alphaxiv.org`, `arxiv-vanity.com`) and GitLab/Bitbucket
/// blob URLs to canonical raw/arxiv URLs.
pub fn normalize_code_hosting_url(url: &str) -> String {
    let clean = url.split('#').next().unwrap_or(url);
    let trimmed = clean.trim();

    // arXiv wrapper sites -> canonical arxiv.org
    if let Some(after) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        let after_www = after.strip_prefix("www.").unwrap_or(after);
        for host in ["alphaxiv.org", "arxiv-vanity.com"] {
            if let Some(rest) = after_www.strip_prefix(host) {
                if let Some(path) = rest.strip_prefix('/') {
                    let parts: Vec<&str> = path.split('/').collect();
                    if parts.len() == 2 {
                        let path_type = parts[0];
                        let paper_id = parts[1];
                        if matches!(path_type, "abs" | "pdf" | "html" | "overview" | "resources")
                            && is_arxiv_modern_id(paper_id)
                        {
                            let mapped = if matches!(path_type, "overview" | "resources") {
                                "abs"
                            } else {
                                path_type
                            };
                            return format!("https://arxiv.org/{mapped}/{paper_id}");
                        }
                    }
                }
            }
        }
    }

    // GitLab: https://<host-with-gitlab>/<group>/<repo>/-/blob/<rest>
    if let Some(idx) = clean.find("/-/blob/") {
        let base = &clean[..idx];
        let rest = &clean[idx + "/-/blob/".len()..];
        if let Ok(parsed) = pyurl::urlsplit(base, "") {
            if matches!(parsed.scheme.as_str(), "http" | "https")
                && parsed.netloc.to_ascii_lowercase().contains("gitlab")
                && parsed.path.len() > 1
                && !rest.is_empty()
            {
                let rest_no_q = rest.split('?').next().unwrap_or(rest);
                return format!("{base}/-/raw/{rest_no_q}");
            }
        }
    }

    // Bitbucket: https://bitbucket.org/<owner>/<repo>/src/<rest>
    if let Some(after) = clean
        .strip_prefix("https://bitbucket.org/")
        .or_else(|| clean.strip_prefix("http://bitbucket.org/"))
    {
        let scheme = if clean.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let parts: Vec<&str> = after.splitn(4, '/').collect();
        if parts.len() == 4
            && !parts[0].is_empty()
            && !parts[1].is_empty()
            && parts[2] == "src"
            && !parts[3].is_empty()
        {
            let rest_no_q = parts[3].split('?').next().unwrap_or(parts[3]);
            return format!(
                "{scheme}://bitbucket.org/{}/{}/raw/{rest_no_q}",
                parts[0], parts[1]
            );
        }
    }

    url.to_string()
}

fn is_arxiv_modern_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 9 || bytes[4] != b'.' {
        return false;
    }
    if !bytes[..4].iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let after_dot = &s[5..];
    let digits_end = after_dot
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after_dot.len());
    if !(4..=5).contains(&digits_end) {
        return false;
    }
    let tail = &after_dot[digits_end..];
    if tail.is_empty() {
        return true;
    }
    let Some(v) = tail.strip_prefix('v') else {
        return false;
    };
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
}

const BOT_HTML_INDICATORS: &[&str] = &[
    "probe.js",
    "/challenge",
    "captcha",
    "cf-browser-verification",
    "just a moment",
    "checking your browser",
    "ddos-guard",
    "_cf_chl",
    "cf_chl_opt",
    "turnstile",
    "bot detection",
    "security check",
    "security verification",
    "please wait",
    "verify you are human",
    "access denied",
    "attention required",
    "enable javascript and cookies",
    "ray id:",
    "performance &amp; security by",
    "performance & security by cloudflare",
    "checking if the site connection is secure",
    "not a robot",
    "verifying that you are",
    "正在进行安全验证",
    "验证您不是自动程序",
    "安全服务防护",
    "人机验证",
    "正在检查您的浏览器",
    "正在检查浏览器",
];

const BOT_TEXT_PATTERNS: &[&str] = &[
    "ray id:",
    "security verification",
    "verify you are human",
    "checking your browser",
    "please complete the security check",
    "enable javascript and cookies",
    "checking if the site connection is secure",
    "this process is automatic",
    "performance & security by cloudflare",
    "performance and security by cloudflare",
    "attention required",
    "ddos protection by",
    "just a moment",
    "access denied",
    "cf-browser-verification",
    "not a robot",
    "verifying that you are",
    "verify that you",
    "javascript is disabled",
    "enable javascript",
    "requires javascript",
    "required part of this site",
    "does not redirect automatically",
    "正在进行安全验证",
    "安全验证",
    "验证您不是自动程序",
    "安全检查",
    "请完成安全验证",
    "请稍候",
    "正在检查您的浏览器",
    "正在检查浏览器",
    "安全服务防护",
    "ddos防护",
    "人机验证",
];

const LOGIN_WALL_PATTERNS: &[&str] = &[
    "ssosv.",
    "sson/login",
    "/sso/web/auth",
    "passport.",
    "accounts.google",
    "sso.auth.fe",
    "qr code login",
    "code_challenge",
    "get('client_id')",
    "localstorage.getitem('_username')",
    "forgot password",
    "login center",
    "sign in to continue",
    "log in to continue",
    "please log in",
    "please sign in",
    "忘记密码",
    "二维码登录",
    "扫码登录",
    "登录您的账号",
    "请先登录",
    "账号登录",
    "密码登录",
    "登录后查看",
];

fn extract_body_inner(html: &str) -> Option<&str> {
    // ASCII-only lowercasing preserves byte offsets 1:1 even on multi-byte
    // Unicode characters like Turkish `İ` whose full lowercase changes byte length.
    let lower = html.to_ascii_lowercase();
    let start_tag = lower.find("<body")?;
    let after_open = html[start_tag..].find('>')? + start_tag + 1;
    let end_rel = lower[after_open..].find("</body>")?;
    Some(&html[after_open..after_open + end_rel])
}

fn prefix_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

pub fn is_bot_protection_html(html_text: &str) -> bool {
    if html_text.is_empty() {
        return false;
    }
    let lower = prefix_chars(html_text, 51_200).to_lowercase();
    let matched = BOT_HTML_INDICATORS
        .iter()
        .filter(|s| lower.contains(**s))
        .count();
    let body = extract_body_inner(html_text).map(str::trim);
    if matched >= 1 {
        let Some(body_str) = body else {
            return true;
        };
        let body_chars = body_str.chars().count();
        if body_chars < 200 {
            return true;
        }
        if matched >= 2 && body_chars < 3000 {
            return true;
        }
    }
    if let Some(body_str) = body {
        if body_str.chars().count() < 30 && lower.contains("<script") {
            return true;
        }
    }
    false
}

pub fn is_bot_extracted_text(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > 600 {
        return false;
    }
    let lower = text.to_lowercase();
    BOT_TEXT_PATTERNS.iter().any(|p| lower.contains(*p))
}

pub fn looks_like_login_wall(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let stripped = text.trim();
    let len = stripped.chars().count();
    if len == 0 || len > 4000 {
        return false;
    }
    let lower = stripped.to_lowercase();
    let hits = LOGIN_WALL_PATTERNS
        .iter()
        .filter(|p| lower.contains(**p))
        .count();
    if hits == 0 {
        return false;
    }
    len <= 600 || hits >= 2
}

// ═══════════════════════════════════════════════════════
//  Safety Policy & Fetch Preflight
// ═══════════════════════════════════════════════════════

#[derive(Debug, Clone)]
pub struct SafetyPolicy {
    pub block_private_addresses: bool,
    pub allow_private_hosts: Vec<String>,
    pub skip_domains: Vec<String>,
    pub fetch_skip_domains: Vec<String>,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            block_private_addresses: true,
            allow_private_hosts: Vec::new(),
            skip_domains: Vec::new(),
            fetch_skip_domains: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRefusal {
    pub reason: String,
    pub detail: String,
}

/// Parse and validate an HTTP(S) target URL with the WHATWG `reqwest::Url` parser
/// after unconditionally rejecting ASCII control characters and backslashes in the
/// raw URL authority.
#[cfg(feature = "http-runtime")]
pub(crate) fn parse_http_url_strict(url: &str) -> Result<reqwest::Url, FetchRefusal> {
    if let Err(Indeterminate(msg)) = validate_url_authority_and_controls(url) {
        return Err(FetchRefusal {
            reason: "bad_url".into(),
            detail: format!("Invalid URL syntax ({msg})."),
        });
    }
    let trimmed = url.trim_matches(' ');
    if let Some((_, after_scheme)) = trimmed.split_once("://") {
        let raw_authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if raw_authority.is_empty() {
            return Err(FetchRefusal {
                reason: "bad_url".into(),
                detail: "URL has no host component.".into(),
            });
        }
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| FetchRefusal {
        reason: "bad_url".into(),
        detail: "Invalid URL syntax.".into(),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchRefusal {
            reason: "bad_scheme".into(),
            detail: format!("Not an HTTP(S) URL (scheme={}).", parsed.scheme()),
        });
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(FetchRefusal {
            reason: "bad_url".into(),
            detail: "URL has no host component.".into(),
        });
    }
    Ok(parsed)
}

/// Validate a WHATWG-parsed `reqwest::Url`'s target host against SSRF rules.
///
/// When `trust_proxy_dns` is `true`, local DNS lookup is skipped ONLY for
/// non-literal external hostnames; literal private/loopback/link-local/metadata IPs
/// and reserved local hostnames (`localhost`, `.local`, `.internal`, etc.) are
/// ALWAYS rejected unconditionally.
#[cfg(feature = "http-runtime")]
pub(crate) async fn check_url_host_safe_async<S: AsRef<str>>(
    parsed: &reqwest::Url,
    allow_private_hosts: &[S],
    trust_proxy_dns: bool,
) -> bool {
    let Some(raw_host) = parsed.host_str() else {
        return false;
    };
    let h = raw_host.trim().trim_matches(['[', ']']);
    if host_has_forbidden_chars(h) {
        return false;
    }
    let h_nodot = h.trim_end_matches('.');
    if h_nodot.is_empty() {
        return false;
    }
    if let Ok(ip) = h_nodot.parse::<IpAddr>() {
        return !ip_is_blocked(ip);
    }
    if is_numeric_ipv4_like(h_nodot) {
        return false;
    }
    if trust_proxy_dns {
        return !is_reserved_local_host(h_nodot);
    }
    if host_is_allowlisted(h_nodot, allow_private_hosts) {
        return true;
    }
    if is_reserved_local_host(h_nodot) {
        return false;
    }
    match tokio::net::lookup_host((h_nodot, 80u16)).await {
        Ok(iter) => resolved_ips_are_safe(iter.map(|sa| sa.ip())),
        Err(_) => false,
    }
}

#[cfg(feature = "http-runtime")]
fn host_is_immediately_ssrf_blocked<S: AsRef<str>>(
    parsed: &reqwest::Url,
    allow_private_hosts: &[S],
    trust_proxy_dns: bool,
) -> bool {
    let Some(raw_host) = parsed.host_str() else {
        return true;
    };
    let h = raw_host.trim().trim_matches(['[', ']']);
    if host_has_forbidden_chars(h) {
        return true;
    }
    let h_nodot = h.trim_end_matches('.');
    if h_nodot.is_empty() {
        return true;
    }
    if let Ok(ip) = h_nodot.parse::<IpAddr>() {
        return ip_is_blocked(ip);
    }
    if is_numeric_ipv4_like(h_nodot) {
        return true;
    }
    if trust_proxy_dns {
        return is_reserved_local_host(h_nodot);
    }
    !host_is_allowlisted(h_nodot, allow_private_hosts) && is_reserved_local_host(h_nodot)
}

#[cfg(feature = "http-runtime")]
pub async fn check_url_fetchable_async(
    url: &str,
    policy: &SafetyPolicy,
    trust_proxy_dns: bool,
) -> Result<(), FetchRefusal> {
    let parsed = parse_http_url_strict(url)?;
    let canonical_url = parsed.as_str();
    if let Some(entry) = blocked_url(url, &policy.skip_domains)
        .or_else(|| blocked_url(canonical_url, &policy.skip_domains))
    {
        return Err(FetchRefusal {
            reason: "skip_domain".into(),
            detail: format!(
                "URL is on the search.skip_domains blocklist (entry '{entry}'). Remove that entry to fetch it."
            ),
        });
    }
    if policy.block_private_addresses
        && host_is_immediately_ssrf_blocked(&parsed, &policy.allow_private_hosts, trust_proxy_dns)
    {
        let host = parsed.host_str().unwrap_or_default();
        return Err(FetchRefusal {
            reason: "ssrf_blocked".into(),
            detail: format!(
                "Blocked by the SSRF guard: host '{host}' resolves to a private / loopback / reserved address or could not be resolved."
            ),
        });
    }
    if let Some(entry) = fetch_skip_entry(url, &policy.fetch_skip_domains)
        .or_else(|| fetch_skip_entry(canonical_url, &policy.fetch_skip_domains))
    {
        return Err(FetchRefusal {
            reason: "fetch_skip".into(),
            detail: format!(
                "Entry '{entry}' is a fetch-quality skip: its pages yield no useful text to an anonymous fetch. It is not a source ban."
            ),
        });
    }
    if policy.block_private_addresses
        && !check_url_host_safe_async(&parsed, &policy.allow_private_hosts, trust_proxy_dns).await
    {
        let host = parsed.host_str().unwrap_or_default();
        return Err(FetchRefusal {
            reason: "ssrf_blocked".into(),
            detail: format!(
                "Blocked by the SSRF guard: host '{host}' resolves to a private / loopback / reserved address or could not be resolved."
            ),
        });
    }
    if is_binary_media_url(canonical_url) {
        return Err(FetchRefusal {
            reason: "binary_media".into(),
            detail: "URL points at binary media that carries no extractable text.".into(),
        });
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════
//  Domain Circuit Breaker
// ═══════════════════════════════════════════════════════

#[derive(Debug, Clone)]
struct CircuitState {
    fails: usize,
    first_fail: Instant,
    tripped_at: Option<Instant>,
}

pub struct DomainCircuitBreaker {
    fail_threshold: usize,
    cooldown: Duration,
    window: Duration,
    domains: Mutex<HashMap<String, CircuitState>>,
}

impl Default for DomainCircuitBreaker {
    fn default() -> Self {
        Self::new(5, Duration::from_secs(120), Duration::from_secs(120))
    }
}

impl DomainCircuitBreaker {
    pub fn new(fail_threshold: usize, cooldown: Duration, window: Duration) -> Self {
        Self {
            fail_threshold,
            cooldown,
            window,
            domains: Mutex::new(HashMap::new()),
        }
    }

    fn domain_of(url: &str) -> String {
        pyurl::urlsplit(url, "")
            .map(|s| s.netloc.to_ascii_lowercase())
            .unwrap_or_default()
    }

    pub fn is_open(&self, url: &str) -> bool {
        let domain = Self::domain_of(url);
        if domain.is_empty() {
            return false;
        }
        let mut guard = self.domains.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get(&domain) {
            if let Some(tripped) = state.tripped_at {
                if tripped.elapsed() > self.cooldown {
                    guard.remove(&domain);
                    return false;
                }
                return true;
            }
        }
        false
    }

    pub fn record_failure(&self, url: &str) {
        let domain = Self::domain_of(url);
        if domain.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut guard = self.domains.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(domain).or_insert(CircuitState {
            fails: 0,
            first_fail: now,
            tripped_at: None,
        });
        if now.duration_since(entry.first_fail) > self.window {
            entry.fails = 1;
            entry.first_fail = now;
            entry.tripped_at = None;
            return;
        }
        entry.fails += 1;
        if entry.fails >= self.fail_threshold && entry.tripped_at.is_none() {
            entry.tripped_at = Some(now);
        }
    }

    pub fn record_success(&self, url: &str) {
        let domain = Self::domain_of(url);
        if domain.is_empty() {
            return;
        }
        let mut guard = self.domains.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&domain);
    }

    pub fn open_domains(&self) -> HashMap<String, u64> {
        let mut guard = self.domains.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = HashMap::new();
        let mut expired = Vec::new();
        for (domain, state) in guard.iter() {
            if let Some(tripped) = state.tripped_at {
                let elapsed = tripped.elapsed();
                if elapsed <= self.cooldown {
                    out.insert(domain.clone(), (self.cooldown - elapsed).as_secs());
                } else {
                    expired.push(domain.clone());
                }
            }
        }
        for d in expired {
            guard.remove(&d);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocklist_matches_hosts_ports_paths_and_wildcards() {
        let rules = ["example.com/private/*", "blocked.org:8443", "*/admin/**"];
        assert_eq!(
            blocked_url("https://sub.example.com/private/doc", &rules).as_deref(),
            Some("example.com/private/*")
        );
        assert_eq!(blocked_url("https://example.com/public/doc", &rules), None);
        assert_eq!(
            blocked_url("https://blocked.org:8443/a", &rules).as_deref(),
            Some("blocked.org:8443")
        );
        assert_eq!(blocked_url("https://blocked.org/a", &rules), None);
        assert_eq!(
            blocked_url("https://any.test/admin/users/1", &rules).as_deref(),
            Some("*/admin/**")
        );
        // Path traversal fails closed
        assert_eq!(
            blocked_url("https://example.com/public/../private/x", &rules).as_deref(),
            Some("example.com/private/*")
        );
        // Trailing slash requires separator
        let slash_rules = ["example.com/api/*/"];
        assert_eq!(
            blocked_url("https://example.com/api/v1/", &slash_rules).as_deref(),
            Some("example.com/api/*/")
        );
        assert_eq!(
            blocked_url("https://example.com/api/v1/users", &slash_rules).as_deref(),
            Some("example.com/api/*/")
        );
        assert_eq!(
            blocked_url("https://example.com/api/v1", &slash_rules),
            None
        );
    }

    #[test]
    fn blocklist_fails_closed_on_ambiguous_urls_and_numeric_ips() {
        let rules = ["example.com"];
        assert!(blocked_url("http://0177.0.0.1/", &rules)
            .unwrap()
            .contains("indeterminate"));
        assert!(blocked_url("http://2130706433/", &rules)
            .unwrap()
            .contains("indeterminate"));
        assert!(blocked_url("http://example.com\\@evil.com/", &rules)
            .unwrap()
            .contains("indeterminate"));
        assert!(valid_blocklist_entry("example.com/path"));
        assert!(!valid_blocklist_entry("*"));
        assert!(!valid_blocklist_entry("*.example.com"));
        assert!(same_blocklist_entry(
            "https://Example.COM/foo",
            "example.com/foo"
        ));
        assert!(!same_blocklist_entry("example.com:8080", "example.com"));
    }

    #[test]
    fn ssrf_blocks_private_loopback_metadata_and_allows_public() {
        assert!(ip_str_is_blocked("127.0.0.1"));
        assert!(ip_str_is_blocked("10.0.0.1"));
        assert!(ip_str_is_blocked("172.16.5.1"));
        assert!(ip_str_is_blocked("192.168.1.1"));
        assert!(ip_str_is_blocked("169.254.169.254"));
        assert!(ip_str_is_blocked("100.64.0.1"));
        assert!(ip_str_is_blocked("::1"));
        assert!(ip_str_is_blocked("fc00::1"));
        assert!(ip_str_is_blocked("fe80::1"));
        assert!(ip_str_is_blocked("::ffff:127.0.0.1"));
        assert!(!ip_str_is_blocked("8.8.8.8"));
        assert!(!ip_str_is_blocked("1.1.1.1"));
        assert!(!ip_str_is_blocked("2606:4700:4700::1111"));
        assert!(is_teredo_str("2001::82d3:f96"));
        assert!(!is_teredo_str("2606:4700:4700::1111"));

        // Allowlist matches dot boundary, never bare IP
        let allow = ["internal.corp".to_string()];
        assert!(host_is_allowlisted("api.internal.corp", &allow));
        assert!(!host_is_allowlisted("evil-internal.corp", &allow));
        assert!(!check_host_safe_sync(
            "127.0.0.1",
            &["127.0.0.1".to_string()]
        ));
    }

    #[test]
    fn ssrf_blocks_embedded_ipv4_and_teredo_literally_and_when_resolved() {
        let no_allow: [&str; 0] = [];
        for blocked in [
            "64:ff9b::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "64:ff9b:1::8.8.8.8",
            "2002:7f00:0001::1",
            "2002:0a00:0001::1",
            "2002:a9fe:a9fe::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "::ffff:127.0.0.1",
            "::ffff:0:127.0.0.1",
            "::ffff:0:8.8.8.8",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                ip_str_is_blocked(blocked),
                "expected literal block: {blocked}"
            );
            assert!(
                !check_host_safe_sync(blocked, &no_allow),
                "expected sync check block: {blocked}"
            );
            assert!(
                !resolved_ips_are_safe([ip]),
                "expected resolved block: {blocked}"
            );
        }

        let public_ip: IpAddr = "93.184.216.34".parse().unwrap();
        let teredo_ip: IpAddr = "2001:0000:4136:e378:8000:63bf:3fff:fdd2".parse().unwrap();
        assert!(!resolved_ips_are_safe([public_ip, teredo_ip]));

        for allowed in [
            "64:ff9b::8.8.8.8",
            "2002:0808:0808::1",
            "::ffff:8.8.8.8",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(
                !ip_str_is_blocked(allowed),
                "expected literal allow: {allowed}"
            );
            assert!(
                check_host_safe_sync(allowed, &no_allow),
                "expected sync check allow: {allowed}"
            );
            assert!(
                resolved_ips_are_safe([ip]),
                "expected resolved allow: {allowed}"
            );
        }
    }

    #[test]
    fn ip_str_is_blocked_fails_closed_on_unparseable_and_covers_special_ranges() {
        for bad in ["", "   ", "not-an-ip", "127.0.0.1%eth0", "0177.0.0.1", "[]"] {
            assert!(
                ip_str_is_blocked(bad),
                "expected fail-closed block for unparseable input {bad:?}"
            );
        }
        for blocked in ["0.1.2.3", "198.18.0.1", "240.0.0.1", "2001:10::1"] {
            assert!(ip_str_is_blocked(blocked), "expected block for {blocked}");
        }
    }

    #[test]
    fn ssrf_fails_closed_on_empty_or_unresolvable_dns_sync() {
        let no_allow: [&str; 0] = [];
        assert!(!resolved_ips_are_safe(std::iter::empty()));
        assert!(!check_host_safe_sync("nonexistent.invalid", &no_allow));
    }

    #[cfg(feature = "http-runtime")]
    #[tokio::test]
    async fn ssrf_fails_closed_on_unresolvable_dns_async_unless_proxy_dns_trusted() {
        let no_allow: [&str; 0] = [];
        assert!(!check_host_safe_async("nonexistent.invalid", &no_allow).await);
        assert!(!check_host_safe_async("2001:0000:4136:e378:8000:63bf:3fff:fdd2", &no_allow).await);
        assert!(!check_host_safe_async("64:ff9b::127.0.0.1", &no_allow).await);
        assert!(!check_host_safe_async("2002:7f00:0001::1", &no_allow).await);
        assert!(check_host_safe_async("64:ff9b::8.8.8.8", &no_allow).await);

        let policy = SafetyPolicy::default();
        let blocked = check_url_fetchable_async("https://nonexistent.invalid/doc", &policy, false)
            .await
            .unwrap_err();
        assert_eq!(blocked.reason, "ssrf_blocked");
        assert!(
            check_url_fetchable_async("https://nonexistent.invalid/doc", &policy, true)
                .await
                .is_ok()
        );
    }

    #[test]
    fn blocked_url_unconditionally_rejects_backslash_and_control_chars_even_with_empty_rules() {
        let empty: [&str; 0] = [];
        for bad in [
            "http://127.0.0.1\\@8.8.8.8/",
            "https://169.254.169.254\\@example.com/latest/meta-data/",
            "http://127.0.0.1\r\n@8.8.8.8/",
            "http://127.0.0.1\t@8.8.8.8/",
            "http://127.0.0.1\x00@8.8.8.8/",
            "http://127.0.0.1\x7f@8.8.8.8/",
            "http:\\\\127.0.0.1/",
            "http:/\\127.0.0.1/",
        ] {
            let hit = blocked_url(bad, &empty);
            assert!(
                hit.as_deref().is_some_and(|s| s.contains("indeterminate")),
                "expected indeterminate rejection for {bad:?} with empty rules, got {hit:?}"
            );
        }
        assert_eq!(blocked_url("https://example.com/ok", &empty), None);
        assert_eq!(blocked_url("http://127.0.0.1/", &empty), None);
    }

    #[cfg(feature = "http-runtime")]
    #[tokio::test]
    async fn trust_proxy_dns_still_rejects_literal_private_ips_local_hosts_and_backslash_urls() {
        let policy = SafetyPolicy::default();
        for ssrf_target in [
            "http://127.0.0.1:15000/api",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/admin",
            "http://[::1]:8080/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://0177.0.0.1/",
            "http://2130706433/",
            "http://localhost:15000/",
            "http://sub.localhost/",
            "http://localhost./",
            "http://printer.local/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://service.internal/",
            "http://router.home.arpa/",
        ] {
            let err = check_url_fetchable_async(ssrf_target, &policy, true)
                .await
                .unwrap_err();
            assert_eq!(
                err.reason, "ssrf_blocked",
                "expected ssrf_blocked under trust_proxy_dns for {ssrf_target}, got {err:?}"
            );
        }

        // Backslash and control-char authority differentials must be rejected before host check
        for bad_target in [
            "http://127.0.0.1\\@8.8.8.8/",
            "http://127.0.0.1\r\n@8.8.8.8/",
            "http://127.0.0.1\t@8.8.8.8/",
        ] {
            for trust in [false, true] {
                let err = check_url_fetchable_async(bad_target, &policy, trust)
                    .await
                    .unwrap_err();
                assert_eq!(
                    err.reason, "bad_url",
                    "expected bad_url for {bad_target:?} (trust_proxy_dns={trust}), got {err:?}"
                );
            }
        }

        // Public literal IP and non-literal external hostname remain allowed under trust_proxy_dns
        assert!(
            check_url_fetchable_async("https://8.8.8.8/dns-query", &policy, true)
                .await
                .is_ok()
        );
        assert!(
            check_url_fetchable_async("https://en.wikipedia.org/wiki/Rust", &policy, true)
                .await
                .is_ok()
        );
    }

    #[test]
    fn code_hosting_and_bot_detection_work() {
        assert_eq!(
            normalize_code_hosting_url("https://alphaxiv.org/overview/2301.07041"),
            "https://arxiv.org/abs/2301.07041"
        );
        assert_eq!(
            normalize_code_hosting_url("https://gitlab.com/org/repo/-/blob/main/src/lib.rs?ref=1"),
            "https://gitlab.com/org/repo/-/raw/main/src/lib.rs"
        );
        assert_eq!(
            normalize_code_hosting_url("https://bitbucket.org/org/repo/src/main/README.md"),
            "https://bitbucket.org/org/repo/raw/main/README.md"
        );
        assert!(is_bot_protection_html(
            "<html><body>Just a moment... Checking your browser</body></html>"
        ));
        assert!(is_bot_extracted_text(
            "Ray ID: abc123 - Checking your browser"
        ));
        assert!(looks_like_login_wall("Please sign in to continue"));
        assert!(!looks_like_login_wall(&"real article content ".repeat(300)));
        assert!(looks_like_text_asset("https://example.com/app/main.rs"));
        assert!(!looks_like_text_asset("https://example.com/page.html"));
    }
}
