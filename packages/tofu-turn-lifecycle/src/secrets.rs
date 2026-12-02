//! Attachment credential scanner (`lib/conversations/attachment_secrets.py`).

use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use regex::bytes::Regex;

use crate::error::RpcError;

const SECRET_NAMES: &[&str] = &[
    ".env",
    ".netrc",
    ".pgpass",
    ".pypirc",
    ".npmrc",
    ".git-credentials",
    ".htpasswd",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "credentials",
    "credentials.json",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "service-account.json",
];

const SECRET_SUFFIXES: &[&str] = &[
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".kdbx",
    ".ppk",
];

fn format_patterns() -> &'static Vec<(&'static str, Regex)> {
    static PATS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (
                "private key block",
                Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----").expect("valid"),
            ),
            (
                "GitHub token",
                Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{22,})\b")
                    .expect("valid"),
            ),
            (
                "AWS access key id",
                Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").expect("valid"),
            ),
            (
                "Slack token",
                Regex::new(r"\bxox[abposr]-[A-Za-z0-9-]{10,}\b").expect("valid"),
            ),
            (
                "Hugging Face token",
                Regex::new(r"\bhf_[A-Za-z0-9]{34}\b").expect("valid"),
            ),
            (
                "bearer credential",
                Regex::new(
                    r"(?i)\bauthorization\s*[:=]\s*[\x22']?bearer\s+[A-Za-z0-9._~+/=-]{16,}",
                )
                .expect("valid"),
            ),
        ]
    })
}

fn posix_basename(name: &str) -> &str {
    match name.rfind('/') {
        Some(idx) => &name[idx + 1..],
        None => name,
    }
}

fn posix_splitext_ext(base: &str) -> &str {
    // Mirrors Python's os.path.splitext on a basename: leading dots do not split.
    let bytes = base.as_bytes();
    let mut dot_pos = None;
    for (i, &b) in bytes.iter().enumerate().rev() {
        if b == b'.' {
            dot_pos = Some(i);
            break;
        }
    }
    let Some(pos) = dot_pos else {
        return "";
    };
    if bytes[..pos].iter().all(|&b| b == b'.') {
        return "";
    }
    &base[pos..]
}

fn named_finding(name: &str) -> Option<&'static str> {
    let base = posix_basename(name).to_lowercase();
    if SECRET_NAMES.contains(&base.as_str()) || base.starts_with(".env.") {
        return Some("a credential file by its name");
    }
    let ext = posix_splitext_ext(&base);
    if SECRET_SUFFIXES.contains(&ext) {
        return Some("a key or keystore file by its suffix");
    }
    None
}

fn line_number(data: &[u8], offset: usize) -> usize {
    data[..offset].iter().filter(|&&b| b == b'\n').count() + 1
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub fn secret_findings(
    name: &str,
    data: &[u8],
    vault_entries: &[(String, Vec<u8>)],
) -> Vec<String> {
    let mut findings = Vec::new();
    if let Some(msg) = named_finding(name) {
        findings.push(msg.to_owned());
    }
    for (entry, value) in vault_entries {
        if !value.is_empty() {
            if let Some(offset) = find_subslice(data, value) {
                findings.push(format!(
                    "the value of credential vault entry {entry} (line {})",
                    line_number(data, offset)
                ));
            }
        }
    }
    for (label, pat) in format_patterns() {
        if let Some(m) = pat.find(data) {
            findings.push(format!("a {label} (line {})", line_number(data, m.start())));
        }
    }
    findings
}

pub fn secret_findings_b64(
    name: &str,
    data_b64: &str,
    vault_entries: &[(String, String)],
) -> Result<Vec<String>, RpcError> {
    let data = B64
        .decode(data_b64)
        .map_err(|e| RpcError::value(format!("invalid base64 attachment data: {e}")))?;
    let vault_bytes: Vec<(String, Vec<u8>)> = vault_entries
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.clone(), v.as_bytes().to_vec()))
        .collect();
    Ok(secret_findings(name, &data, &vault_bytes))
}

pub fn refusal_message(name: &str, findings: &[String]) -> Option<String> {
    if findings.is_empty() {
        return None;
    }
    let base = posix_basename(name);
    Some(format!(
        "{base} was not attached: it contains {}. A lead never attaches a credential; attach a copy without it, or name the vault entry instead of its value",
        findings.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_secret_filename_vault_and_tokens() {
        assert_eq!(
            secret_findings("/tmp/.env.prod", b"hello", &[]),
            vec!["a credential file by its name"]
        );
        assert_eq!(
            secret_findings("cert.pem", b"hello", &[]),
            vec!["a key or keystore file by its suffix"]
        );
        let findings = secret_findings(
            "notes.txt",
            b"line1\nAKIAIOSFODNN7EXAMPLE\nsecret_val_xyz",
            &[("MY_KEY".to_owned(), b"secret_val_xyz".to_vec())],
        );
        assert_eq!(
            findings,
            vec![
                "the value of credential vault entry MY_KEY (line 3)",
                "a AWS access key id (line 2)",
            ]
        );
    }
}
