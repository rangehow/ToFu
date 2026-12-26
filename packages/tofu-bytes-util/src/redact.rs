//! Unified zero-regex, allocation-light secret redaction primitives shared
//! across CLI diagnostics, support bundles, bounded subprocess execution,
//! outbound HTTP error formatting, memory, browser evidence, and engine logs.
//!
//! Lives in `tofu-bytes-util` (pure leaf crate) so every first-party crate
//! enforces one consistent redaction policy without duplicating pattern lists
//! or introducing dependency cycles.

/// Default angle-bracket redaction marker (`<redacted>`, used in diagnostics/bundles).
pub const REDACTED_ANGLE: &str = "<redacted>";
/// Square-bracket redaction marker (`[redacted]`, used in subprocess/URL output).
pub const REDACTED_BRACKET: &str = "[redacted]";

const SENSITIVE_KEY_SUFFIXES: &[&str] = &[
    "api_key",
    "api_keys",
    "apikey",
    "authorization",
    "cookie",
    "credential",
    "credentials",
    "passphrase",
    "password",
    "private_key",
    "secret",
    "session_key",
    "token",
];

const SENSITIVE_KEY_PARTS: &[&str] = &[
    "authorization",
    "bearer",
    "cookie",
    "credential",
    "credentials",
    "key",
    "passphrase",
    "password",
    "secret",
    "token",
];

/// True when a field/env/header name denotes credential or secret material.
pub fn is_sensitive_key(name: &str) -> bool {
    let mut snake = String::with_capacity(name.len() + 4);
    let chars: Vec<char> = name.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if idx > 0
            && ch.is_ascii_uppercase()
            && (chars[idx - 1].is_ascii_lowercase() || chars[idx - 1].is_ascii_digit())
        {
            snake.push('_');
        }
        if ch.is_ascii_alphanumeric() {
            snake.push(ch.to_ascii_lowercase());
        } else {
            snake.push('_');
        }
    }
    let normalized = snake
        .split('_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if normalized == "credentials_redacted" {
        return false;
    }
    if normalized
        .split('_')
        .any(|part| SENSITIVE_KEY_PARTS.contains(&part))
    {
        return true;
    }
    if SENSITIVE_KEY_SUFFIXES
        .iter()
        .any(|suffix| normalized == *suffix || normalized.ends_with(&format!("_{suffix}")))
    {
        return true;
    }
    normalized.starts_with("authorization_")
        || normalized.starts_with("cookie_")
        || normalized.starts_with("set_cookie_")
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// Redact PEM private key / secret blocks (`-----BEGIN ... PRIVATE KEY-----`).
pub fn redact_pem_blocks(input: &str, marker: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel_start) = input[cursor..].find("-----BEGIN ") {
        let start = cursor + rel_start;
        out.push_str(&input[cursor..start]);
        let Some(header_end_rel) = input[start..].find("-----") else {
            out.push_str(&input[start..]);
            return out;
        };
        let after_first = start + header_end_rel + 5;
        let Some(header_close_rel) = input[after_first..].find("-----") else {
            out.push_str(&input[start..]);
            return out;
        };
        let header_inner = &input[after_first..after_first + header_close_rel];
        let upper = header_inner.to_ascii_uppercase();
        if (upper.contains("PRIVATE KEY") || upper.contains("SECRET"))
            && !header_inner.contains('\n')
        {
            let search_from = after_first + header_close_rel + 5;
            if let Some(end_rel) = input[search_from..].find("-----END ") {
                let end_pos = search_from + end_rel;
                if let Some(end_tail) = input[end_pos + 9..].find("-----") {
                    out.push_str(marker);
                    cursor = end_pos + 9 + end_tail + 5;
                    continue;
                }
            }
        }
        out.push_str("-----BEGIN ");
        cursor = start + 11;
    }
    out.push_str(&input[cursor..]);
    out
}

/// Redact values of `KEY=value` or `export KEY=value` lines when `KEY` is sensitive.
pub fn redact_env_line(line: &str, marker: &str) -> String {
    let trimmed = line.trim_start();
    let leading_len = line.len() - trimmed.len();
    let (prefix_extra, after_export) = if let Some(rest) = trimmed.strip_prefix("export") {
        if rest.starts_with(char::is_whitespace) {
            let trimmed_rest = rest.trim_start();
            (trimmed.len() - trimmed_rest.len(), trimmed_rest)
        } else {
            (0, trimmed)
        }
    } else {
        (0, trimmed)
    };
    if let Some(eq_idx) = after_export.find('=') {
        let name = after_export[..eq_idx].trim();
        let valid_ident = !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if valid_ident && is_sensitive_key(name) {
            let mut prefix_end = leading_len + prefix_extra + eq_idx + 1;
            while prefix_end < line.len() && matches!(line.as_bytes()[prefix_end], b' ' | b'\t') {
                prefix_end += 1;
            }
            return format!("{}{marker}", &line[..prefix_end]);
        }
    }
    line.to_owned()
}

/// Redact userinfo credentials in `scheme://user:pass@host` URLs.
/// When `keep_username` is true, `user:pass@` becomes `user:{marker}@` (only if
/// `:` is present); when false, any non-empty `userinfo@` becomes `{marker}@`.
pub fn redact_url_credentials(text: &str, marker: &str, keep_username: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find("://") {
        let sep = cursor + rel;
        let after_sep = sep + 3;
        out.push_str(&text[cursor..after_sep]);
        let tail = &text[after_sep..];
        let tok_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
            .unwrap_or(tail.len());
        let url_rest = &tail[..tok_end];
        let authority_end = url_rest.find('/').unwrap_or(url_rest.len());
        let authority = &url_rest[..authority_end];
        if let Some(at_idx) = authority.rfind('@') {
            if at_idx > 0 {
                let userinfo = &authority[..at_idx];
                if keep_username {
                    if let Some(colon_idx) = userinfo.find(':') {
                        out.push_str(&userinfo[..colon_idx + 1]);
                        out.push_str(marker);
                        out.push_str(&url_rest[at_idx..]);
                        cursor = after_sep + tok_end;
                        continue;
                    }
                } else {
                    out.push_str(marker);
                    out.push_str(&url_rest[at_idx..]);
                    cursor = after_sep + tok_end;
                    continue;
                }
            }
        }
        cursor = after_sep;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Redact sensitive URL query string values (`token=`, `key=`, `api_key=`, `signature=`, etc.).
pub fn redact_query_secrets(text: &str, marker: &str) -> String {
    const PARAMS: &[&str] = &[
        "api_key=",
        "api-key=",
        "access_token=",
        "access-token=",
        "signature=",
        "token=",
        "key=",
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        if matches!(bytes[i], b'?' | b'&') {
            let rest_lower = &lower[i + 1..];
            if let Some(param) = PARAMS.iter().find(|p| rest_lower.starts_with(**p)) {
                let val_start = i + 1 + param.len();
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && !matches!(
                        bytes[val_end],
                        b'&' | b'#' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''
                    )
                {
                    val_end += 1;
                }
                if val_end > val_start {
                    out.push_str(&text[i..val_start]);
                    out.push_str(marker);
                    i = val_end;
                    continue;
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redact Authorization headers (`Bearer ...` / `Basic ...`) and named key/value pairs.
pub fn redact_auth_headers_and_named(text: &str, marker: &str) -> String {
    const NAMED: &[&str] = &[
        "proxy-authorization",
        "authorization",
        "api_keys",
        "api-keys",
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "access-token",
        "refresh_token",
        "refresh-token",
        "client_secret",
        "client-secret",
        "private_key",
        "private-key",
        "session_key",
        "session-key",
        "password",
        "passphrase",
        "cookie",
        "credentials",
        "tokens",
        "token",
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
        if at_word_start {
            if let Some(name) = NAMED.iter().find(|n| {
                lower[i..].starts_with(**n) && {
                    let after = i + n.len();
                    after >= bytes.len()
                        || (!bytes[after].is_ascii_alphanumeric() && bytes[after] != b'_')
                }
            }) {
                let mut j = i + name.len();
                if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                    j += 1;
                }
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b':' | b'=') {
                    j += 1;
                    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    if *name == "authorization" || *name == "proxy-authorization" {
                        // Advance past ANY single-token auth scheme (Bearer, Basic,
                        // Token, ApiKey, Digest, AWS4-HMAC-SHA256, etc.) followed
                        // by horizontal whitespace so non-Bearer credentials are
                        // redacted too.
                        let scheme_start = j;
                        let mut scheme_end = j;
                        while scheme_end < bytes.len()
                            && (bytes[scheme_end].is_ascii_alphanumeric()
                                || matches!(bytes[scheme_end], b'-' | b'_'))
                        {
                            scheme_end += 1;
                        }
                        if scheme_end > scheme_start
                            && scheme_end < bytes.len()
                            && matches!(bytes[scheme_end], b' ' | b'\t')
                        {
                            j = scheme_end;
                            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                                j += 1;
                            }
                        }
                    }
                    let open_quote = if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                        let q = bytes[j];
                        j += 1;
                        Some(q)
                    } else {
                        None
                    };
                    let val_start = j;
                    let mut val_end = val_start;
                    while val_end < bytes.len() {
                        let b = bytes[val_end];
                        if let Some(q) = open_quote {
                            if b == b'\\' && val_end + 1 < bytes.len() {
                                val_end += 2;
                                continue;
                            }
                            if b == q {
                                break;
                            }
                        } else if b.is_ascii_whitespace()
                            || matches!(b, b',' | b';' | b'&' | b'}' | b']' | b'"' | b'\'')
                        {
                            break;
                        }
                        val_end += 1;
                    }
                    if val_end > val_start {
                        out.push_str(&text[i..val_start]);
                        out.push_str(marker);
                        if open_quote.is_some() && val_end < bytes.len() {
                            out.push(bytes[val_end] as char);
                            i = val_end + 1;
                        } else {
                            i = val_end;
                        }
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redact well-known raw provider API keys, PATs, Slack tokens, AWS keys, and JWTs.
pub fn redact_raw_secret_tokens(text: &str, marker: &str) -> String {
    const PREFIXES: &[(&str, usize, bool)] = &[
        ("tofu_admin_", 8, true),
        ("github_pat_", 12, true),
        ("sk-", 8, true),
        ("sk_", 8, true),
        ("ghp_", 12, true),
        ("gho_", 12, true),
        ("ghu_", 12, true),
        ("ghs_", 12, true),
        ("ghr_", 12, true),
        ("xoxb-", 12, true),
        ("xoxa-", 12, true),
        ("xoxp-", 12, true),
        ("xoxr-", 12, true),
        ("xoxs-", 12, true),
        ("AKIA", 16, false),
        ("ASIA", 16, false),
        ("AIza", 20, false),
        ("ya29.", 20, false),
        ("1//0", 20, false),
        ("eyJ", 28, false),
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        let word_start = i == 0 || !is_token_byte(bytes[i - 1]);
        if word_start {
            let mut matched = false;
            for &(prefix, min_tail, case_insensitive) in PREFIXES {
                let hay = if case_insensitive {
                    &lower[i..]
                } else {
                    &text[i..]
                };
                if hay.starts_with(prefix) {
                    let mut end = i + prefix.len();
                    while end < bytes.len() && is_token_byte(bytes[end]) {
                        end += 1;
                    }
                    let tail = &text[i + prefix.len()..end];
                    let valid_tail = if prefix == "eyJ" {
                        let parts: Vec<&str> = text[i..end].split('.').collect();
                        parts.len() == 3
                            && parts[0].len() >= 12
                            && parts[1].len() >= 8
                            && parts[2].len() >= 8
                    } else if prefix == "AKIA" || prefix == "ASIA" {
                        tail.len() == 16
                            && tail
                                .bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    } else {
                        tail.len() >= min_tail
                    };
                    if valid_tail {
                        out.push_str(marker);
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redact exact known literal secret strings (longest first so substrings never shadow).
pub fn redact_known_values(text: &str, values: &[&str], marker: &str) -> String {
    let mut ordered: Vec<&str> = values.iter().copied().filter(|v| !v.is_empty()).collect();
    ordered.sort_by_key(|v| std::cmp::Reverse(v.len()));
    ordered.dedup();
    let mut out = text.to_owned();
    for val in ordered {
        if out.contains(val) {
            out = out.replace(val, marker);
        }
    }
    out
}

/// Full text redaction pipeline using `marker` (env lines, PEM blocks, auth headers,
/// named secrets, query params, URL passwords, and raw token shapes).
pub fn redact_text_with_marker(value: &str, marker: &str) -> String {
    let lines_redacted = value
        .split('\n')
        .map(|line| redact_env_line(line, marker))
        .collect::<Vec<_>>()
        .join("\n");
    let step1 = redact_pem_blocks(&lines_redacted, marker);
    let step2 = redact_auth_headers_and_named(&step1, marker);
    let step3 = redact_query_secrets(&step2, marker);
    let step4 = redact_url_credentials(&step3, marker, true);
    redact_raw_secret_tokens(&step4, marker)
}

/// Full text redaction pipeline using `<redacted>`.
pub fn redact_text(value: &str) -> String {
    redact_text_with_marker(value, REDACTED_ANGLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_keys_headers_urls_queries_pems_and_jwts() {
        let sample = concat!(
            "export OPENAI_API_KEY=sk-live1234567890abcdef\n",
            "Authorization: Bearer topsecret99887766\n",
            "https://alice:hunter2@example.com/api?token=abc123&signature=sig999\n",
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg==\n-----END PRIVATE KEY-----\n",
            "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.abcdefgh12345678\n"
        );
        let cleaned = redact_text(sample);
        assert!(!cleaned.contains("sk-live1234567890abcdef"));
        assert!(!cleaned.contains("topsecret99887766"));
        assert!(!cleaned.contains("hunter2"));
        assert!(!cleaned.contains("abc123"));
        assert!(!cleaned.contains("sig999"));
        assert!(!cleaned.contains("MIIEvQIBADANBg"));
        assert!(!cleaned.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(cleaned.contains(
            "https://alice:<redacted>@example.com/api?token=<redacted>&signature=<redacted>"
        ));
        assert!(cleaned.contains("Authorization: Bearer <redacted>"));
    }

    #[test]
    fn url_credential_redaction_supports_bracket_full_userinfo_mode() {
        let url = "https://user:pass@proxy.internal:8080/path?api_key=secret42";
        let step1 = redact_url_credentials(url, REDACTED_BRACKET, false);
        let step2 = redact_query_secrets(&step1, REDACTED_BRACKET);
        assert_eq!(
            step2,
            "https://[redacted]@proxy.internal:8080/path?api_key=[redacted]"
        );
    }

    #[test]
    fn sensitive_key_excludes_credentials_redacted_flag() {
        assert!(!is_sensitive_key("credentials_redacted"));
        assert!(is_sensitive_key("OPENAI_API_KEY"));
        assert!(is_sensitive_key("clientSecret"));
        assert!(is_sensitive_key("Set-Cookie-Value"));
    }

    #[test]
    fn redacts_at_in_password_non_bearer_schemes_escaped_quotes_and_google_aws_tokens() {
        let url = "https://alice:p@ss@word@proxy.example.com:8080/v1";
        let redacted_url = redact_url_credentials(url, REDACTED_ANGLE, true);
        assert_eq!(
            redacted_url,
            "https://alice:<redacted>@proxy.example.com:8080/v1"
        );
        assert!(!redacted_url.contains("p@ss"));

        let hdrs = "Authorization: Token my_secret_tok_123\nAuthorization: ApiKey key_987654321\n{\"api_key\": \"abc\\\"def_tail\"}";
        let redacted_hdrs = redact_auth_headers_and_named(hdrs, REDACTED_ANGLE);
        assert!(!redacted_hdrs.contains("my_secret_tok_123"));
        assert!(!redacted_hdrs.contains("key_987654321"));
        assert!(!redacted_hdrs.contains("def_tail"));
        assert!(redacted_hdrs.contains("Authorization: Token <redacted>"));
        assert!(redacted_hdrs.contains("Authorization: ApiKey <redacted>"));
        assert!(redacted_hdrs.contains("\"api_key\": \"<redacted>\""));

        let raw = "sts=ASIAIOSFODNN7EXAMPLE oauth=ya29.a0AfH6SMC_1234567890abcdef ref=1//0g_abcdefghijklmnopqrstuvwxyz";
        let redacted_raw = redact_raw_secret_tokens(raw, REDACTED_ANGLE);
        assert!(!redacted_raw.contains("ASIAIOSFODNN7EXAMPLE"));
        assert!(!redacted_raw.contains("ya29.a0AfH6SMC"));
        assert!(!redacted_raw.contains("1//0g_abcdef"));
    }
}
