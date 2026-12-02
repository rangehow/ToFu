//! Pure-Rust implementation of `serverctl_pkg/support_bundle.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    bool_field, i64_field, map_io_err, opt_str_field, resolve_non_strict, str_field,
    to_sorted_json_string, utc_now_iso_micros,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const SCHEMA: &str = "tofu.support-bundle/v1";
pub const MAX_LOG_BYTES: usize = 256 * 1024;
pub const MAX_TOTAL_LOG_BYTES: usize = 512 * 1024;
pub const MAX_ENV_BYTES: u64 = 256 * 1024;
pub const MAX_LOG_LINES: usize = 1000;
pub const MAX_LOG_FILES: usize = 12;
pub const REDACTED: &str = "<redacted>";

pub const OP_NAMES: &[&str] = &[
    "serverctl_sb_sanitize_text",
    "serverctl_sb_sanitize_value",
    "serverctl_sb_build",
    "serverctl_sb_write",
];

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
    "incident.jsonl",
    "postgresql.log",
    "server-console.log",
    "server-manager.log",
    "storage-postgresql.log",
    "watchdog.log",
];

struct SanitizerRegexes {
    env_assign: Regex,
    pem: Regex,
    auth_header: Regex,
    named_secret_list: Regex,
    named_secret: Regex,
    query_secret: Regex,
    url_password: Regex,
    raw_patterns: Vec<Regex>,
    dynamic_log_name: Regex,
}

fn regexes() -> &'static SanitizerRegexes {
    static RE: OnceLock<SanitizerRegexes> = OnceLock::new();
    RE.get_or_init(|| SanitizerRegexes {
        env_assign: Regex::new(r"(?m)^([ \t]*(?:export[ \t]+)?([A-Za-z_][A-Za-z0-9_]*)[ \t]*=[ \t]*)(.*)$")
            .expect("env_assign regex"),
        pem: Regex::new(
            r"(?is)-----BEGIN [^-\n]*(?:PRIVATE KEY|SECRET)[^-\n]*-----.*?-----END [^-\n]*(?:PRIVATE KEY|SECRET)[^-\n]*-----",
        )
        .expect("pem regex"),
        auth_header: Regex::new(
            r"(?i)(\b(?:proxy-)?authorization\s*[:=]\s*(?:bearer\s+|basic\s+)?)([^\s,;]+)",
        )
        .expect("auth_header regex"),
        named_secret_list: Regex::new(
            r#"(?i)(["']?(?:api[_-]?keys|credentials|tokens)["']?\s*[:=]\s*)(["']?)([^\s;}\]]+)"#,
        )
        .expect("named_secret_list regex"),
        named_secret: Regex::new(
            r#"(?i)(["']?(?:api[_-]?keys?|access[_-]?token|client[_-]?secret|cookie|password|private[_-]?key|refresh[_-]?token|session[_-]?key|token)["']?\s*[:=]\s*)(["']?)([^\s,"';}\]]+)(["']?)"#,
        )
        .expect("named_secret regex"),
        query_secret: Regex::new(
            r"(?i)([?&](?:api[_-]?key|access[_-]?token|key|token)=)([^&#\s]+)",
        )
        .expect("query_secret regex"),
        url_password: Regex::new(r"(?i)([a-z][a-z0-9+.-]*://[^\s/:@]+:)([^\s/@]+)(@)")
            .expect("url_password regex"),
        raw_patterns: vec![
            Regex::new(r"(?i)\b(?:sk|tofu_admin)_[A-Za-z0-9._-]{8,}\b").expect("raw 0"),
            Regex::new(r"(?i)\bsk-[A-Za-z0-9._-]{8,}\b").expect("raw 1"),
            Regex::new(r"\bAKIA[0-9A-Z]{16}\b").expect("raw 2"),
            Regex::new(r"(?i)\b(?:github_pat_|gh[pousr]_|xox[baprs]-)[A-Za-z0-9._-]{12,}\b")
                .expect("raw 3"),
            Regex::new(r"\bAIza[0-9A-Za-z_-]{20,}\b").expect("raw 4"),
            Regex::new(r"\beyJ[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
                .expect("raw 5"),
        ],
        dynamic_log_name: Regex::new(
            r"^(?:install-\d{8}_\d{6}(?:-\d+)?|tofu_faulthandler_\d+)\.log$",
        )
        .expect("dynamic_log_name regex"),
    })
}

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

pub fn sanitize_text(input: &str) -> String {
    let re = regexes();
    let text = re
        .env_assign
        .replace_all(input, |caps: &regex::Captures<'_>| {
            let key = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if is_sensitive_key(key) {
                let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                format!("{prefix}{REDACTED}")
            } else {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_owned()
            }
        })
        .into_owned();
    let text = re.pem.replace_all(&text, REDACTED).into_owned();
    let text = re
        .auth_header
        .replace_all(&text, format!("${{1}}{REDACTED}"))
        .into_owned();
    let text = re
        .named_secret_list
        .replace_all(&text, format!("${{1}}${{2}}{REDACTED}"))
        .into_owned();
    let text = re
        .named_secret
        .replace_all(&text, format!("${{1}}{REDACTED}"))
        .into_owned();
    let text = re
        .query_secret
        .replace_all(&text, format!("${{1}}{REDACTED}"))
        .into_owned();
    let mut text = re
        .url_password
        .replace_all(&text, format!("${{1}}{REDACTED}${{3}}"))
        .into_owned();
    for pat in &re.raw_patterns {
        text = pat.replace_all(&text, REDACTED).into_owned();
    }
    text
}

pub fn sanitize_value(value: &Value, key: &str) -> Value {
    if is_sensitive_key(key) {
        let is_empty = match value {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(m) => m.is_empty(),
            _ => false,
        };
        return if is_empty {
            value.clone()
        } else {
            Value::String(REDACTED.to_owned())
        };
    }
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), sanitize_value(v, k));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(|v| sanitize_value(v, "")).collect()),
        Value::String(s) => Value::String(sanitize_text(s)),
        other => other.clone(),
    }
}

fn read_version(project: &Path) -> String {
    match fs::read_to_string(project.join("VERSION")) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                "unknown".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        Err(_) => "unknown".to_owned(),
    }
}

fn git_state(project: &Path) -> Value {
    let run = |args: &[&str]| -> String {
        match Command::new("git").args(args).current_dir(project).output() {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim().to_owned()
            }
            _ => String::new(),
        }
    };
    let revision = run(&["rev-parse", "--short=12", "HEAD"]);
    let dirty = !run(&["status", "--porcelain", "--untracked-files=no"]).is_empty();
    json!({
        "revision": if revision.is_empty() { Value::Null } else { Value::String(revision) },
        "trackedFilesModified": dirty,
    })
}

fn build_env_summary(project: &Path, payload: &Value) -> Value {
    let env_path = project.join(".env");
    let path_str = env_path.to_string_lossy().into_owned();
    if let Some(err) = opt_str_field(payload, "dotenv_error") {
        let mut obj = Map::new();
        obj.insert("path".into(), Value::String(path_str));
        if bool_field(payload, "dotenv_present", false) {
            obj.insert("present".into(), Value::Bool(true));
        }
        obj.insert("error".into(), Value::String(sanitize_text(err)));
        return Value::Object(obj);
    }
    if !bool_field(payload, "dotenv_present", false) {
        return json!({
            "path": path_str,
            "present": false,
            "configuredKeys": [],
            "sensitiveKeysConfigured": [],
            "operationalValues": {},
        });
    }
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    if let Some(map) = payload.get("dotenv_values").and_then(Value::as_object) {
        for (k, v) in map {
            values.insert(k.clone(), v.as_str().unwrap_or("").to_owned());
        }
    }
    let configured: Vec<Value> = values.keys().map(|k| Value::String(k.clone())).collect();
    let sensitive: Vec<Value> = values
        .iter()
        .filter(|(k, v)| !v.is_empty() && is_sensitive_key(k))
        .map(|(k, _)| Value::String(k.clone()))
        .collect();
    let mut operational = Map::new();
    for (k, v) in &values {
        if OPERATIONAL_ENV_KEYS.contains(&k.as_str()) && !v.is_empty() {
            operational.insert(k.clone(), Value::String(sanitize_text(v)));
        }
    }
    json!({
        "path": path_str,
        "present": true,
        "configuredKeys": configured,
        "sensitiveKeysConfigured": sensitive,
        "operationalValues": operational,
    })
}

fn environment_marker(project: &Path) -> Value {
    let path = project.join(".tofu_env.json");
    let path_str = path.to_string_lossy().into_owned();
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json!({"path": path_str, "present": false});
        }
        Err(e) => {
            return json!({"path": path_str, "present": true, "error": sanitize_text(&e.to_string())});
        }
    };
    if meta.len() > MAX_ENV_BYTES {
        return json!({"path": path_str, "error": format!("file exceeds {MAX_ENV_BYTES} bytes")});
    }
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            return json!({"path": path_str, "present": true, "error": sanitize_text(&e.to_string())});
        }
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            return json!({"path": path_str, "present": true, "error": sanitize_text(&e.to_string())});
        }
    };
    let Some(obj) = parsed.as_object() else {
        return json!({"path": path_str, "present": true, "error": "marker root is not an object"});
    };
    let mut out = Map::new();
    out.insert("path".into(), Value::String(path_str));
    out.insert("present".into(), Value::Bool(true));
    for field in [
        "backend",
        "python",
        "env_prefix",
        "env_name",
        "owned_by_tofu_install",
    ] {
        if let Some(val) = obj.get(field) {
            if !val.is_null() {
                out.insert(field.into(), val.clone());
            }
        }
    }
    Value::Object(out)
}

fn safe_log_path(path: &Path, allowed_dirs: &[PathBuf]) -> Option<PathBuf> {
    let resolved = resolve_non_strict(path);
    let name = resolved.file_name()?.to_str()?;
    let re = regexes();
    if !FIXED_LOG_NAMES.contains(&name) && !re.dynamic_log_name.is_match(name) {
        return None;
    }
    for allowed in allowed_dirs {
        if resolved.strip_prefix(allowed).is_ok() {
            return Some(resolved);
        }
    }
    None
}

fn tail_log(path: &Path, lines: usize, max_bytes: usize) -> Value {
    let path_str = path.to_string_lossy().into_owned();
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json!({"path": path_str, "available": false});
        }
        Err(e) => {
            return json!({"path": path_str, "available": false, "error": sanitize_text(&e.to_string())});
        }
    };
    let size = meta.len();
    let byte_limit = max_bytes.clamp(1, MAX_LOG_BYTES) as u64;
    let start = size.saturating_sub(byte_limit);
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json!({"path": path_str, "available": false});
        }
        Err(e) => {
            return json!({"path": path_str, "available": false, "error": sanitize_text(&e.to_string())});
        }
    };
    if let Err(e) = file.seek(SeekFrom::Start(start)) {
        return json!({"path": path_str, "available": false, "error": sanitize_text(&e.to_string())});
    }
    let mut raw = vec![0u8; byte_limit as usize];
    let mut total_read = 0usize;
    while total_read < raw.len() {
        match file.read(&mut raw[total_read..]) {
            Ok(0) => break,
            Ok(n) => total_read += n,
            Err(e) => {
                return json!({"path": path_str, "available": false, "error": sanitize_text(&e.to_string())});
            }
        }
    }
    raw.truncate(total_read);
    if start > 0 {
        if let Some(pos) = raw.iter().position(|&b| b == b'\n') {
            raw.drain(..=pos);
        }
    }
    let decoded_str = String::from_utf8_lossy(&raw);
    let all_lines: Vec<&str> = decoded_str.lines().collect();
    let total_lines = all_lines.len();
    let keep_from = total_lines.saturating_sub(lines);
    let kept = &all_lines[keep_from..];
    json!({
        "path": path_str,
        "available": true,
        "sourceBytes": size,
        "sourceTailBytesRead": raw.len(),
        "tailLines": kept.len(),
        "truncated": start > 0 || total_lines > lines,
        "content": sanitize_text(&kept.join("\n")),
    })
}

fn file_mtime_nanos(path: &Path) -> Option<u128> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

fn collect_logs(
    project: &Path,
    doctor_report: &Value,
    allowed_raw: &[String],
    lines: usize,
) -> Value {
    let mut allowed: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for raw in allowed_raw {
        let resolved = resolve_non_strict(Path::new(raw));
        if seen.insert(resolved.clone()) {
            allowed.push(resolved);
        }
    }
    if allowed.is_empty() {
        allowed.push(resolve_non_strict(&project.join("logs")));
    }

    let status = doctor_report
        .get("managerStatus")
        .and_then(Value::as_object);
    let worker_log = status
        .and_then(|s| s.get("workerLog"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project.join("logs").join("server-console.log"));
    let manager_log = status
        .and_then(|s| s.get("managerLog"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project.join("logs").join("server-manager.log"));

    let mut requested: Vec<(String, PathBuf)> = vec![
        ("worker".into(), worker_log),
        ("manager".into(), manager_log),
        ("errors".into(), project.join("logs").join("error.log")),
        (
            "incidents".into(),
            project.join("logs").join("incident.jsonl"),
        ),
        ("application".into(), project.join("logs").join("app.log")),
        (
            "postgresql".into(),
            project.join("logs").join("postgresql.log"),
        ),
        (
            "storage".into(),
            project.join("logs").join("storage-postgresql.log"),
        ),
        (
            "resourcePressure".into(),
            project.join("logs").join("cgroup_pressure.log"),
        ),
        (
            "legacyWatchdog".into(),
            project.join("logs").join("watchdog.log"),
        ),
        (
            "faulthandler".into(),
            project.join("logs").join("faulthandler.log"),
        ),
    ];

    for (role, filename) in [("errors", "error.log"), ("application", "app.log")] {
        if let Some((_, p)) = requested.iter_mut().find(|(r, _)| r == role) {
            if !p.is_file() {
                if let Some(found) = allowed
                    .iter()
                    .map(|root| root.join(filename))
                    .find(|cand| cand.is_file())
                {
                    *p = found;
                }
            }
        }
    }

    let mut install_candidates: Vec<(u128, PathBuf)> = Vec::new();
    for root in &allowed {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("install-") && name_str.ends_with(".log") {
                    if let Some(safe) = safe_log_path(&entry.path(), &allowed) {
                        if safe.is_file() {
                            if let Some(mt) = file_mtime_nanos(&safe) {
                                install_candidates.push((mt, safe));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some((_, newest)) = install_candidates.into_iter().max_by_key(|(mt, _)| *mt) {
        requested.push(("installer".into(), newest));
    }

    let worker_pid = status
        .and_then(|s| s.get("pid"))
        .and_then(Value::as_i64)
        .filter(|&pid| pid > 0);
    let exact_fault_name = worker_pid.map(|pid| format!("tofu_faulthandler_{pid}.log"));
    let mut fault_candidates: Vec<(u128, PathBuf)> = Vec::new();
    let scan_faults = |exact: Option<&str>, out: &mut Vec<(u128, PathBuf)>| {
        for root in &allowed {
            if let Ok(entries) = fs::read_dir(root) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    let matched = match exact {
                        Some(target) => name_str == target,
                        None => {
                            name_str.starts_with("tofu_faulthandler_") && name_str.ends_with(".log")
                        }
                    };
                    if matched {
                        if let Some(safe) = safe_log_path(&entry.path(), &allowed) {
                            if safe.is_file() {
                                if let Some(mt) = file_mtime_nanos(&safe) {
                                    out.push((mt, safe));
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    scan_faults(exact_fault_name.as_deref(), &mut fault_candidates);
    if fault_candidates.is_empty() && exact_fault_name.is_some() {
        scan_faults(None, &mut fault_candidates);
    }
    if let Some((_, newest)) = fault_candidates.into_iter().max_by_key(|(mt, _)| *mt) {
        if let Some((_, p)) = requested.iter_mut().find(|(r, _)| r == "faulthandler") {
            *p = newest;
        }
    }

    requested.truncate(MAX_LOG_FILES);
    let safe_paths: Vec<(String, Option<PathBuf>)> = requested
        .iter()
        .map(|(role, raw)| (role.clone(), safe_log_path(raw, &allowed)))
        .collect();
    let available_count = safe_paths
        .iter()
        .filter(|(_, p)| p.as_ref().is_some_and(|path| path.is_file()))
        .count();
    let per_file_bytes = MAX_LOG_BYTES.min(MAX_TOTAL_LOG_BYTES / available_count.max(1));

    let mut result = Map::new();
    for (role, maybe_path) in safe_paths {
        match maybe_path {
            None => {
                result.insert(
                    role,
                    json!({
                        "available": false,
                        "error": "refused log path outside known Tofu log directories",
                    }),
                );
            }
            Some(safe) => {
                result.insert(role, tail_log(&safe, lines, per_file_bytes));
            }
        }
    }
    Value::Object(result)
}

fn build_bundle(payload: &Value) -> OpsResult<Value> {
    let project_raw = str_field(payload, "project")?;
    let root = resolve_non_strict(Path::new(project_raw));
    let line_limit = (i64_field(payload, "lines", 200).clamp(1, MAX_LOG_LINES as i64)) as usize;
    let include_logs = bool_field(payload, "include_logs", true);
    let doctor_report = payload
        .get("doctor_report")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let allowed_dirs: Vec<String> = payload
        .get("log_dirs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let runtime = payload.get("runtime").cloned().unwrap_or_else(|| json!({}));
    let disk = payload.get("disk").cloned().unwrap_or_else(|| json!({}));
    let logs = if include_logs {
        collect_logs(&root, &doctor_report, &allowed_dirs, line_limit)
    } else {
        json!({})
    };

    let bundle = json!({
        "schema": SCHEMA,
        "collectedAt": utc_now_iso_micros(),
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
            "version": read_version(&root),
            "projectPath": root.to_string_lossy().into_owned(),
            "git": git_state(&root),
        },
        "runtime": runtime,
        "config": {
            "environment": build_env_summary(&root, payload),
            "interpreterMarker": environment_marker(&root),
        },
        "disk": disk,
        "doctor": doctor_report,
        "logs": logs,
    });
    Ok(sanitize_value(&bundle, ""))
}

fn write_bundle(payload: &Value) -> OpsResult<Value> {
    let raw_path = str_field(payload, "path")?;
    let bundle = payload
        .get("bundle")
        .ok_or_else(|| OpsError::value_error("missing bundle"))?;
    let expanded = crate::serverctl::common::expanduser(raw_path, None);
    let target = resolve_non_strict(&expanded);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| map_io_err(&e))?;
    }
    let encoded = format!("{}\n", to_sorted_json_string(bundle, Some(2))?);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&target).map_err(|e| map_io_err(&e))?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(encoded.as_bytes())?;
        file.flush()?;
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&target);
        return Err(map_io_err(&err));
    }
    Ok(json!({"path": target.to_string_lossy().into_owned()}))
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_sb_sanitize_text" => {
            let text = str_field(payload, "text")?;
            Ok(json!({"text": sanitize_text(text)}))
        }
        "serverctl_sb_sanitize_value" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let key = opt_str_field(payload, "key").unwrap_or("");
            Ok(json!({"value": sanitize_value(val, key)}))
        }
        "serverctl_sb_build" => build_bundle(payload),
        "serverctl_sb_write" => write_bundle(payload),
        _ => Err(OpsError::value_error(format!(
            "unknown support_bundle op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_secret_shapes() {
        for raw in [
            "Authorization=Basic abcdef123",
            "LLM_API_KEYS=sk-key-secret123",
            "LLM_API_KEYS=opaque-one,opaque-two",
            r#"{"client_secret":"hello-world"}"#,
            "https://user:password@example.test/?access_token=secret",
            "postgresql://user:database-password@db.example.test/tofu",
            "github_pat_abcdefghijklmnopqrstuvwx",
            "eyJabcdefghijkl.abcdefghijk.abcdefghijkl",
        ] {
            let cleaned = sanitize_text(raw);
            assert!(cleaned.contains(REDACTED), "failed to redact: {raw}");
            assert_ne!(cleaned, raw);
        }
    }

    #[test]
    fn sensitive_key_keeps_credentials_redacted_safe() {
        assert!(!is_sensitive_key("credentials_redacted"));
        assert!(!is_sensitive_key("credentialsRedacted"));
        assert!(is_sensitive_key("awsSecretAccessKey"));
        assert!(is_sensitive_key("bootstrapToken"));
        assert!(is_sensitive_key("LLM_API_KEY"));
    }
}
