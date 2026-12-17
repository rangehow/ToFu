use super::types::{CloudDriveEntry, CloudDriveError, CloudDriveReadResult};
use serde_json::Value;
use sha2::{Digest, Sha256};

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
    let secs = now_secs.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let date = format!("{year:04}{month:02}{day:02}");
    let full = format!("{date}T{hour:02}{min:02}{sec:02}Z");
    (date, full)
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
