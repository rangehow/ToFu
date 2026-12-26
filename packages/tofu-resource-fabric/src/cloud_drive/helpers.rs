use super::types::{CloudDriveEntry, CloudDriveError, CloudDriveReadResult};
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use url::{Host, Url};

pub(super) const MAX_PREVIEW_BINARY_SNIFF: usize = 8192;

// ═══════════════════════════════════════════════════════════════════════════
// Pure path, encoding, cryptographic & XML helpers
// ═══════════════════════════════════════════════════════════════════════════

pub fn normalize_remote_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return Ok("/".into());
    }
    let stripped = trimmed.split_once("://").map_or(trimmed, |(_, rest)| {
        rest.split_once('/').map_or("", |(_, p)| p)
    });
    let mut parts = Vec::new();
    for seg in stripped.split(['/', '\\']) {
        let s = seg.trim();
        if s.is_empty() || s == "." {
            continue;
        }
        if s == ".." {
            return Err("Cloud drive path must not contain '..' segments.".into());
        }
        if s.chars().any(char::is_control) {
            return Err("Cloud drive path must not contain control characters.".into());
        }
        parts.push(s);
    }
    if parts.is_empty() {
        Ok("/".into())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

pub fn split_remote_path(raw: &str) -> Result<Vec<String>, String> {
    let norm = normalize_remote_path(raw)?;
    if norm == "/" {
        Ok(Vec::new())
    } else {
        Ok(norm
            .trim_start_matches('/')
            .split('/')
            .map(ToOwned::to_owned)
            .collect())
    }
}

pub(super) fn join_remote_path(parent: &str, name: &str) -> String {
    let clean_name = name.trim_matches('/');
    if parent == "/" || parent.is_empty() {
        format!("/{clean_name}")
    } else {
        format!("{}/{clean_name}", parent.trim_end_matches('/'))
    }
}

pub(super) fn clean_secret_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(super) fn strip_cookie_prefix(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s
        .strip_prefix("Cookie:")
        .or_else(|| s.strip_prefix("cookie:"))
    {
        s = rest.trim();
    }
    s.replace(['\r', '\n'], "")
}

pub(super) fn strip_bearer_prefix(raw: &str) -> String {
    let s = raw.trim();
    if let Some(rest) = s
        .strip_prefix("Bearer ")
        .or_else(|| s.strip_prefix("bearer "))
    {
        rest.trim().to_owned()
    } else {
        s.to_owned()
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

/// Lowercase hex SHA-256 digest (re-exported from `tofu-bytes-util`).
pub use tofu_bytes_util::sha256_hex;

/// Standard RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        k[..32].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Pure RFC 1321 MD5 (used for Baidu Netdisk `block_list` and Quark rapid upload).
pub use tofu_bytes_util::md5_hex;

/// Pure FIPS 180-4 SHA-1 (used for Quark Drive rapid-upload hash check).
pub fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest;
    format!("{:x}", sha1::Sha1::digest(data))
}

/// Convert Unix epoch seconds to `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` (UTC).
pub fn sigv4_timestamps(now_secs: i64) -> (String, String) {
    let (year, month, day, hour, min, sec) = tofu_bytes_util::civil::utc_ymdhms(now_secs.max(0));
    let date = format!("{year:04}{month:02}{day:02}");
    let full = format!("{date}T{hour:02}{min:02}{sec:02}Z");
    (date, full)
}

/// Format Unix epoch seconds as an RFC 1123 / HTTP-date UTC string (e.g. `"Tue, 14 Nov 2023 22:13:20 GMT"`).
pub(super) fn format_http_date_rfc1123(now_secs: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let clamped = now_secs.max(0);
    let (year, month, day, hour, min, sec) = tofu_bytes_util::civil::utc_ymdhms(clamped);
    let days = clamped / 86_400;
    let wday = WEEKDAYS[((days + 4).rem_euclid(7)) as usize];
    let mon = MONTHS[(month.saturating_sub(1) as usize).min(11)];
    format!("{wday}, {day:02} {mon} {year:04} {hour:02}:{min:02}:{sec:02} GMT")
}

/// Base64-encoded 128-bit MD5 digest (RFC 1864 `Content-MD5` header for OSS/S3).
pub(super) fn md5_base64(data: &[u8]) -> String {
    let hex = md5_hex(data);
    let raw = hex::decode(&hex).unwrap_or_default();
    base64::engine::general_purpose::STANDARD.encode(raw)
}

pub(super) fn host_matches_suffix(host: &str, suffix: &str) -> bool {
    let h = host.trim_end_matches('.');
    let s = suffix.trim_end_matches('.');
    h.eq_ignore_ascii_case(s)
        || (h.len() > s.len()
            && h.as_bytes()[h.len() - s.len() - 1] == b'.'
            && h[h.len() - s.len()..].eq_ignore_ascii_case(s))
}

fn is_forbidden_transfer_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || (a == 100 && (b & 0xc0) == 64) // RFC 6598 CGNAT
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_forbidden_transfer_ip(IpAddr::V4(v4)))
        }
    }
}

/// Validate an upstream-supplied transfer URL (download or presigned upload)
/// before sending requests or forwarding credentials. Enforces HTTPS, forbids
/// URL userinfo and local/private/link-local targets (SSRF prevention), and
/// verifies approved provider domain suffixes when supplied.
pub(super) fn validate_upstream_transfer_url(
    raw_url: &str,
    allowed_host_suffixes: &[&str],
    context: &str,
) -> Result<Url, CloudDriveError> {
    let parsed = Url::parse(raw_url.trim()).map_err(|_| CloudDriveError::Upstream {
        status: None,
        message: format!("{context} returned an invalid URL."),
    })?;
    if parsed.scheme() != "https" {
        return Err(CloudDriveError::Upstream {
            status: None,
            message: format!("{context} returned a non-HTTPS transfer URL."),
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CloudDriveError::Upstream {
            status: None,
            message: format!("{context} returned a URL containing embedded credentials."),
        });
    }
    match parsed.host() {
        Some(Host::Domain(domain)) => {
            let trimmed = domain.trim_end_matches('.');
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("localhost")
                || host_matches_suffix(trimmed, "localhost")
                || host_matches_suffix(trimmed, "local")
                || host_matches_suffix(trimmed, "internal")
                || trimmed.parse::<IpAddr>().is_ok()
            {
                return Err(CloudDriveError::Upstream {
                    status: None,
                    message: format!("{context} returned a forbidden internal transfer host."),
                });
            }
            if !allowed_host_suffixes.is_empty()
                && !allowed_host_suffixes
                    .iter()
                    .any(|suffix| host_matches_suffix(trimmed, suffix))
            {
                return Err(CloudDriveError::Upstream {
                    status: None,
                    message: format!("{context} returned an untrusted transfer host '{trimmed}'."),
                });
            }
        }
        Some(Host::Ipv4(v4)) => {
            if is_forbidden_transfer_ip(IpAddr::V4(v4)) || !allowed_host_suffixes.is_empty() {
                return Err(CloudDriveError::Upstream {
                    status: None,
                    message: format!("{context} returned a forbidden IP transfer host."),
                });
            }
        }
        Some(Host::Ipv6(v6)) => {
            if is_forbidden_transfer_ip(IpAddr::V6(v6)) || !allowed_host_suffixes.is_empty() {
                return Err(CloudDriveError::Upstream {
                    status: None,
                    message: format!("{context} returned a forbidden IP transfer host."),
                });
            }
        }
        None => {
            return Err(CloudDriveError::Upstream {
                status: None,
                message: format!("{context} returned a URL without a host."),
            });
        }
    }
    Ok(parsed)
}

/// Serialize a JSON payload for the `Dropbox-API-Arg` HTTP header, escaping all
/// non-ASCII codepoints as `\uXXXX` (including UTF-16 surrogate pairs) so HTTP
/// header encoding never fails on Unicode filenames.
pub(super) fn dropbox_api_arg_json(value: &Value) -> Result<String, CloudDriveError> {
    let raw = serde_json::to_string(value).map_err(|e| {
        CloudDriveError::InvalidInput(format!("Dropbox-API-Arg encode failed: {e}"))
    })?;
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if (ch as u32) < 0x80 {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(out)
}

pub fn percent_encode_uri(raw: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode_utf8(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn xml_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&entity[2..], 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                _ if entity.starts_with('#') => {
                    if let Ok(code) = entity[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

pub(super) fn tag_local_name(tag: &str) -> &str {
    let name = tag
        .split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .next()
        .unwrap_or("");
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

/// Extract inner bodies of every XML element whose local name matches `target`
/// (ignoring XML namespace prefixes such as `D:`, `d:`, `lp1:`).
pub fn xml_tag_blocks<'a>(xml: &'a str, target: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel_lt) = xml[i..].find('<') else {
            break;
        };
        let start_lt = i + rel_lt;
        let Some(rel_gt) = xml[start_lt..].find('>') else {
            break;
        };
        let end_gt = start_lt + rel_gt;
        let inner = xml[start_lt + 1..end_gt].trim();
        i = end_gt + 1;
        if inner.is_empty()
            || inner.starts_with('/')
            || inner.starts_with('?')
            || inner.starts_with('!')
        {
            continue;
        }
        let self_closing = inner.ends_with('/');
        if !tag_local_name(inner).eq_ignore_ascii_case(target) {
            continue;
        }
        if self_closing {
            out.push("");
            continue;
        }
        let content_start = i;
        let mut depth = 1usize;
        let mut scan = content_start;
        while scan < bytes.len() && depth > 0 {
            let Some(nlt) = xml[scan..].find('<') else {
                break;
            };
            let lt = scan + nlt;
            let Some(ngt) = xml[lt..].find('>') else {
                break;
            };
            let gt = lt + ngt;
            let t = xml[lt + 1..gt].trim();
            scan = gt + 1;
            if let Some(close_inner) = t.strip_prefix('/') {
                if tag_local_name(close_inner).eq_ignore_ascii_case(target) {
                    depth -= 1;
                    if depth == 0 {
                        out.push(&xml[content_start..lt]);
                        i = scan;
                        break;
                    }
                }
            } else if !t.starts_with('!')
                && !t.starts_with('?')
                && !t.ends_with('/')
                && tag_local_name(t).eq_ignore_ascii_case(target)
            {
                depth += 1;
            }
        }
    }
    out
}

pub fn xml_tag_text(xml: &str, target: &str) -> Option<String> {
    xml_tag_blocks(xml, target)
        .into_iter()
        .next()
        .map(|s| xml_unescape(s.trim()))
        .filter(|s| !s.is_empty())
}

pub(super) fn format_read_result(
    entry: CloudDriveEntry,
    bytes: &[u8],
    max_bytes: usize,
) -> CloudDriveReadResult {
    let total = bytes.len();
    let truncated = total > max_bytes;
    let slice = &bytes[..total.min(max_bytes)];
    let binary = slice.iter().take(MAX_PREVIEW_BINARY_SNIFF).any(|&b| b == 0);
    if binary {
        CloudDriveReadResult {
            entry,
            binary: true,
            size_bytes: total,
            truncated,
            content: None,
            raw_bytes: Some(slice.to_vec()),
        }
    } else {
        CloudDriveReadResult {
            entry,
            binary: false,
            size_bytes: total,
            truncated,
            content: Some(String::from_utf8_lossy(slice).into_owned()),
            raw_bytes: Some(slice.to_vec()),
        }
    }
}

pub(super) fn format_unix_ts(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    let secs = if ts > 1_000_000_000_000 {
        ts / 1000
    } else {
        ts
    };
    let (d, full) = sigv4_timestamps(secs);
    // YYYY-MM-DDTHH:MM:SSZ
    Some(format!(
        "{}-{}-{}T{}:{}:{}Z",
        &d[0..4],
        &d[4..6],
        &d[6..8],
        &full[9..11],
        &full[11..13],
        &full[13..15]
    ))
}

pub(super) fn parse_bearer_token(
    secret: Option<&str>,
    provider: &str,
) -> Result<String, CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth(format!("{provider} OAuth access token is required."))
    })?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"].as_str().filter(|s| !s.is_empty()) {
            return Ok(tok.to_owned());
        }
    }
    Ok(strip_bearer_prefix(&raw))
}
