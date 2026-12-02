//! Credential-safe projections for browser URLs and diagnostic text (`lib/browser/log_safety.py`).

use regex::Regex;
use std::sync::LazyLock;

use crate::url_util::{char_slice, PyUrlSplit};

static URL_IN_TEXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s'"<>\\]+"#).expect("url regex"));
static CTRL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x1f\x7f]+").expect("ctrl regex"));

/// Return only a URL's HTTP(S) origin, never its bearer-capability parts.
pub fn url_for_log(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return "[empty-url]".to_owned();
    }
    let parsed = match PyUrlSplit::parse(raw) {
        Ok(p) => p,
        Err(_) => return "[invalid-url]".to_owned(),
    };
    let port = match parsed.port() {
        Ok(p) => p,
        Err(_) => return "[invalid-url]".to_owned(),
    };
    let scheme = parsed.scheme.to_ascii_lowercase();
    let hostname = parsed.hostname();
    if !matches!(scheme.as_str(), "http" | "https") || hostname.is_none() {
        return if scheme.is_empty() {
            "[relative-url]".to_owned()
        } else {
            format!("{scheme}:[redacted]")
        };
    }
    let host = hostname.unwrap();
    let display_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let mut origin = format!("{scheme}://{display_host}");
    if let Some(p) = port {
        origin.push_str(&format!(":{p}"));
    }
    let has_extra = !matches!(parsed.path.as_str(), "" | "/")
        || !parsed.query.is_empty()
        || !parsed.fragment.is_empty()
        || parsed.username().is_some()
        || parsed.password().is_some();
    if has_extra {
        origin.push_str("/…");
    } else {
        origin.push('/');
    }
    origin
}

/// Scrub embedded HTTP(S) URLs and control characters, then bound text.
pub fn text_for_log(value: &str, max_chars: usize) -> String {
    let scrubbed =
        URL_IN_TEXT_RE.replace_all(value, |caps: &regex::Captures| url_for_log(&caps[0]));
    let no_ctrl = CTRL_RE.replace_all(&scrubbed, " ");
    char_slice(&no_ctrl, max_chars).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_for_log_strips_secrets() {
        assert_eq!(url_for_log(""), "[empty-url]");
        assert_eq!(
            url_for_log("https://user:pw@example.test:8443/secret?token=abc#frag"),
            "https://example.test:8443/…"
        );
        assert_eq!(
            url_for_log("https://example.test/"),
            "https://example.test/"
        );
        assert_eq!(url_for_log("ftp://example.test/a"), "ftp:[redacted]");
        assert_eq!(url_for_log("/relative/path"), "[relative-url]");
        assert_eq!(
            url_for_log("https://example.test:badport/"),
            "[invalid-url]"
        );
    }

    #[test]
    fn test_text_for_log() {
        let out = text_for_log("failed https://a.test/dl?sig=secret\r\nnow", 100);
        assert_eq!(out, "failed https://a.test/… now");
    }
}
