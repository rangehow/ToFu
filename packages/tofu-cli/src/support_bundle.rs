//! Native Rust `tofu ctl support-bundle` implementation replacing
//! `tofu ctl support-bundle` + `packages/tofu-manager/src`.
//!
//! Builds a bounded, credential-redacted diagnostic JSON artifact without
//! opening the application database or contacting external hosts.

use crate::bounded_exec;
use crate::ctl::CtlConfig;
use crate::doctor::{self, DoctorMode, DoctorOptions, DEFAULT_PROBE_TIMEOUT_SECS};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::python_pretty;
use tofu_manager::timing;

pub const SCHEMA: &str = "tofu.support-bundle/v1";
pub const MAX_LOG_BYTES: usize = 256 * 1024;
pub const MAX_TOTAL_LOG_BYTES: usize = 512 * 1024;
pub const MAX_ENV_BYTES: u64 = 256 * 1024;
pub const MAX_LOG_LINES: usize = 1000;
pub const MAX_LOG_FILES: usize = 12;
pub const REDACTED: &str = "<redacted>";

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

const OPERATIONAL_ENV_KEYS: &[&str] = &[
    "BIND_HOST",
    "FALLBACK_MODEL",
    "FLASK_DEBUG",
    "LLM_BASE_URL",
    "LLM_MODEL",
    "PORT",
    "TOFU_DATA_LAYOUT",
    "TOFU_DEPLOYMENT_MODE",
    "TOFU_PROCESS_ROLE",
    "TOFU_RUNTIME_STATE_BACKEND",
    "TOFU_SQLITE_SNAPSHOT_DIR",
    "TOFU_STORAGE_RPC_CAPACITY",
    "TOFU_STORAGE_RPC_INFLIGHT_MAX_MIB",
    "TOFU_STORAGE_SQLITE_READ_POOL",
    "TOFU_TLS",
];

const FIXED_LOG_NAMES: &[&str] = &[
    "app.log",
    "cgroup_pressure.log",
    "error.log",
    "faulthandler.log",
    "front-door.log",
    "incident.jsonl",
    "postgresql.log",
    "server-console.log",
    "server-manager.log",
    "storage-postgresql.log",
    "watchdog.log",
];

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

fn redact_pem_blocks(input: &str) -> String {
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
                    out.push_str(REDACTED);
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

fn redact_env_line(line: &str) -> String {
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
            return format!("{}{REDACTED}", &line[..prefix_end]);
        }
    }
    line.to_owned()
}

fn redact_url_passwords(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find("://") {
        let sep = cursor + rel;
        let after_sep = sep + 3;
        out.push_str(&text[cursor..after_sep]);
        // Find end of URL token (whitespace or quotes).
        let tail = &text[after_sep..];
        let tok_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
            .unwrap_or(tail.len());
        let url_rest = &tail[..tok_end];
        let authority_end = url_rest.find('/').unwrap_or(url_rest.len());
        let authority = &url_rest[..authority_end];
        if let Some(at_idx) = authority.find('@') {
            let userinfo = &authority[..at_idx];
            if let Some(colon_idx) = userinfo.find(':') {
                out.push_str(&userinfo[..colon_idx + 1]);
                out.push_str(REDACTED);
                out.push_str(&url_rest[at_idx..]);
                cursor = after_sep + tok_end;
                continue;
            }
        }
        cursor = after_sep;
    }
    out.push_str(&text[cursor..]);
    out
}

fn redact_query_secrets(text: &str) -> String {
    const PARAMS: &[&str] = &[
        "api_key=",
        "api-key=",
        "access_token=",
        "access-token=",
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
                    out.push_str(REDACTED);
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

fn redact_auth_headers_and_named(text: &str) -> String {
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
                    // For Authorization headers, keep `Bearer ` / `Basic ` prefix.
                    if *name == "authorization" || *name == "proxy-authorization" {
                        for scheme in ["bearer ", "basic "] {
                            if lower[j..].starts_with(scheme) {
                                j += scheme.len();
                                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                                    j += 1;
                                }
                                break;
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
                            if b == q {
                                break;
                            }
                        } else if b.is_ascii_whitespace()
                            || matches!(b, b',' | b';' | b'}' | b']' | b'"' | b'\'')
                        {
                            break;
                        }
                        val_end += 1;
                    }
                    if val_end > val_start {
                        out.push_str(&text[i..val_start]);
                        out.push_str(REDACTED);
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

fn redact_raw_secret_tokens(text: &str) -> String {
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
        ("AIza", 20, false),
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
                        // JWT has two dots separating base64url segments.
                        let parts: Vec<&str> = text[i..end].split('.').collect();
                        parts.len() == 3
                            && parts[0].len() >= 12
                            && parts[1].len() >= 8
                            && parts[2].len() >= 8
                    } else if prefix == "AKIA" {
                        tail.len() == 16
                            && tail
                                .bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    } else {
                        tail.len() >= min_tail
                    };
                    if valid_tail {
                        out.push_str(REDACTED);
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

/// Redact common credential patterns from free-form text.
pub fn sanitize_text(value: &str) -> String {
    let lines_redacted = value
        .split('\n')
        .map(redact_env_line)
        .collect::<Vec<_>>()
        .join("\n");
    let step1 = redact_pem_blocks(&lines_redacted);
    let step2 = redact_auth_headers_and_named(&step1);
    let step3 = redact_query_secrets(&step2);
    let step4 = redact_url_passwords(&step3);
    redact_raw_secret_tokens(&step4)
}

/// Recursively sanitize structured JSON data while keeping its shape.
pub fn sanitize_value(value: Value, key: &str) -> Value {
    if !key.is_empty() && is_sensitive_key(key) {
        let is_empty = match &value {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(m) => m.is_empty(),
            _ => false,
        };
        return if is_empty {
            value
        } else {
            Value::String(REDACTED.to_owned())
        };
    }
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let sanitized = sanitize_value(v, &k);
                out.insert(k, sanitized);
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| sanitize_value(v, "")).collect())
        }
        Value::String(s) => Value::String(sanitize_text(&s)),
        other => other,
    }
}

fn utc_iso_now() -> String {
    let Some(c) = timing::utc_civil(timing::now() as i64) else {
        return "1970-01-01T00:00:00+00:00".to_owned();
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        c.year, c.month, c.day, c.hour, c.minute, c.second
    )
}

fn git_state(project: &Path) -> Value {
    let run = |args: &[&str]| -> Option<bounded_exec::RawCommandOutput> {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.fsmonitor=false"])
            .args(args)
            .current_dir(project)
            .env("GIT_OPTIONAL_LOCKS", "0");
        bounded_exec::run_command_output(
            cmd,
            Duration::from_secs_f64(DEFAULT_PROBE_TIMEOUT_SECS),
            None,
            bounded_exec::OUTPUT_LIMIT,
            bounded_exec::OUTPUT_LIMIT,
        )
        .ok()
        .filter(bounded_exec::RawCommandOutput::success)
    };
    let rev = run(&["rev-parse", "--short=12", "HEAD"])
        .filter(|out| !out.stdout_truncated)
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default();
    let dirty = run(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|out| {
        out.stdout_truncated || !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    });
    json!({
        "revision": if rev.is_empty() { Value::Null } else { json!(rev) },
        "trackedFilesModified": dirty,
    })
}

fn parse_env_summary(project: &Path) -> Value {
    let path = project.join(".env");
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return json!({
                "path": path.to_string_lossy(),
                "present": false,
                "configuredKeys": [],
                "sensitiveKeysConfigured": [],
                "operationalValues": {},
            });
        }
        Err(err) => {
            return json!({
                "path": path.to_string_lossy(),
                "present": true,
                "error": sanitize_text(&err.to_string()),
            });
        }
    };
    if meta.len() > MAX_ENV_BYTES {
        return json!({
            "path": path.to_string_lossy(),
            "error": format!("file exceeds {MAX_ENV_BYTES} bytes"),
        });
    }
    let text = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => {
            return json!({
                "path": path.to_string_lossy(),
                "present": true,
                "error": sanitize_text(&err.to_string()),
            });
        }
    };
    let values = envpolicy::parse_dotenv(&text);
    let configured_keys: Vec<String> = values.keys().cloned().collect();
    let sensitive: Vec<String> = values
        .iter()
        .filter(|(k, v)| !v.is_empty() && is_sensitive_key(k))
        .map(|(k, _)| k.clone())
        .collect();
    let mut operational = Map::new();
    for (k, v) in &values {
        if OPERATIONAL_ENV_KEYS.contains(&k.as_str()) && !v.is_empty() {
            operational.insert(k.clone(), json!(sanitize_text(v)));
        }
    }
    json!({
        "path": path.to_string_lossy(),
        "present": true,
        "configuredKeys": configured_keys,
        "sensitiveKeysConfigured": sensitive,
        "operationalValues": operational,
    })
}

fn interpreter_marker_summary(project: &Path) -> Value {
    let path = project.join(".tofu_env.json");
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return json!({"path": path.to_string_lossy(), "present": false});
        }
        Err(err) => {
            return json!({
                "path": path.to_string_lossy(),
                "present": true,
                "error": sanitize_text(&err.to_string()),
            });
        }
    };
    if meta.len() > MAX_ENV_BYTES {
        return json!({
            "path": path.to_string_lossy(),
            "error": format!("file exceeds {MAX_ENV_BYTES} bytes"),
        });
    }
    let parsed: Value = match fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()))
    {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return json!({
                "path": path.to_string_lossy(),
                "present": true,
                "error": "marker root is not an object",
            });
        }
        Err(err) => {
            return json!({
                "path": path.to_string_lossy(),
                "present": true,
                "error": sanitize_text(&err),
            });
        }
    };
    let mut out = Map::new();
    out.insert("path".into(), json!(path.to_string_lossy()));
    out.insert("present".into(), json!(true));
    for key in [
        "backend",
        "python",
        "env_prefix",
        "env_name",
        "owned_by_tofu_install",
    ] {
        if let Some(val) = parsed.get(key) {
            if !val.is_null() {
                out.insert(key.into(), val.clone());
            }
        }
    }
    Value::Object(out)
}

fn known_log_dirs(project: &Path, env: &Env) -> Vec<PathBuf> {
    let mut candidates = vec![project.join("logs")];
    if let Some(explicit) = env.get("TOFU_DATA_DIR").filter(|s| !s.trim().is_empty()) {
        let root = PathBuf::from(explicit.trim());
        let base = if root.file_name().is_some_and(|n| n == "data") {
            root.parent().map(Path::to_path_buf).unwrap_or(root)
        } else {
            root
        };
        candidates.push(base.join("logs"));
    }
    let xdg_base = env
        .get("XDG_DATA_HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env.get("HOME").cloned().unwrap_or_default()).join(".local/share")
        });
    candidates.push(xdg_base.join("Tofu/logs"));

    let mut unique = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in candidates {
        let resolved = fs::canonicalize(&dir).unwrap_or(dir);
        if seen.insert(resolved.clone()) {
            unique.push(resolved);
        }
    }
    unique
}

fn is_allowed_log_filename(name: &str) -> bool {
    if FIXED_LOG_NAMES.contains(&name) {
        return true;
    }
    if let Some(rest) = name
        .strip_prefix("install-")
        .and_then(|s| s.strip_suffix(".log"))
    {
        return rest.len() >= 15
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    }
    if let Some(rest) = name
        .strip_prefix("tofu_faulthandler_")
        .and_then(|s| s.strip_suffix(".log"))
    {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn safe_log_path(path: &Path, allowed_dirs: &[PathBuf]) -> Option<PathBuf> {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let name = resolved.file_name()?.to_str()?;
    if !is_allowed_log_filename(name) {
        return None;
    }
    if allowed_dirs.iter().any(|dir| resolved.starts_with(dir)) {
        Some(resolved)
    } else {
        None
    }
}

fn tail_log_bounded(path: &Path, lines: usize, max_bytes: usize) -> Value {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return json!({"path": path.to_string_lossy(), "available": false});
        }
        Err(err) => {
            return json!({
                "path": path.to_string_lossy(),
                "available": false,
                "error": sanitize_text(&err.to_string()),
            });
        }
    };
    let size = meta.len();
    let byte_limit = max_bytes.clamp(1, MAX_LOG_BYTES) as u64;
    let start = size.saturating_sub(byte_limit);
    let mut raw = Vec::new();
    let read_res = File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(start))?;
        f.take(byte_limit).read_to_end(&mut raw)?;
        Ok(())
    });
    if let Err(err) = read_res {
        return json!({
            "path": path.to_string_lossy(),
            "available": false,
            "error": sanitize_text(&err.to_string()),
        });
    }
    let slice = if start > 0 {
        if let Some(pos) = raw.iter().position(|&b| b == b'\n') {
            &raw[pos + 1..]
        } else {
            &raw[..]
        }
    } else {
        &raw[..]
    };
    let decoded = String::from_utf8_lossy(slice);
    let all_lines: Vec<&str> = decoded.lines().collect();
    let total_read_lines = all_lines.len();
    let tail_start = total_read_lines.saturating_sub(lines);
    let tail_slice = &all_lines[tail_start..];
    json!({
        "path": path.to_string_lossy(),
        "available": true,
        "sourceBytes": size,
        "sourceTailBytesRead": slice.len(),
        "tailLines": tail_slice.len(),
        "truncated": start > 0 || total_read_lines > lines,
        "content": sanitize_text(&tail_slice.join("\n")),
    })
}

fn collect_logs(project: &Path, doctor_report: &Value, lines: usize, env: &Env) -> Value {
    let allowed = known_log_dirs(project, env);
    let status = doctor_report
        .get("managerStatus")
        .and_then(Value::as_object);
    let worker_log = status
        .and_then(|s| s.get("workerLog"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project.join("logs/server-console.log"));
    let manager_log = status
        .and_then(|s| s.get("managerLog"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project.join("logs/server-manager.log"));

    let mut requested: Vec<(&'static str, PathBuf)> = vec![
        ("worker", worker_log),
        ("manager", manager_log),
        ("frontDoor", project.join("logs/front-door.log")),
        ("errors", project.join("logs/error.log")),
        ("incidents", project.join("logs/incident.jsonl")),
        ("application", project.join("logs/app.log")),
        ("postgresql", project.join("logs/postgresql.log")),
        ("storage", project.join("logs/storage-postgresql.log")),
        ("resourcePressure", project.join("logs/cgroup_pressure.log")),
        ("legacyWatchdog", project.join("logs/watchdog.log")),
        ("faulthandler", project.join("logs/faulthandler.log")),
    ];

    for (role, path) in requested.iter_mut() {
        if matches!(*role, "errors" | "application") && !path.is_file() {
            let filename = if *role == "errors" {
                "error.log"
            } else {
                "app.log"
            };
            if let Some(found) = allowed
                .iter()
                .map(|d| d.join(filename))
                .find(|p| p.is_file())
            {
                *path = found;
            }
        }
    }

    // Most recent installer log, if any.
    let mut newest_install: Option<(std::time::SystemTime, PathBuf)> = None;
    for dir in &allowed {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("install-") && name.ends_with(".log") {
                        if let Some(safe) = safe_log_path(&p, &allowed) {
                            if let Ok(mtime) = fs::metadata(&safe).and_then(|m| m.modified()) {
                                if newest_install
                                    .as_ref()
                                    .is_none_or(|(prev, _)| mtime > *prev)
                                {
                                    newest_install = Some((mtime, safe));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some((_, install_path)) = newest_install {
        requested.push(("installer", install_path));
    }

    requested.truncate(MAX_LOG_FILES);
    let safe_entries: Vec<(&'static str, Option<PathBuf>)> = requested
        .iter()
        .map(|(role, raw)| (*role, safe_log_path(raw, &allowed)))
        .collect();
    let available_count = safe_entries
        .iter()
        .filter(|(_, p)| p.as_ref().is_some_and(|path| path.is_file()))
        .count()
        .max(1);
    let per_file_bytes = MAX_LOG_BYTES.min(MAX_TOTAL_LOG_BYTES / available_count);

    let mut out = Map::new();
    for (role, safe) in safe_entries {
        match safe {
            None => {
                out.insert(
                    role.into(),
                    json!({
                        "available": false,
                        "error": "refused log path outside known Tofu log directories",
                    }),
                );
            }
            Some(path) => {
                out.insert(role.into(), tail_log_bounded(&path, lines, per_file_bytes));
            }
        }
    }
    Value::Object(out)
}

/// Build the complete sanitized support bundle JSON document.
pub fn build_support_bundle(
    project: &Path,
    doctor_report: Value,
    lines: usize,
    include_logs: bool,
) -> Value {
    let root = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let line_limit = lines.clamp(1, MAX_LOG_LINES);
    let env = envpolicy::process_environment();
    let logs = if include_logs {
        collect_logs(&root, &doctor_report, line_limit, &env)
    } else {
        json!({})
    };
    let bundle = json!({
        "schema": SCHEMA,
        "collectedAt": utc_iso_now(),
        "privacy": {
            "credentialsRedacted": true,
            "redactionIsBestEffort": true,
            "databaseOpened": false,
            "externalNetworkRequestsMade": false,
            "loopbackDiagnosticsMayRequestLocalServices": true,
            "conversationStorageRead": false,
            "hostMetadataMayIdentifyMachineOrUser": true,
            "logTailsIncluded": include_logs,
            "logTailsMayContainUserContent": include_logs,
            "reviewBeforeSharing": true,
        },
        "limits": {
            "logLinesPerFile": line_limit,
            "logBytesPerFile": MAX_LOG_BYTES,
            "maxLogFiles": MAX_LOG_FILES,
            "maxTotalLogBytes": MAX_TOTAL_LOG_BYTES,
        },
        "tofu": {
            "version": crate::resolve_version(Some(&root)),
            "projectPath": root.to_string_lossy(),
            "git": git_state(&root),
        },
        "runtime": {
            "binary": "tofu",
            "executable": std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "pid": std::process::id(),
        },
        "config": {
            "environment": parse_env_summary(&root),
            "interpreterMarker": interpreter_marker_summary(&root),
        },
        "disk": doctor::disk_snapshot(&root),
        "doctor": doctor_report,
        "logs": logs,
    });
    sanitize_value(bundle, "")
}

/// Write mode-0600 JSON exclusively (fails if file already exists).
pub fn write_support_bundle(path: &Path, bundle: &Value) -> std::io::Result<PathBuf> {
    let target = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&target)?;
    let mut encoded = python_pretty(bundle);
    encoded.push('\n');
    if let Err(err) = file
        .write_all(encoded.as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = fs::remove_file(&target);
        return Err(err);
    }
    Ok(fs::canonicalize(&target).unwrap_or(target))
}

pub fn cmd_support_bundle(config: &CtlConfig, args: &[String]) -> i32 {
    let mut output_path: Option<String> = None;
    let mut lines: usize = 200;
    let mut no_logs = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--output" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --output requires a file path");
                    return 2;
                };
                output_path = Some(val.clone());
                i += 2;
            }
            s if s.starts_with("--output=") => {
                output_path = Some(s["--output=".len()..].to_owned());
                i += 1;
            }
            "-n" | "--lines" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --lines requires an integer from 1 to 1000");
                    return 2;
                };
                match val.trim().parse::<usize>() {
                    Ok(n) if (1..=MAX_LOG_LINES).contains(&n) => lines = n,
                    _ => {
                        eprintln!("error: --lines must be an integer from 1 to 1000");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--lines=") => {
                match s["--lines=".len()..].trim().parse::<usize>() {
                    Ok(n) if (1..=MAX_LOG_LINES).contains(&n) => lines = n,
                    _ => {
                        eprintln!("error: --lines must be an integer from 1 to 1000");
                        return 2;
                    }
                }
                i += 1;
            }
            "--no-logs" => {
                no_logs = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: tofu ctl support-bundle [--output FILE] [-n|--lines N] [--no-logs] [--project PATH]\n\n\
                     Emit bounded diagnostics with common credentials redacted."
                );
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl support-bundle`");
                return 2;
            }
        }
    }

    let doctor_opts = DoctorOptions {
        project: config.project.clone(),
        supervisor_host: config.supervisor_host.clone(),
        supervisor_port: config.supervisor_port,
        port_override: None,
        front_port_override: None,
        json: true,
        mode: DoctorMode::Doctor,
        probe_timeout_secs: config
            .timeout_override
            .unwrap_or(DEFAULT_PROBE_TIMEOUT_SECS),
    };
    let report = doctor::build_doctor_report(&doctor_opts);
    let bundle = build_support_bundle(&config.project, report, lines, !no_logs);

    match output_path.as_deref() {
        None | Some("") | Some("-") => {
            println!("{}", python_pretty(&bundle));
        }
        Some(path_str) => match write_support_bundle(Path::new(path_str), &bundle) {
            Ok(written) => println!("Support bundle written to {}", written.display()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                eprintln!("Refusing to overwrite existing support bundle: {path_str}");
                eprintln!("Choose a new --output path or remove the old file intentionally.");
                return 2;
            }
            Err(err) => {
                eprintln!("Could not build support bundle: {err}");
                return 1;
            }
        },
    }

    if !no_logs {
        eprintln!(
            "Review before sharing: log tails can contain user-provided text or unrecognized secrets."
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-cli-bundle-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn redacts_common_credentials_and_preserves_safe_metadata() {
        assert!(is_sensitive_key("LLM_API_KEY"));
        assert!(is_sensitive_key("accessToken"));
        assert!(!is_sensitive_key("credentials_redacted"));
        assert!(!is_sensitive_key("PORT"));

        let raw = "LLM_API_KEY=sk-1234567890abcdef\n\
                   Authorization: Bearer tofu_admin_secret999999\n\
                   postgres://alice:hunter2@db.local:5432/tofu?token=xyz987\n\
                   safe line ok";
        let clean = sanitize_text(raw);
        assert!(!clean.contains("sk-1234567890abcdef"), "{clean}");
        assert!(!clean.contains("tofu_admin_secret999999"), "{clean}");
        assert!(!clean.contains("hunter2"), "{clean}");
        assert!(!clean.contains("xyz987"), "{clean}");
        assert!(clean.contains("safe line ok"), "{clean}");
    }

    #[test]
    fn writes_private_bundle_and_refuses_overwrite() {
        let dir = scratch("write");
        let target = dir.join("bundle.json");
        let bundle = json!({"schema": SCHEMA, "ok": true});
        write_support_bundle(&target, &bundle).unwrap();
        #[cfg(unix)]
        {
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let err = write_support_bundle(&target, &bundle).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_state_reports_non_git_clean_and_dirty_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_eq!(
            git_state(root),
            json!({ "revision": Value::Null, "trackedFilesModified": false })
        );

        let run = |args: &[&str]| {
            let mut cmd = Command::new("git");
            cmd.current_dir(root)
                .args(["-c", "user.name=Test", "-c", "user.email=t@test.local"])
                .args(args);
            let out = bounded_exec::run_command_output(
                cmd,
                Duration::from_secs(5),
                None,
                bounded_exec::OUTPUT_LIMIT,
                bounded_exec::OUTPUT_LIMIT,
            )
            .expect("git");
            assert!(out.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-b", "main"]);
        fs::write(root.join("f.txt"), "one\n").expect("write");
        run(&["add", "f.txt"]);
        run(&["commit", "-m", "init"]);

        let clean = git_state(root);
        assert!(clean["revision"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(clean["trackedFilesModified"], false);

        fs::write(root.join("f.txt"), "two\n").expect("modify");
        let dirty = git_state(root);
        assert_eq!(dirty["trackedFilesModified"], true);
    }
}
