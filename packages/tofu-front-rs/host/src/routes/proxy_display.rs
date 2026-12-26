//! Safe display redaction for process-environment proxy URLs exposed via
//! `/api/v4/server-config` and `/api/v4/bootstrap`.

/// Read a proxy environment variable (`upper` or `lower`) and strip any
/// embedded `user:pass@` credentials before displaying it to browser clients.
pub(in crate::routes) fn env_proxy_display(upper: &str, lower: &str) -> String {
    let raw = std::env::var(upper)
        .or_else(|_| std::env::var(lower))
        .unwrap_or_default();
    redact_env_proxy_display(&raw)
}

/// Strip embedded `user:pass@` credentials from read-only process environment
/// proxy URLs before exposing them in `serverConfig.network` so credentials
/// never leak to browser clients and `GET /api/v4/bootstrap` retains gzip and
/// ETag/304 caching.
pub(in crate::routes) fn redact_env_proxy_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let has_scheme = trimmed.find("://").is_some_and(|pos| {
        pos > 0
            && trimmed[..pos]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    });
    let parsed = if has_scheme {
        url::Url::parse(trimmed)
    } else {
        let candidate = trimmed.strip_prefix("//").unwrap_or(trimmed);
        url::Url::parse(&format!("http://{candidate}"))
    };
    if let Ok(mut parsed) = parsed {
        if parsed.username().is_empty() && parsed.password().is_none() {
            return trimmed.to_owned();
        }
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        let sanitized = parsed.to_string();
        if has_scheme {
            return sanitized;
        }
        return sanitized
            .strip_prefix("http://")
            .unwrap_or(&sanitized)
            .trim_end_matches('/')
            .to_owned();
    }
    let after_scheme = if has_scheme {
        trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest)
    } else {
        trimmed
    };
    if after_scheme.contains('@') {
        // Fail closed on unparseable proxy strings carrying `@`.
        String::new()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_env_proxy_display_strips_credentials_and_preserves_host_port() {
        assert_eq!(redact_env_proxy_display(""), "");
        assert_eq!(redact_env_proxy_display("   "), "");
        assert_eq!(
            redact_env_proxy_display("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            redact_env_proxy_display("http://alice:s3cr3t@proxy.example.com:8080/path"),
            "http://proxy.example.com:8080/path"
        );
        assert_eq!(
            redact_env_proxy_display("socks5h://token:p@ss@10.0.0.2:1080"),
            "socks5h://10.0.0.2:1080"
        );
        assert_eq!(
            redact_env_proxy_display("user:pass@proxy.local:3128"),
            "proxy.local:3128"
        );
    }
}
