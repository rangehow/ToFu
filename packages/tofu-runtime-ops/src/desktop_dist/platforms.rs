//! Pure-Rust platform detection, checksum parsing, and asset matching (`lib/desktop_dist/platforms.py`).

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use url::Url;

use crate::error::OpsResult;

/// Matches Python `urllib.parse.quote(s, safe="")` (RFC 3986 unreserved chars stay literal).
const QUOTE_SAFE_EMPTY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Faithful POSIX `fnmatch.fnmatch` (case-sensitive, `*` matches any char including `/` and `\n`).
pub fn fnmatch_match(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_rec(&n, &p)
}

fn fnmatch_rec(n: &[char], p: &[char]) -> bool {
    let (mut ni, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ni: usize = 0;

    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_pi = Some(pi);
                    star_ni = ni;
                    pi += 1;
                    continue;
                }
                '?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_bracket(n[ni], &p[pi + 1..]) {
                        if matched {
                            ni += 1;
                            pi = pi + 1 + next_pi;
                            continue;
                        }
                    } else if n[ni] == '[' {
                        // Unclosed '[' matches literally in Python fnmatch.
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                ch if ch == n[ni] => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ni += 1;
            ni = star_ni;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_bracket(ch: char, rest: &[char]) -> Option<(bool, usize)> {
    if rest.is_empty() {
        return None;
    }
    let mut i = 0;
    let negate = if rest[0] == '!' {
        i = 1;
        true
    } else {
        false
    };
    let start = i;
    while i < rest.len() {
        if rest[i] == ']' && i > start {
            let class = &rest[start..i];
            let mut hit = false;
            let mut k = 0;
            while k < class.len() {
                if k + 2 < class.len() && class[k + 1] == '-' {
                    if ch >= class[k] && ch <= class[k + 2] {
                        hit = true;
                    }
                    k += 3;
                } else {
                    if ch == class[k] {
                        hit = true;
                    }
                    k += 1;
                }
            }
            return Some((if negate { !hit } else { hit }, i + 1));
        }
        i += 1;
    }
    None
}

pub fn detect_os(user_agent: &str) -> &'static str {
    let ua = user_agent.to_lowercase();
    if ua.is_empty() {
        return "";
    }
    if ua.contains("android") || ua.contains("iphone") || ua.contains("ipad") || ua.contains("ipod")
    {
        return "";
    }
    if ua.contains("windows") {
        return "windows";
    }
    if ua.contains("mac os x") || ua.contains("macintosh") {
        return "macos";
    }
    if ua.contains("linux") || ua.contains("x11") {
        return "linux";
    }
    ""
}

pub fn detect_arch(user_agent: &str, arch_hint: &str) -> &'static str {
    let hint = arch_hint.trim().trim_matches('"').to_lowercase();
    if !hint.is_empty() {
        if matches!(hint.as_str(), "arm" | "arm64" | "aarch64") {
            return "arm64";
        }
        if matches!(hint.as_str(), "x86" | "x86_64" | "amd64" | "x64") {
            return "x86_64";
        }
    }
    let ua = user_agent.to_lowercase();
    if ua.contains("arm64") || ua.contains("aarch64") {
        return "arm64";
    }
    if ua.contains("x86_64") || ua.contains("win64") || ua.contains("x64") || ua.contains("amd64") {
        return "x86_64";
    }
    ""
}

pub fn platform_rows_for(rows: &[Value], os_key: &str, arch: &str) -> Vec<Value> {
    let os_rows: Vec<Value> = rows
        .iter()
        .filter(|r| r.as_array().and_then(|a| a.first()).and_then(Value::as_str) == Some(os_key))
        .cloned()
        .collect();
    if !arch.is_empty() {
        let narrowed: Vec<Value> = os_rows
            .iter()
            .filter(|r| r.as_array().and_then(|a| a.get(1)).and_then(Value::as_str) == Some(arch))
            .cloned()
            .collect();
        if !narrowed.is_empty() {
            return narrowed;
        }
    }
    os_rows
}

fn splitlines_py(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&text[start..i]);
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&text[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

pub fn assets_from_checksums(text: &str, repo: &str, tag: &str) -> Vec<Value> {
    if tag.is_empty() || repo.is_empty() {
        return Vec::new();
    }
    let quoted_tag = utf8_percent_encode(tag, QUOTE_SAFE_EMPTY).to_string();
    let mut out = Vec::new();
    for raw_line in splitlines_py(text) {
        let line = raw_line.trim();
        let bytes = line.as_bytes();
        // Format: <64 hex> <space><space|*><non-whitespace><rest>
        if bytes.len() < 67 {
            continue;
        }
        let hex_part = &line[..64];
        if !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if bytes[64] != b' ' || (bytes[65] != b' ' && bytes[65] != b'*') {
            continue;
        }
        let name = &line[66..];
        let Some(first_ch) = name.chars().next() else {
            continue;
        };
        if first_ch.is_whitespace() {
            continue;
        }
        let quoted_name = utf8_percent_encode(name, QUOTE_SAFE_EMPTY).to_string();
        let url = format!("https://github.com/{repo}/releases/download/{quoted_tag}/{quoted_name}");
        let digest = format!("sha256:{}", hex_part.to_ascii_lowercase());
        out.push(json!({
            "name": name,
            "url": url,
            "digest": digest,
        }));
    }
    out
}

pub fn release_from_tag_url(raw_url: &str) -> (String, String) {
    let Ok(parsed) = Url::parse(raw_url) else {
        return (String::new(), String::new());
    };
    let host_ok = parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    if !host_ok {
        return (String::new(), String::new());
    }
    let segments: Vec<&str> = parsed.path().split('/').collect();
    if segments.len() != 6
        || !segments[0].is_empty()
        || segments[1].is_empty()
        || segments[2].is_empty()
        || segments[3] != "releases"
        || segments[4] != "tag"
    {
        return (String::new(), String::new());
    }
    let tag = percent_decode_str(segments[5])
        .decode_utf8_lossy()
        .into_owned();
    if tag.is_empty()
        || tag
            .chars()
            .any(|ch| ch == '/' || ch == '\\' || (ch as u32) < 33)
    {
        return (String::new(), String::new());
    }
    (format!("{}/{}", segments[1], segments[2]), tag)
}

pub fn op_detect_os(payload: &Value) -> OpsResult<Value> {
    let ua = payload
        .get("user_agent")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(detect_os(ua).to_owned()))
}

pub fn op_detect_arch(payload: &Value) -> OpsResult<Value> {
    let ua = payload
        .get("user_agent")
        .and_then(Value::as_str)
        .unwrap_or("");
    let hint = payload
        .get("arch_hint")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(detect_arch(ua, hint).to_owned()))
}

pub fn op_rows_for(payload: &Value) -> OpsResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let os_key = payload.get("os_key").and_then(Value::as_str).unwrap_or("");
    let arch = payload.get("arch").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Array(platform_rows_for(rows, os_key, arch)))
}

pub fn op_assets_from_checksums(payload: &Value) -> OpsResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let repo = payload.get("repo").and_then(Value::as_str).unwrap_or("");
    let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Array(assets_from_checksums(text, repo, tag)))
}

pub fn op_release_from_tag_url(payload: &Value) -> OpsResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    let (canonical, tag) = release_from_tag_url(url);
    let sums_url = if !canonical.is_empty() && !tag.is_empty() {
        let quoted_tag = utf8_percent_encode(&tag, QUOTE_SAFE_EMPTY).to_string();
        format!("https://github.com/{canonical}/releases/download/{quoted_tag}/SHA256SUMS")
    } else {
        String::new()
    };
    Ok(json!({
        "canonical": canonical,
        "tag": tag,
        "sums_url": sums_url,
    }))
}

pub fn op_match_assets(payload: &Value) -> OpsResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let published_raw = payload
        .get("published")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let published: Vec<(&str, &str)> = published_raw
        .iter()
        .filter_map(|p| {
            let obj = p.as_object()?;
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some((name, url))
        })
        .collect();

    let mut out = Vec::new();
    for row in rows {
        let Some(arr) = row.as_array() else {
            continue;
        };
        if arr.len() < 4 {
            continue;
        }
        let Some(os_key) = arr[0].as_str() else {
            continue;
        };
        let Some(arch) = arr[1].as_str() else {
            continue;
        };
        let Some(label) = arr[2].as_str() else {
            continue;
        };
        let Some(pattern) = arr[3].as_str() else {
            continue;
        };
        if let Some((name, url)) = published
            .iter()
            .find(|(name, _)| fnmatch_match(name, pattern))
        {
            out.push(json!({
                "os": os_key,
                "arch": arch,
                "label": label,
                "filename": name,
                "url": url,
            }));
        }
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_and_arch_detection_matches_contract() {
        assert_eq!(
            detect_os("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
            "windows"
        );
        assert_eq!(
            detect_os("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"),
            "macos"
        );
        assert_eq!(detect_os("Mozilla/5.0 (X11; Linux x86_64)"), "linux");
        assert_eq!(detect_os("Mozilla/5.0 (Linux; Android 14)"), "");
        assert_eq!(
            detect_os("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)"),
            ""
        );

        assert_eq!(
            detect_arch("Mozilla/5.0 (Windows NT 10.0; Win64; x64; ARM64)", ""),
            "arm64"
        );
        assert_eq!(
            detect_arch("Mozilla/5.0 (Macintosh; Intel Mac OS X)", "\"arm\""),
            "arm64"
        );
        assert_eq!(
            detect_arch("Mozilla/5.0 (Macintosh; Intel Mac OS X)", "\"x86\""),
            "x86_64"
        );
        assert_eq!(
            detect_arch("Mozilla/5.0 (Macintosh; Intel Mac OS X)", ""),
            ""
        );
    }

    #[test]
    fn checksum_and_tag_url_parsing() {
        let hex64 = "AB".repeat(32);
        let rows = assets_from_checksums(
            &format!("{hex64}  Tofu-Setup-0.19.2-win64.exe\n{hex64} *Tofu-0.19.2-macos-arm64.dmg\nbad line\n"),
            "owner/repo",
            "v0.19.2",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["digest"], format!("sha256:{}", "ab".repeat(32)));
        assert_eq!(
            rows[0]["url"],
            "https://github.com/owner/repo/releases/download/v0.19.2/Tofu-Setup-0.19.2-win64.exe"
        );
        assert!(assets_from_checksums(&format!("{hex64}  a.exe\n"), "owner/repo", "").is_empty());

        assert_eq!(
            release_from_tag_url("https://github.com/rangehow/ToFu/releases/tag/v0.19.2"),
            ("rangehow/ToFu".to_owned(), "v0.19.2".to_owned())
        );
        assert_eq!(
            release_from_tag_url("https://example.test/rangehow/ToFu/releases/tag/v0.19.2"),
            (String::new(), String::new())
        );
    }

    #[test]
    fn fnmatch_handles_wildcards_and_brackets() {
        assert!(fnmatch_match(
            "Tofu-Setup-0.16.0-win64.exe",
            "Tofu-Setup-*-win64.exe"
        ));
        assert!(!fnmatch_match(
            "Tofu-0.16.0-linux-x86_64.deb",
            "Tofu-*-linux-*.tar.gz"
        ));
        assert!(fnmatch_match("abc", "a?c"));
        assert!(fnmatch_match("a5c", "a[0-9]c"));
        assert!(!fnmatch_match("a5c", "a[!0-9]c"));
    }
}
