//! Credential-shape detection and redaction for durable memory and My Context.
//!
//! Mirrors `packages/tofu-browser/src` (`secret_shape_findings` / `redact_text`)
//! and `packages/tofu-memory/src` so both write-time refusal and read-time
//! redaction execute natively in Rust with zero drift.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("valid BEARER_RE")
});

static TEXT_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        (["']?(?:access[_-]?token|refresh[_-]?token|authorization|password|passwd|[a-z0-9_-]{0,64}token|secret|cookie|credential|session[_-]?id|sso[_-]?id|ticket|api[_-]?key)["']?\s*[:=]\s*)
        (?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^"'\s,;}]+))
        "#,
    )
    .expect("valid TEXT_SECRET_RE")
});

static PROVIDER_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?xs)
        -----BEGIN\s+[A-Z0-9\s]*PRIVATE\s+KEY-----.*?-----END\s+[A-Z0-9\s]*PRIVATE\s+KEY-----
        |-----BEGIN\s+[A-Z0-9\s]*PRIVATE\s+KEY-----
        |\bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}\b
        |\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b
        |\bgithub_pat_[A-Za-z0-9_]{20,}\b
        |\b(?:AKIA|ASIA)[0-9A-Z]{16}\b
        |\bAIza[0-9A-Za-z_-]{30,}\b
        |\bya29\.[A-Za-z0-9._-]{20,}
        |\b1//0[A-Za-z0-9._-]{20,}
        ",
    )
    .expect("valid PROVIDER_KEY_RE")
});

fn byte_to_char_offset(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset].chars().count()
}

fn line_number_at_byte(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset].bytes().filter(|&b| b == b'\n').count() + 1
}

/// Return `(credential_key, char_offset)` for each credential shape in `text`,
/// sorted by `char_offset` ascending.
pub fn secret_shape_findings(text: &str) -> Vec<(String, usize)> {
    let mut findings: Vec<(String, usize)> = Vec::new();
    for m in BEARER_RE.find_iter(text) {
        findings.push(("bearer".to_string(), byte_to_char_offset(text, m.start())));
    }
    for cap in TEXT_SECRET_RE.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let key: String = m
                .as_str()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
                .collect();
            findings.push((key, byte_to_char_offset(text, m.start())));
        }
    }
    findings.sort_by_key(|(_, offset)| *offset);
    findings
}

fn scan_text_secret_findings(
    field: &str,
    text: &str,
    seen: &mut HashSet<String>,
    findings: &mut Vec<String>,
) {
    let mut raw: Vec<(String, usize)> = Vec::new();
    for m in BEARER_RE.find_iter(text) {
        raw.push(("bearer".to_string(), m.start()));
    }
    if has_kv_separator(text) {
        for cap in TEXT_SECRET_RE.captures_iter(text) {
            if let Some(m) = cap.get(1) {
                let key: String = m
                    .as_str()
                    .to_lowercase()
                    .chars()
                    .filter(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-'
                    })
                    .collect();
                raw.push((key, m.start()));
            }
        }
    }
    if raw.is_empty() {
        return;
    }
    raw.sort_by_key(|(_, byte_offset)| *byte_offset);
    for (key, byte_offset) in raw {
        let line = line_number_at_byte(text, byte_offset);
        let label = format!("{field}: {key} (line {line})");
        if seen.insert(label.clone()) {
            findings.push(label);
        }
    }
}

/// Return deduplicated `field: key (line N)` findings in first-seen order.
pub fn secret_findings(fields: &Map<String, Value>) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (field, value) in fields {
        match value {
            Value::String(s) => scan_text_secret_findings(field, s, &mut seen, &mut findings),
            Value::Array(items) => {
                for text in items.iter().filter_map(Value::as_str) {
                    scan_text_secret_findings(field, text, &mut seen, &mut findings);
                }
            }
            _ => {}
        }
    }
    findings
}

/// Zero-copy slice variant of `secret_findings` + `bare_provider_secret_findings` for internal callers.
pub(crate) fn all_secret_findings_slices(fields: &[(&str, &str)]) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for &(field, text) in fields {
        if text.is_empty() {
            continue;
        }
        scan_text_secret_findings(field, text, &mut seen, &mut findings);
    }
    for &(field, text) in fields {
        if text.is_empty() {
            continue;
        }
        for m in PROVIDER_KEY_RE.find_iter(text) {
            let line = line_number_at_byte(text, m.start());
            let label = format!("{field}: provider_secret (line {line})");
            if seen.insert(label.clone()) {
                findings.push(label);
            }
        }
    }
    findings
}

pub fn refusal_message(findings: &[String]) -> String {
    format!(
        "Refused: memory text must not contain credentials, and these look like \
         key/value credentials: {}. Remove the value and name where it lives instead, \
         for example \"the API key is the credential vault entry github_token\"; \
         a placeholder in key: value form is refused too.",
        findings.join("; ")
    )
}

#[inline]
fn has_kv_separator(text: &str) -> bool {
    text.as_bytes().iter().any(|&b| b == b':' || b == b'=')
}

/// Replace every credential shape in `text` with `[redacted]`.
/// Returns `Cow::Borrowed` without allocating when no credential shape matches.
pub fn redact_secret_shapes(text: &str) -> Cow<'_, str> {
    let pass1 = if BEARER_RE.is_match(text) {
        BEARER_RE.replace_all(text, regex::NoExpand("Bearer [redacted]"))
    } else {
        Cow::Borrowed(text)
    };
    if !has_kv_separator(&pass1) || !TEXT_SECRET_RE.is_match(&pass1) {
        return pass1;
    }
    let replace_secret = |caps: &regex::Captures<'_>| -> String {
        let prefix = caps.get(1).map_or("", |m| m.as_str());
        if caps.get(2).is_some() {
            format!("{prefix}\"[redacted]\"")
        } else if caps.get(3).is_some() {
            format!("{prefix}'[redacted]'")
        } else {
            format!("{prefix}[redacted]")
        }
    };
    match pass1 {
        Cow::Borrowed(s) => TEXT_SECRET_RE.replace_all(s, replace_secret),
        Cow::Owned(s) => match TEXT_SECRET_RE.replace_all(&s, replace_secret) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(redacted) => Cow::Owned(redacted),
        },
    }
}

/// Detect bare high-confidence provider API keys / PEM private key headers
/// even when they are not written in `key: value` form (critical for files
/// under `.tofu/memory/` that may be committed to Git).
pub fn bare_provider_secret_findings(fields: &Map<String, Value>) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (field, value) in fields {
        match value {
            Value::String(text) => {
                for m in PROVIDER_KEY_RE.find_iter(text) {
                    let line = line_number_at_byte(text, m.start());
                    let label = format!("{field}: provider_secret (line {line})");
                    if seen.insert(label.clone()) {
                        findings.push(label);
                    }
                }
            }
            Value::Array(items) => {
                for text in items.iter().filter_map(Value::as_str) {
                    for m in PROVIDER_KEY_RE.find_iter(text) {
                        let line = line_number_at_byte(text, m.start());
                        let label = format!("{field}: provider_secret (line {line})");
                        if seen.insert(label.clone()) {
                            findings.push(label);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    findings
}

/// Redact both `key: value` credential shapes and bare provider keys / PEM headers.
/// Returns `Cow::Borrowed` without allocating when no secret matches.
pub fn redact_all_secrets(text: &str) -> Cow<'_, str> {
    let pass1 = redact_secret_shapes(text);
    if !PROVIDER_KEY_RE.is_match(&pass1) {
        return pass1;
    }
    match pass1 {
        Cow::Borrowed(s) => PROVIDER_KEY_RE.replace_all(s, regex::NoExpand("[redacted]")),
        Cow::Owned(s) => match PROVIDER_KEY_RE.replace_all(&s, regex::NoExpand("[redacted]")) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(redacted) => Cow::Owned(redacted),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_and_redacts_credential_shapes() {
        let secret = "sk-live-q9w8e7r6t5y4u3i2o1p0";
        let text = format!("line one\ntoken: {secret}\nBearer {secret}");
        let mut fields = Map::new();
        fields.insert("body".into(), json!(text));
        let found = secret_findings(&fields);
        assert_eq!(found, vec!["body: token (line 2)", "body: bearer (line 3)"]);

        let redacted = redact_secret_shapes(&text);
        assert!(!redacted.contains(secret));
        assert!(redacted.contains("token: [redacted]"));
        assert!(redacted.contains("Bearer [redacted]"));
    }

    #[test]
    fn ignores_non_secret_token_words() {
        for safe in [
            "max_tokens: 128000",
            "the token budget is large",
            "plain lesson text",
        ] {
            let shapes = redact_secret_shapes(safe);
            assert_eq!(shapes, safe);
            assert!(matches!(shapes, Cow::Borrowed(_)));
            let all = redact_all_secrets(safe);
            assert_eq!(all, safe);
            assert!(matches!(all, Cow::Borrowed(_)));
            assert!(secret_shape_findings(safe).is_empty());
        }
    }

    #[test]
    fn counts_cjk_char_offsets_correctly() {
        let text = "中文前缀 api_key: supersecret123";
        let findings = secret_shape_findings(text);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].0, "api_key");
        assert_eq!(findings[0].1, 5);
    }

    #[test]
    fn redacts_quoted_secrets_with_spaces_and_full_pem_blocks() {
        let quoted = r#"password: "my secret with spaces" and done"#;
        let redacted = redact_secret_shapes(quoted);
        assert!(!redacted.contains("my secret"));
        assert!(!redacted.contains("spaces"));
        assert!(redacted.contains(r#"password: "[redacted]" and done"#));

        let pem = "header\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA12345\nSECRETBODY\n-----END RSA PRIVATE KEY-----\nfooter";
        let red_pem = redact_all_secrets(pem);
        assert!(!red_pem.contains("SECRETBODY"));
        assert!(!red_pem.contains("MIIEowIBAAKCAQEA12345"));
        assert!(red_pem.contains("header\n[redacted]\nfooter"));
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_redact_all_secrets_clean() {
        use std::time::Instant;
        let sample = "Always run cargo test --locked --offline inside the unified root Cargo workspace before landing changes to main. ".repeat(5);
        let iters = 10_000usize;
        let start = Instant::now();
        let mut total_len = 0usize;
        for _ in 0..iters {
            let out = redact_all_secrets(&sample);
            total_len += out.len();
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[BENCH] tofu-memory::redact_all_secrets (10k clean x {}B): {:.2} ms (bytes={})",
            sample.len(),
            elapsed_ms,
            total_len
        );
    }
}
