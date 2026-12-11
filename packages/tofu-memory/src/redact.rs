//! Credential-shape detection and redaction for durable memory and My Context.
//!
//! Mirrors `lib/browser/network_evidence.py` (`secret_shape_findings` / `redact_text`)
//! and `lib/memory/secret_scan.py` so both write-time refusal and read-time
//! redaction execute natively in Rust with zero drift.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("valid BEARER_RE")
});

static TEXT_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)(["']?(?:access[_-]?token|refresh[_-]?token|authorization|password|passwd|[a-z0-9_-]{0,64}token|secret|cookie|credential|session[_-]?id|sso[_-]?id|ticket|api[_-]?key)["']?\s*[:=]\s*["']?)([^"'\s,;}]+)"#,
    )
    .expect("valid TEXT_SECRET_RE")
});

static PROVIDER_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        \bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}\b
        |\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b
        |\bgithub_pat_[A-Za-z0-9_]{20,}\b
        |\bAKIA[0-9A-Z]{16}\b
        |\bAIza[0-9A-Za-z_-]{30,}\b
        |-----BEGIN\s+[A-Z0-9\s]*PRIVATE\s+KEY-----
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

/// Return deduplicated `field: key (line N)` findings in first-seen order.
pub fn secret_findings(fields: &Map<String, Value>) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (field, value) in fields {
        let texts: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for text in texts {
            let mut raw: Vec<(String, usize)> = Vec::new();
            for m in BEARER_RE.find_iter(text) {
                raw.push(("bearer".to_string(), m.start()));
            }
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
            raw.sort_by_key(|(_, byte_offset)| *byte_offset);
            for (key, byte_offset) in raw {
                let line = line_number_at_byte(text, byte_offset);
                let label = format!("{field}: {key} (line {line})");
                if seen.insert(label.clone()) {
                    findings.push(label);
                }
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

/// Replace every credential shape in `text` with `[redacted]`.
pub fn redact_secret_shapes(text: &str) -> String {
    let pass1 = BEARER_RE.replace_all(text, "Bearer [redacted]");
    TEXT_SECRET_RE
        .replace_all(&pass1, "${1}[redacted]")
        .into_owned()
}

/// Detect bare high-confidence provider API keys / PEM private key headers
/// even when they are not written in `key: value` form (critical for files
/// under `.tofu/memory/` that may be committed to Git).
pub fn bare_provider_secret_findings(fields: &Map<String, Value>) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (field, value) in fields {
        let texts: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for text in texts {
            for m in PROVIDER_KEY_RE.find_iter(text) {
                let line = line_number_at_byte(text, m.start());
                let label = format!("{field}: provider_secret (line {line})");
                if seen.insert(label.clone()) {
                    findings.push(label);
                }
            }
        }
    }
    findings
}

/// Redact both `key: value` credential shapes and bare provider keys / PEM headers.
pub fn redact_all_secrets(text: &str) -> String {
    let pass1 = redact_secret_shapes(text);
    PROVIDER_KEY_RE
        .replace_all(&pass1, "[redacted]")
        .into_owned()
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
            assert_eq!(redact_secret_shapes(safe), safe);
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
}
