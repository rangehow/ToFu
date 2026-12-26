//! Pure-Rust native Codex command-login policy, file-login reader/validator,
//! shared-login reconciliation decisions, and native credential source validation.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use serde_json::{json, Map, Value};

use crate::error::OAuthError;
use crate::json_util::{as_finite_f64, constant_time_eq, round_dp, sha256_hex};
use crate::jwt::{account_fingerprint, decode_jwt_payload, extract_codex_access_snapshot};

pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024;
const HOME_STORAGE_FULL_ISSUE: &str = "codex_home_storage_full";
const HOME_UNAVAILABLE_ISSUE: &str = "codex_home_unavailable";

fn is_transient_native_issue(issue: &str) -> bool {
    matches!(
        issue,
        "codex_command_timeout"
            | "codex_command_unavailable"
            | HOME_STORAGE_FULL_ISSUE
            | HOME_UNAVAILABLE_ISSUE
    )
}

fn is_transient_shared_issue(issue: &str) -> bool {
    matches!(
        issue,
        "codex_command_timeout"
            | "codex_command_unavailable"
            | HOME_STORAGE_FULL_ISSUE
            | HOME_UNAVAILABLE_ISSUE
            | "desktop_login_stale"
            | "desktop_login_unavailable"
            | "desktop_disconnected"
    )
}

/// Build sanitized child environment for native Codex app-server and its deterministic SHA-256 revision.
pub fn codex_native_child_env_and_revision(
    environment: &Map<String, Value>,
    home: &str,
    shell: Option<&str>,
) -> Value {
    let mut sorted: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in environment {
        if matches!(
            k.as_str(),
            "OPENAI_API_KEY" | "CODEX_API_KEY" | "CODEX_ACCESS_TOKEN"
        ) || k.starts_with("OPENAI_IDENTITY_")
        {
            continue;
        }
        if let Some(s) = v.as_str() {
            sorted.insert(k.clone(), s.to_owned());
        }
    }
    if let Some(ch) = environment
        .get("CODEX_HOME")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        sorted.insert("TOFU_CODEX_NATIVE_HOME".to_owned(), ch.to_owned());
    }
    sorted.insert("HOME".to_owned(), home.to_owned());
    sorted.insert("PWD".to_owned(), home.to_owned());
    if let Some(sh) = shell.filter(|s| !s.is_empty()) {
        sorted.insert("SHELL".to_owned(), sh.to_owned());
    }

    let mut env_obj = Map::new();
    for (k, v) in &sorted {
        env_obj.insert(k.clone(), Value::String(v.clone()));
    }
    let canonical = serde_json::to_string(&Value::Object(env_obj.clone())).unwrap_or_default();
    let revision = sha256_hex(canonical.as_bytes());
    json!({
        "env": Value::Object(env_obj),
        "revision": revision,
    })
}

/// Build the fixed argv list for launching native `codex app-server --listen stdio://`.
pub fn codex_native_launch_command(
    shell: Option<&str>,
    codex_home: Option<&str>,
    codex_executable: Option<&str>,
    is_windows: bool,
) -> Value {
    if is_windows {
        return Value::Null;
    }
    if let Some(sh) = shell.filter(|s| !s.is_empty()) {
        let fixed = if codex_home.is_some_and(|s| !s.is_empty()) {
            "exec env CODEX_HOME=\"$TOFU_CODEX_NATIVE_HOME\" codex app-server --listen stdio://"
        } else {
            "exec codex app-server --listen stdio://"
        };
        return json!([sh, "-ic", fixed]);
    }
    if let Some(exe) = codex_executable.filter(|s| !s.is_empty()) {
        return json!([exe, "app-server", "--listen", "stdio://"]);
    }
    Value::Null
}

/// Validate `TOFU_CODEX_NATIVE_STARTUP_MAX_SECONDS` override against `[exchange, limit]`.
pub fn codex_native_validate_ceiling(
    raw: &str,
    exchange_seconds: f64,
    default_ceiling: f64,
    ceiling_limit: f64,
) -> Value {
    let default = exchange_seconds.max(default_ceiling);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({"value": default, "valid": true, "default": default, "raw": ""});
    }
    let parsed = trimmed.parse::<f64>().ok();
    if let Some(v) = parsed {
        if v.is_finite() && v >= exchange_seconds && v <= ceiling_limit {
            return json!({"value": v, "valid": true, "default": default, "raw": trimmed});
        }
    }
    json!({"value": default, "valid": false, "default": default, "raw": trimmed})
}

/// Update bounded LRU learned cold startup budgets for one launcher provenance.
pub fn codex_native_learn_budget(
    entries: &[Value],
    provenance: &str,
    observed: f64,
    exchange_seconds: f64,
    ceiling: f64,
    decay: f64,
    max_entries: usize,
) -> Value {
    let mut list: Vec<(String, f64)> = Vec::new();
    let mut existing: Option<f64> = None;
    for item in entries {
        if let Some(arr) = item.as_array() {
            if arr.len() == 2 {
                if let (Some(k), Some(v)) = (arr[0].as_str(), arr[1].as_f64()) {
                    if k == provenance {
                        existing = Some(v);
                    } else {
                        list.push((k.to_owned(), v));
                    }
                }
            }
        }
    }
    let prev_raw = existing.unwrap_or(exchange_seconds);
    let previous = ceiling.min(exchange_seconds.max(prev_raw));
    let candidate = exchange_seconds.max(2.0 * observed).max(decay * previous);
    let learned = round_dp(ceiling.min(candidate), 3);
    if learned > exchange_seconds {
        list.push((provenance.to_owned(), learned));
        while list.len() > max_entries {
            list.remove(0);
        }
    }
    let out_entries: Vec<Value> = list.into_iter().map(|(k, v)| json!([k, v])).collect();
    json!({
        "entries": out_entries,
        "previous": previous,
        "learned": learned,
        "changed": (learned - previous).abs() > f64::EPSILON,
        "observed_ms": (observed * 1000.0).round() as i64,
        "budget_ms": (learned * 1000.0).round() as i64,
        "previous_ms": (previous * 1000.0).round() as i64,
        "ceiling_ms": (ceiling * 1000.0).round() as i64,
    })
}

/// Refine only empty or unqualified outages when fresh home evidence is present.
pub fn codex_native_recheck_home_failure(issue: &str, home_issue: &str) -> String {
    if !home_issue.is_empty()
        && matches!(
            issue,
            "" | "codex_command_unavailable"
                | "codex_command_timeout"
                | "codex_command_missing"
                | "codex_not_signed_in"
                | "codex_credentials_unreadable"
                | "codex_access_expired"
        )
    {
        return home_issue.to_owned();
    }
    issue.to_owned()
}

/// Validate `initialize` hello result and extract absolute `codexHome`.
pub fn codex_native_validate_hello(hello: &Value) -> Value {
    let root = hello.get("codexHome").and_then(Value::as_str);
    match root {
        Some(r) if r.len() <= 4096 && Path::new(r).is_absolute() => {
            json!({"ok": true, "codex_home": r})
        }
        _ => json!({"ok": false, "issue": "codex_command_unsupported"}),
    }
}

/// Extract policy settings from `config/read` and `configRequirements/read` responses.
pub fn codex_native_extract_policy(config_resp: &Value, req_resp: &Value) -> Value {
    let Some(config) = config_resp.get("config").and_then(Value::as_object) else {
        return json!({"ok": false, "issue": "codex_command_invalid_response"});
    };
    let req_val = req_resp.get("requirements").unwrap_or(&Value::Null);
    let requirements = if req_val.is_null() {
        Map::new()
    } else if let Some(obj) = req_val.as_object() {
        obj.clone()
    } else {
        return json!({"ok": false, "issue": "codex_command_invalid_response"});
    };

    let mut settings = Map::new();
    for key in ["forced_login_method", "forced_chatgpt_workspace_id"] {
        if let Some(v) = config.get(key) {
            settings.insert(key.to_owned(), v.clone());
        }
    }
    if let Some(store) = requirements
        .get("cliAuthCredentialsStore")
        .filter(|v| !v.is_null())
    {
        settings.insert("cli_auth_credentials_store".to_owned(), store.clone());
    }
    if let Some(methods) = requirements
        .get("allowedLoginMethods")
        .filter(|v| !v.is_null())
    {
        let Some(arr) = methods.as_array() else {
            return json!({"ok": false, "issue": "codex_command_invalid_response"});
        };
        if arr.len() > 16 || !arr.iter().all(Value::is_string) {
            return json!({"ok": false, "issue": "codex_command_invalid_response"});
        }
        if !arr.iter().any(|v| v.as_str() == Some("chatgpt")) {
            return json!({"ok": false, "issue": "login_method_restricted"});
        }
    }
    if let Some(base) = requirements.get("chatgptBaseUrl").filter(|v| !v.is_null()) {
        if base.as_str() != Some("https://chatgpt.com") {
            return json!({"ok": false, "issue": "login_method_restricted"});
        }
    }
    json!({"ok": true, "settings": Value::Object(settings)})
}

/// Validate `account/read` renewal reply.
pub fn codex_native_validate_account(account_resp: &Value) -> Value {
    let ok = account_resp
        .get("account")
        .and_then(Value::as_object)
        .and_then(|a| a.get("type"))
        .and_then(Value::as_str)
        == Some("chatgpt");
    if ok {
        json!({"ok": true})
    } else {
        json!({"ok": false, "issue": "not_chatgpt_login"})
    }
}

/// Collect bounded non-secret metadata stamps across known shell & Codex config files.
pub fn codex_native_source_revision(
    environment: &Map<String, Value>,
    home: &str,
    codex_home: &str,
    shell: Option<&str>,
    executable: Option<&str>,
) -> Value {
    let home_path = PathBuf::from(home);
    let codex_root = PathBuf::from(codex_home);
    let shell_root = environment
        .get("ZDOTDIR")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path.clone());
    let xdg_root = environment
        .get("XDG_CONFIG_HOME")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path.join(".config"));

    let mut paths: Vec<PathBuf> = Vec::with_capacity(24);
    for name in [".profile", ".bashrc", ".bash_profile", ".bash_login"] {
        paths.push(home_path.join(name));
    }
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
        paths.push(shell_root.join(name));
    }
    paths.push(xdg_root.join("fish").join("config.fish"));
    paths.push(codex_root.join("config.toml"));
    paths.push(codex_root.join("requirements.toml"));
    paths.push(PathBuf::from("/etc/codex/requirements.toml"));
    paths.push(PathBuf::from("/etc/codex/managed_config.toml"));
    paths.push(PathBuf::from("/etc/codex/config.toml"));
    paths.push(PathBuf::from("/etc/profile"));
    paths.push(PathBuf::from("/etc/bash.bashrc"));
    paths.push(PathBuf::from(
        "/Library/Managed Preferences/com.openai.codex.plist",
    ));
    paths.push(home_path.join("Library/Preferences/com.openai.codex.plist"));
    if let Some(sh) = shell.filter(|s| !s.is_empty()) {
        paths.push(PathBuf::from(sh));
    }
    if let Some(exe) = executable.filter(|s| !s.is_empty()) {
        paths.push(PathBuf::from(exe));
    }

    let mut stamps: Vec<Value> = Vec::with_capacity(paths.len());
    for path in paths {
        let pstr = path.to_string_lossy().into_owned();
        let link = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                stamps.push(json!([pstr, null]));
                continue;
            }
            Err(err) => {
                return json!({
                    "ok": false,
                    "errno": err.raw_os_error(),
                    "error": err.to_string(),
                });
            }
        };
        let target = if link.file_type().is_symlink() {
            match fs::metadata(&path) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    stamps.push(json!([pstr, null]));
                    continue;
                }
                Err(err) => {
                    return json!({
                        "ok": false,
                        "errno": err.raw_os_error(),
                        "error": err.to_string(),
                    });
                }
            }
        } else {
            link.clone()
        };
        stamps.push(json!([pstr, meta_stamp(&link), meta_stamp(&target)]));
    }
    json!({"ok": true, "stamps": stamps})
}

#[cfg(unix)]
fn meta_stamp(meta: &fs::Metadata) -> Value {
    let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
    let ctime_ns = meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128;
    json!([
        meta.dev(),
        meta.ino(),
        mtime_ns.to_string(),
        ctime_ns.to_string(),
        meta.size(),
        meta.mode(),
        meta.uid(),
    ])
}

#[cfg(not(unix))]
fn meta_stamp(meta: &fs::Metadata) -> Value {
    json!([meta.len(), meta.is_file(), meta.is_dir()])
}

/// Pure publication decision for `codex_command_login.run_probe`.
pub fn codex_native_decide_publication(
    context: &Value,
    fresh_home_issue: &str,
    entry_home_unverifiable: bool,
    startup_exhausted: bool,
    exhausted_until: f64,
    session_born: Option<f64>,
    now: f64,
    context_ttl: f64,
    context_max_age: f64,
) -> Value {
    let raw_issue = context
        .get("shared_login_issue")
        .and_then(Value::as_str)
        .unwrap_or("");
    let issue = codex_native_recheck_home_failure(raw_issue, fresh_home_issue);
    let final_context = if issue.is_empty() {
        context.clone()
    } else {
        json!({"shared_login_issue": issue})
    };
    let fresh_home_unverifiable = matches!(
        fresh_home_issue,
        HOME_UNAVAILABLE_ISSUE | "codex_command_unavailable"
    );

    let (set_verified_limit, clear_verified, close_session) = if issue.is_empty() {
        let base = session_born.unwrap_or(now);
        (Some(base + context_max_age), false, false)
    } else if entry_home_unverifiable
        || fresh_home_unverifiable
        || issue == HOME_UNAVAILABLE_ISSUE
        || !is_transient_native_issue(&issue)
    {
        (None, true, true)
    } else {
        (None, false, false)
    };

    let lifetime = if issue.is_empty() {
        context_ttl
    } else if fresh_home_unverifiable {
        0.0
    } else if startup_exhausted && issue == "codex_command_timeout" {
        (exhausted_until - now).max(5.0)
    } else {
        5.0
    };

    json!({
        "context": final_context,
        "issue": issue,
        "set_verified_limit": set_verified_limit,
        "clear_verified": clear_verified,
        "close_session": close_session,
        "lifetime": lifetime,
    })
}

/// Pure file-based Codex login reader & validator (`packages/tofu-oauth/src`).
pub fn codex_read_file_login(
    expected_account_id: &str,
    codex_home: Option<&str>,
    home_dir: &str,
    command_settings: Option<&Map<String, Value>>,
    command_verified: bool,
    expected_uid: Option<u32>,
    is_windows: bool,
    now: f64,
) -> Value {
    let root = match codex_home.filter(|s| !s.is_empty()) {
        Some(ch) => PathBuf::from(ch),
        None => PathBuf::from(home_dir).join(".codex"),
    };
    if !root.is_absolute() {
        return json!({"shared_login_issue": "invalid_codex_home"});
    }

    let mut resolved_root: Option<PathBuf> = None;
    let config_path = root.join("config.toml");
    let mut settings = Map::new();
    if config_path.symlink_metadata().is_ok() {
        let target =
            match resolve_target(&root, "config.toml", command_verified, &mut resolved_root) {
                Ok(p) => p,
                Err(issue) => return json!({"shared_login_issue": issue}),
            };
        let bytes = match read_private_file(&target, expected_uid, is_windows) {
            Ok(b) => b,
            Err(issue) => return json!({"shared_login_issue": issue}),
        };
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => return json!({"shared_login_issue": "codex_credentials_unreadable"}),
        };
        match parse_codex_config_toml(&text) {
            Ok(parsed) => settings = parsed,
            Err(_) => return json!({"shared_login_issue": "codex_credentials_unreadable"}),
        }
    }
    if let Some(extra) = command_settings {
        for (k, v) in extra {
            settings.insert(k.clone(), v.clone());
        }
    }

    let store_mode = settings
        .get("cli_auth_credentials_store")
        .unwrap_or(&Value::String("file".to_owned()))
        .clone();
    if store_mode.as_str() != Some("file") {
        return json!({"shared_login_issue": "credential_store_unsupported"});
    }
    if let Some(forced) = settings.get("forced_login_method").filter(|v| !v.is_null()) {
        if forced.as_str() != Some("chatgpt") {
            return json!({"shared_login_issue": "login_method_restricted"});
        }
    }

    let auth_target = match resolve_target(&root, "auth.json", command_verified, &mut resolved_root)
    {
        Ok(p) => p,
        Err(issue) => return json!({"shared_login_issue": issue}),
    };
    let auth_bytes = match read_private_file(&auth_target, expected_uid, is_windows) {
        Ok(b) => b,
        Err(issue) => return json!({"shared_login_issue": issue}),
    };
    let data: Value = match serde_json::from_slice(&auth_bytes) {
        Ok(v) => v,
        Err(_) => return json!({"shared_login_issue": "codex_credentials_unreadable"}),
    };
    let Some(obj) = data.as_object() else {
        return json!({"shared_login_issue": "not_chatgpt_login"});
    };
    if let Some(mode) = obj.get("auth_mode").filter(|v| !v.is_null()) {
        if mode.as_str() != Some("chatgpt") {
            return json!({"shared_login_issue": "not_chatgpt_login"});
        }
    }
    let Some(tokens) = obj.get("tokens").and_then(Value::as_object) else {
        return json!({"shared_login_issue": "not_chatgpt_login"});
    };
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 65536);
    let claims = access.and_then(decode_jwt_payload).unwrap_or_default();
    let identity = tokens
        .get("id_token")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 65536)
        .and_then(decode_jwt_payload)
        .unwrap_or_default();

    let auth_val = claims
        .get("https://api.openai.com/auth")
        .unwrap_or(&Value::Null);
    let auth = if auth_val.is_null() {
        Map::new()
    } else if let Some(m) = auth_val.as_object() {
        m.clone()
    } else {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    };
    let id_auth_val = identity
        .get("https://api.openai.com/auth")
        .unwrap_or(&Value::Null);
    let identity_auth = if id_auth_val.is_null() {
        Map::new()
    } else if let Some(m) = id_auth_val.as_object() {
        m.clone()
    } else {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    };

    let account = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            auth.get("chatgpt_account_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let Some(account) = account else {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    };
    if account.len() > 256 {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    }
    for declared in [
        auth.get("chatgpt_account_id").and_then(Value::as_str),
        identity_auth
            .get("chatgpt_account_id")
            .and_then(Value::as_str),
    ] {
        if let Some(d) = declared.filter(|s| !s.is_empty()) {
            if d != account {
                return json!({"shared_login_issue": "account_mismatch"});
            }
        }
    }
    let forced_ws = settings
        .get("forced_chatgpt_workspace_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let required = forced_ws.or({
        if expected_account_id.is_empty() {
            None
        } else {
            Some(expected_account_id)
        }
    });
    if required.is_some_and(|r| r != account)
        || (!expected_account_id.is_empty() && account != expected_account_id)
    {
        return json!({"shared_login_issue": "account_changed"});
    }
    let Some(expire) = claims.get("exp").and_then(as_finite_f64) else {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    };
    if expire <= 0.0 {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    }
    if expire <= now {
        return json!({
            "shared_login_issue": "codex_access_expired",
            "account_id": account,
        });
    }
    let Some(access_token) = access else {
        return json!({"shared_login_issue": "codex_credentials_unreadable"});
    };
    let email: String = identity
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(320)
        .collect();
    let plan_type: String = auth
        .get("chatgpt_plan_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            identity_auth
                .get("chatgpt_plan_type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
    json!({
        "access_token": access_token,
        "account_id": account,
        "expire": expire,
        "email": email,
        "plan_type": plan_type,
        "credential_source": "local_codex",
        "shared_login_issue": "",
    })
}

fn resolve_target(
    root: &Path,
    name: &str,
    command_verified: bool,
    resolved_root: &mut Option<PathBuf>,
) -> Result<PathBuf, &'static str> {
    if !command_verified {
        let candidate = root.join(name);
        let meta = fs::symlink_metadata(&candidate).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "codex_not_signed_in"
            } else {
                "codex_credentials_unreadable"
            }
        })?;
        if meta.file_type().is_symlink() {
            return Err("codex_credentials_unreadable");
        }
        return Ok(candidate);
    }
    let candidate = match resolved_root.as_deref() {
        Some(existing) => existing.join(name),
        None => {
            let canon = fs::canonicalize(root).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    "codex_not_signed_in"
                } else {
                    "codex_credentials_unreadable"
                }
            })?;
            resolved_root.insert(canon).join(name)
        }
    };
    let meta = fs::symlink_metadata(&candidate).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "codex_not_signed_in"
        } else {
            "codex_credentials_unreadable"
        }
    })?;
    if meta.file_type().is_symlink() {
        fs::canonicalize(&candidate).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "codex_not_signed_in"
            } else {
                "codex_credentials_unreadable"
            }
        })
    } else {
        Ok(candidate)
    }
}

fn open_bounded_regular_file(path: &Path) -> std::io::Result<(fs::File, fs::Metadata)> {
    #[cfg(unix)]
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    #[cfg(not(unix))]
    let file = {
        let link_meta = fs::symlink_metadata(path)?;
        if link_meta.file_type().is_symlink() || !link_meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        fs::File::open(path)?
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if info.len() > MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }
    Ok((file, info))
}

fn read_bounded_file(file: fs::File) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut data)?;
    if (data.len() as u64) > MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }
    Ok(data)
}

/// Read a regular non-symlink file without blocking on FIFOs, bounded by [`MAX_FILE_BYTES`].
///
/// Intentionally omits UID and `0o022` mode checks for non-secret config and cache files;
/// callers reading credentials must use [`read_private_file`].
pub(crate) fn read_bounded_regular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let (file, _) = open_bounded_regular_file(path)?;
    read_bounded_file(file)
}

pub(crate) fn read_private_file(
    path: &Path,
    expected_uid: Option<u32>,
    is_windows: bool,
) -> Result<Vec<u8>, &'static str> {
    let (file, info) = open_bounded_regular_file(path).map_err(|e| {
        #[cfg(unix)]
        if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENXIO)) {
            return "codex_credentials_unreadable";
        }
        if e.kind() == std::io::ErrorKind::NotFound {
            "codex_not_signed_in"
        } else {
            "codex_credentials_unreadable"
        }
    })?;
    #[cfg(unix)]
    if !is_windows {
        if let Some(uid) = expected_uid {
            if info.uid() != uid {
                return Err("codex_credentials_unreadable");
            }
        }
        if (info.mode() & 0o022) != 0 {
            return Err("codex_credentials_unreadable");
        }
    }
    #[cfg(not(unix))]
    let _ = (expected_uid, is_windows);

    read_bounded_file(file).map_err(|_| "codex_credentials_unreadable")
}

/// Minimal top-level TOML parser for Codex `config.toml`.
///
/// Extracts only top-level keys (such as `cli_auth_credentials_store`) while
/// tolerating standard TOML `[table]` / `[[array_of_tables]]` bodies (including
/// inline tables `{ ... }`, multiline arrays, and dotted keys) that live Codex
/// installations commonly write under `[mcp_servers.*]` or `[projects.*]`.
fn parse_codex_config_toml(src: &str) -> Result<Map<String, Value>, ()> {
    let mut top = Map::new();
    let mut in_table = false;
    for raw_line in src.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if in_table {
                // Inside a sub-table, lines starting with `[` may be a new table header
                // or a continuation line inside a multiline array.
                continue;
            }
            if !line.ends_with(']') {
                return Err(());
            }
            in_table = true;
            continue;
        }
        if in_table {
            // Sub-table bodies are ignored by Codex credential resolution.
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            return Err(());
        };
        let key = lhs.trim();
        if key.is_empty() {
            return Err(());
        }
        let val = parse_toml_value(rhs.trim())?;
        let unquoted_key = if (key.starts_with('"') && key.ends_with('"') && key.len() >= 2)
            || (key.starts_with('\'') && key.ends_with('\'') && key.len() >= 2)
        {
            key[1..key.len() - 1].to_owned()
        } else if key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            key.to_owned()
        } else {
            return Err(());
        };
        top.insert(unquoted_key, val);
    }
    Ok(top)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn parse_toml_value(rhs: &str) -> Result<Value, ()> {
    if rhs.starts_with('"') && rhs.ends_with('"') && rhs.len() >= 2 {
        return serde_json::from_str::<String>(rhs)
            .map(Value::String)
            .map_err(|_| ());
    }
    if rhs.starts_with('\'') && rhs.ends_with('\'') && rhs.len() >= 2 {
        return Ok(Value::String(rhs[1..rhs.len() - 1].to_owned()));
    }
    if rhs == "true" {
        return Ok(Value::Bool(true));
    }
    if rhs == "false" {
        return Ok(Value::Bool(false));
    }
    if let Ok(i) = rhs.replace('_', "").parse::<i64>() {
        return Ok(Value::from(i));
    }
    if let Ok(f) = rhs.replace('_', "").parse::<f64>() {
        if f.is_finite() {
            return Ok(json!(f));
        }
    }
    if rhs.starts_with('[') && rhs.ends_with(']') {
        let inner = rhs[1..rhs.len() - 1].trim();
        if inner.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }
        let mut items = Vec::new();
        for part in inner.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            items.push(parse_toml_value(trimmed)?);
        }
        return Ok(Value::Array(items));
    }
    Err(())
}

/// Filter desktop agents to online owner-scoped agents advertising `codex_login == 1`.
pub fn codex_shared_filter_agents(agents: &[Value], owner: i64) -> Vec<Value> {
    let owner_str = owner.to_string();
    agents
        .iter()
        .filter(|a| {
            a.get("online").and_then(Value::as_bool) == Some(true)
                && a.get("user_id").and_then(Value::as_str) == Some(owner_str.as_str())
                && a.get("capabilities")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get("codex_login"))
                    .and_then(|v| v.as_i64())
                    == Some(1)
        })
        .cloned()
        .collect()
}

/// Validate a shared Codex reference before resolving local or desktop source.
pub fn codex_shared_validate_reference(reference: &Value, local_owner_id: Option<i64>) -> Value {
    let Some(obj) = reference.as_object() else {
        return json!({"ok": false, "issue": "invalid_reference"});
    };
    let owner_val = obj.get("owner_user_id");
    let owner = match owner_val.and_then(|v| if v.is_boolean() { None } else { v.as_i64() }) {
        Some(o) if o > 0 => o,
        _ => return json!({"ok": false, "issue": "invalid_reference"}),
    };
    let Some(resolved_owner) = local_owner_id else {
        return json!({"ok": false, "issue": "owner_unavailable"});
    };
    if owner != resolved_owner {
        return json!({"ok": false, "issue": "owner_mismatch"});
    }
    let Some(account) = obj
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json!({"ok": false, "issue": "invalid_reference"});
    };
    match obj.get("kind").and_then(Value::as_str) {
        Some("local") => json!({
            "ok": true,
            "kind": "local",
            "owner": resolved_owner,
            "account": account,
            "agent_id": "",
        }),
        Some("desktop") => {
            if let Some(agent_id) = obj.get("agent_id").and_then(Value::as_str) {
                json!({
                    "ok": true,
                    "kind": "desktop",
                    "owner": resolved_owner,
                    "account": account,
                    "agent_id": agent_id,
                    "ref_owner": owner,
                })
            } else {
                json!({"ok": false, "issue": "invalid_reference"})
            }
        }
        _ => json!({"ok": false, "issue": "invalid_reference"}),
    }
}

/// Classify the outcome of `codex_shared_login.recover_bound_access`.
pub fn codex_shared_classify_recovery(
    snapshot: &Value,
    reference: &Value,
) -> Result<Value, OAuthError> {
    let issue = snapshot
        .get("shared_login_issue")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("credential_unavailable");
    let recovered = snapshot
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let source = reference
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| matches!(*k, "local" | "desktop"))
        .unwrap_or("unknown");
    if recovered {
        return Ok(json!({
            "action": "return_snapshot",
            "source": source,
            "recovered": true,
            "issue": "",
        }));
    }
    if matches!(
        issue,
        "codex_access_expired" | "codex_not_signed_in" | "not_chatgpt_login"
    ) {
        return Ok(json!({
            "action": "return_none",
            "source": source,
            "recovered": false,
            "issue": issue,
        }));
    }
    Ok(json!({
        "action": "raise_unavailable",
        "source": source,
        "recovered": false,
        "issue": issue,
        "transient": is_transient_shared_issue(issue),
    }))
}

/// Decide the reconciliation action for `codex_shared_login.reconcile_shared_login`.
pub fn codex_shared_decide_reconcile(
    stored: Option<&Value>,
    file_exists: bool,
    explicit: bool,
    shared_disabled: bool,
    now: f64,
) -> Value {
    if !explicit && shared_disabled {
        return json!({"action": "skip"});
    }
    let stored_obj = stored.and_then(Value::as_object);
    if stored_obj.is_none() && file_exists {
        return json!({"action": "skip"});
    }
    if let Some(obj) = stored_obj {
        if let Some(reference) = obj.get("codex_shared_reference").filter(|v| v.is_object()) {
            return json!({"action": "resolve_ref", "reference": reference});
        }
        let expected = obj
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let expired = obj
            .get("expire")
            .and_then(as_finite_f64)
            .is_some_and(|exp| exp <= now);
        let invalidated = obj
            .get("refresh_invalidated_at")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false) && v != &json!(0));
        if explicit && expected.is_some() && (expired || invalidated) {
            return json!({
                "action": "discover",
                "expected_account_id": expected.unwrap_or(""),
            });
        }
        return json!({"action": "skip"});
    }
    json!({"action": "discover", "expected_account_id": ""})
}

/// Validate `NativeCodexCredentialResolver._source` and compute canonical binding identity.
pub fn validate_native_codex_source(
    stored: Option<&Value>,
    boundary_owner: i64,
    boundary_tenant: &str,
    fallback_local_owner: Option<i64>,
    shared_owner_matches_local: bool,
) -> Result<Value, OAuthError> {
    let Some(obj) = stored.and_then(Value::as_object) else {
        return Err(OAuthError::credential_unavailable(
            "credential_source_unavailable",
            "tofu_oauth",
            true,
        ));
    };
    if let Some(reference) = obj.get("codex_shared_reference").and_then(Value::as_object) {
        if !shared_owner_matches_local {
            return Err(OAuthError::credential_unavailable(
                "credential_source_binding",
                "tofu_oauth",
                false,
            ));
        }
        let owner =
            reference.get("owner_user_id").and_then(
                |v| {
                    if v.is_boolean() {
                        None
                    } else {
                        v.as_i64()
                    }
                },
            );
        let tenant = reference
            .get("tenant_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(account) = reference
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|s| {
                !s.is_empty() && owner == Some(boundary_owner) && tenant == boundary_tenant
            })
        else {
            return Err(OAuthError::credential_unavailable(
                "credential_source_binding",
                "tofu_oauth",
                false,
            ));
        };
        let canonical = canonical_sorted_json(&Value::Object(reference.clone()));
        let digest = sha256_hex(canonical.as_bytes());
        return Ok(json!({
            "account": account,
            "identity": ["shared", digest],
        }));
    }

    let raw_owner = obj.get("owner_user_id");
    let owner = if raw_owner.is_none() || raw_owner.is_some_and(Value::is_null) {
        fallback_local_owner
    } else {
        raw_owner.and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
    };
    let tenant = obj.get("tenant_id").and_then(Value::as_str).unwrap_or("");
    let Some(acc) = obj
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && owner == Some(boundary_owner) && tenant == boundary_tenant)
    else {
        return Err(OAuthError::credential_unavailable(
            "credential_source_binding",
            "tofu_oauth",
            false,
        ));
    };
    Ok(json!({
        "account": acc,
        "identity": ["owned", raw_owner.cloned().unwrap_or(Value::Null), tenant, acc],
    }))
}

fn canonical_sorted_json(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k, val.clone());
            }
            let mut out = String::from("{");
            for (i, (k, val)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push_str(": ");
                out.push_str(&canonical_sorted_json(val));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&canonical_sorted_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Validate an account-bound Codex credential snapshot against its revalidated subject fingerprint.
pub fn validate_codex_account_snapshot(
    stored: Option<&Map<String, Value>>,
    expected_subject: &str,
) -> Result<Value, OAuthError> {
    let Some(snap) = extract_codex_access_snapshot(stored) else {
        return Err(OAuthError::credential_unavailable(
            "credential_source_binding",
            "tofu_oauth",
            false,
        ));
    };
    if snap.bearer_account_id.is_empty() || snap.account_id != snap.bearer_account_id {
        return Err(OAuthError::credential_unavailable(
            "credential_source_binding",
            "tofu_oauth",
            false,
        ));
    }
    let subject = account_fingerprint(&snap.bearer_account_id);
    if !constant_time_eq(subject.as_bytes(), expected_subject.as_bytes()) {
        return Err(OAuthError::credential_unavailable(
            "credential_source_binding",
            "tofu_oauth",
            false,
        ));
    }
    Ok(json!({
        "access_token": snap.access_token,
        "account_id": snap.account_id,
        "bearer_account_id": snap.bearer_account_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceiling_and_budget_learning_match_spec() {
        let ok = codex_native_validate_ceiling("12.5", 4.0, 30.0, 300.0);
        assert_eq!(ok["value"], json!(12.5));
        assert_eq!(ok["valid"], json!(true));
        let bad = codex_native_validate_ceiling("3.9", 4.0, 30.0, 300.0);
        assert_eq!(bad["value"], json!(30.0));
        assert_eq!(bad["valid"], json!(false));

        let learned = codex_native_learn_budget(&[], "p1", 9.0, 4.0, 30.0, 0.75, 16);
        assert_eq!(learned["learned"], json!(18.0));
        let decayed = codex_native_learn_budget(
            learned["entries"].as_array().unwrap(),
            "p1",
            1.0,
            4.0,
            30.0,
            0.75,
            16,
        );
        assert_eq!(decayed["learned"], json!(13.5));
    }

    #[test]
    fn policy_extraction_enforces_chatgpt_restrictions() {
        let ok = codex_native_extract_policy(
            &json!({"config": {"forced_login_method": "chatgpt"}}),
            &json!({"requirements": {"allowedLoginMethods": ["chatgpt"]}}),
        );
        assert_eq!(ok["ok"], json!(true));

        let restricted = codex_native_extract_policy(
            &json!({"config": {}}),
            &json!({"requirements": {"allowedLoginMethods": ["api"]}}),
        );
        assert_eq!(restricted["issue"], json!("login_method_restricted"));

        // Non-official chatgptBaseUrl is restricted; oversized or non-string allowedLoginMethods is invalid.
        let bad_base = codex_native_extract_policy(
            &json!({"config": {}}),
            &json!({"requirements": {"chatgptBaseUrl": "https://evil.example"}}),
        );
        assert_eq!(bad_base["issue"], json!("login_method_restricted"));
        let non_str = codex_native_extract_policy(
            &json!({"config": {}}),
            &json!({"requirements": {"allowedLoginMethods": [123]}}),
        );
        assert_eq!(non_str["issue"], json!("codex_command_invalid_response"));

        // Hello validation rejects relative or oversized paths.
        assert_eq!(
            codex_native_validate_hello(&json!({"codexHome": "/home/u/.codex"}))["ok"],
            true
        );
        assert_eq!(
            codex_native_validate_hello(&json!({"codexHome": "relative/.codex"}))["issue"],
            "codex_command_unsupported"
        );
        assert_eq!(
            codex_native_validate_account(&json!({"account": {"type": "api_key"}}))["issue"],
            "not_chatgpt_login"
        );
    }

    #[test]
    fn toml_parser_handles_top_level_sections_arrays_comments_and_rejects_malformed() {
        let parsed = parse_codex_config_toml(
            "# comment\n\
             cli_auth_credentials_store = \"file\" # inline comment\n\
             'forced_chatgpt_workspace_id' = 'ws#123' # hash inside single quotes\n\
             retries = 1_000\n\
             enabled = true\n\
             tags = [\"a\", 'b', 2]\n\
             [nested]\n\
             cli_auth_credentials_store = \"keyring\"\n\
             [mcp_servers.demo]\n\
             env = { FOO = \"bar\", NUM = 1 }\n\
             args = [\n\
               \"--flag\",\n\
               \"value\",\n\
             ]\n",
        )
        .unwrap();
        assert_eq!(
            parsed.get("cli_auth_credentials_store"),
            Some(&json!("file"))
        );
        assert_eq!(
            parsed.get("forced_chatgpt_workspace_id"),
            Some(&json!("ws#123"))
        );
        assert_eq!(parsed.get("retries"), Some(&json!(1000)));
        assert_eq!(parsed.get("enabled"), Some(&json!(true)));
        assert_eq!(parsed.get("tags"), Some(&json!(["a", "b", 2])));

        // Malformed section header, missing '=', and unquoted invalid value fail cleanly.
        assert_eq!(parse_codex_config_toml("[unclosed"), Err(()));
        assert_eq!(parse_codex_config_toml("no_equals_sign"), Err(()));
        assert_eq!(parse_codex_config_toml("k = not_a_value"), Err(()));
        assert_eq!(parse_codex_config_toml("bad key! = \"x\""), Err(()));
    }

    #[test]
    fn child_env_sanitization_lru_budget_eviction_and_shared_login_reconcile() {
        // Child env strips API keys & OPENAI_IDENTITY_* secrets and pins HOME/PWD.
        let raw_env = json!({
            "OPENAI_API_KEY": "sk-secret",
            "CODEX_API_KEY": "sk-secret-2",
            "CODEX_ACCESS_TOKEN": "tok-secret",
            "OPENAI_IDENTITY_TOKEN": "id-secret",
            "CODEX_HOME": "/custom/.codex",
            "PATH": "/usr/bin"
        })
        .as_object()
        .unwrap()
        .clone();
        let res = codex_native_child_env_and_revision(&raw_env, "/home/u", Some("/bin/zsh"));
        let env = res["env"].as_object().unwrap();
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("CODEX_API_KEY"));
        assert!(!env.contains_key("CODEX_ACCESS_TOKEN"));
        assert!(!env.contains_key("OPENAI_IDENTITY_TOKEN"));
        assert_eq!(env["TOFU_CODEX_NATIVE_HOME"], "/custom/.codex");
        assert_eq!(env["HOME"], "/home/u");
        assert_eq!(env["SHELL"], "/bin/zsh");
        assert_eq!(res["revision"].as_str().unwrap().len(), 64);

        // LRU eviction keeps at most max_entries and clamps to ceiling.
        let e1 = codex_native_learn_budget(&[], "p1", 10.0, 4.0, 20.0, 0.75, 2);
        let e2 = codex_native_learn_budget(
            e1["entries"].as_array().unwrap(),
            "p2",
            25.0,
            4.0,
            20.0,
            0.75,
            2,
        );
        assert_eq!(e2["learned"], 20.0);
        let e3 = codex_native_learn_budget(
            e2["entries"].as_array().unwrap(),
            "p3",
            8.0,
            4.0,
            20.0,
            0.75,
            2,
        );
        let keys: Vec<&str> = e3["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[0].as_str().unwrap())
            .collect();
        assert_eq!(keys, vec!["p2", "p3"]);

        // Shared reference validation enforces positive non-bool owner, account_id, and kind.
        assert_eq!(
            codex_shared_validate_reference(
                &json!({"owner_user_id": true, "account_id": "a1", "kind": "local"}),
                Some(1),
            )["issue"],
            "invalid_reference"
        );
        assert_eq!(
            codex_shared_validate_reference(
                &json!({"owner_user_id": 1, "account_id": "a1", "kind": "local"}),
                None,
            )["issue"],
            "owner_unavailable"
        );
        let valid_desk = codex_shared_validate_reference(
            &json!({"owner_user_id": 1, "account_id": "a1", "kind": "desktop", "agent_id": "ag-1"}),
            Some(1),
        );
        assert_eq!(valid_desk["ok"], true);
        assert_eq!(valid_desk["agent_id"], "ag-1");
        let mismatch = codex_shared_validate_reference(
            &json!({"owner_user_id": 2, "account_id": "a1", "kind": "local"}),
            Some(1),
        );
        assert_eq!(mismatch["ok"], false);
        assert_eq!(mismatch["issue"], "owner_mismatch");

        // Native source validation rejects cross-owner/cross-tenant bindings.
        let cross_tenant = validate_native_codex_source(
            Some(&json!({"owner_user_id": 1, "tenant_id": "tenant-a", "account_id": "acc-1"})),
            1,
            "tenant-b",
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            cross_tenant.error_type(),
            "SubscriptionCredentialUnavailableError"
        );
        assert_eq!(cross_tenant.message(), "credential_source_binding");

        // Reconcile decision respects shared_disabled when implicit, discovers when explicit & expired.
        assert_eq!(
            codex_shared_decide_reconcile(None, false, false, true, 1000.0)["action"],
            "skip"
        );
        let disc = codex_shared_decide_reconcile(
            Some(&json!({"account_id": "acc-1", "expire": 500.0})),
            true,
            true,
            true,
            1000.0,
        );
        assert_eq!(disc["action"], "discover");
        assert_eq!(disc["expected_account_id"], "acc-1");

        // Publication decision closes session & clears verified on non-transient issue.
        let pub_dec = codex_native_decide_publication(
            &json!({"shared_login_issue": "login_method_restricted"}),
            "",
            false,
            false,
            0.0,
            Some(900.0),
            1000.0,
            60.0,
            300.0,
        );
        assert_eq!(pub_dec["clear_verified"], true);
        assert_eq!(pub_dec["close_session"], true);
    }

    #[cfg(unix)]
    #[test]
    fn read_private_file_rejects_symlink_and_fifo_without_blocking() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "tofu-oauth-codex-private-file-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let regular = dir.join("auth.json");
        fs::write(&regular, b"{\"ok\":true}").unwrap();
        fs::set_permissions(&regular, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_private_file(&regular, None, false),
            Ok(b"{\"ok\":true}".to_vec())
        );

        let writable = dir.join("group_writable.json");
        fs::write(&writable, b"{}").unwrap();
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o620)).unwrap();
        assert_eq!(
            read_private_file(&writable, None, false),
            Err("codex_credentials_unreadable")
        );

        assert_eq!(
            read_private_file(&dir.join("missing.json"), None, false),
            Err("codex_not_signed_in")
        );

        let link = dir.join("auth-link.json");
        symlink(&regular, &link).unwrap();
        assert_eq!(
            read_private_file(&link, None, false),
            Err("codex_credentials_unreadable")
        );

        let dangling = dir.join("dangling-link.json");
        symlink(dir.join("does-not-exist"), &dangling).unwrap();
        assert_eq!(
            read_private_file(&dangling, None, false),
            Err("codex_credentials_unreadable")
        );

        let fifo = dir.join("auth.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed: {status:?}");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_private_file(&fifo_clone, None, false));
        });
        let res = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_private_file blocked on FIFO");
        assert_eq!(res, Err("codex_credentials_unreadable"));

        let owner_uid = fs::metadata(&regular).unwrap().uid();
        assert_eq!(
            read_private_file(&regular, Some(owner_uid ^ 1), false),
            Err("codex_credentials_unreadable")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_bounded_regular_file_allows_non_private_mode_and_rejects_special_or_oversized() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "tofu-oauth-codex-bounded-file-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let shared = dir.join("config.json");
        fs::write(&shared, b"{\"ok\":true}").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(
            read_bounded_regular_file(&shared).unwrap(),
            b"{\"ok\":true}".to_vec()
        );

        let exact = dir.join("exact.bin");
        fs::write(&exact, vec![b'x'; MAX_FILE_BYTES as usize]).unwrap();
        assert_eq!(
            read_bounded_regular_file(&exact).unwrap().len() as u64,
            MAX_FILE_BYTES
        );

        let oversize = dir.join("oversize.bin");
        fs::write(&oversize, vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert_eq!(
            read_bounded_regular_file(&oversize).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        assert_eq!(
            read_bounded_regular_file(&dir.join("missing.json"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        let link = dir.join("link.json");
        symlink(&shared, &link).unwrap();
        assert_eq!(
            read_bounded_regular_file(&link).unwrap_err().raw_os_error(),
            Some(libc::ELOOP)
        );

        let dangling = dir.join("dangling.json");
        symlink(dir.join("absent.json"), &dangling).unwrap();
        let dangling_err = read_bounded_regular_file(&dangling).unwrap_err();
        assert_eq!(dangling_err.raw_os_error(), Some(libc::ELOOP));
        assert_ne!(dangling_err.kind(), std::io::ErrorKind::NotFound);

        let subdir = dir.join("subdir");
        fs::create_dir(&subdir).unwrap();
        assert_eq!(
            read_bounded_regular_file(&subdir).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );

        let fifo = dir.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed: {status:?}");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_bounded_regular_file(&fifo_clone));
        });
        let fifo_err = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read_bounded_regular_file blocked on FIFO")
            .unwrap_err();
        assert_eq!(fifo_err.kind(), std::io::ErrorKind::InvalidInput);

        let _ = fs::remove_dir_all(&dir);
    }
}
