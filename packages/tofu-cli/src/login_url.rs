//! Native Rust `tofu ctl login-url` implementation replacing `tofu ctl login-url`.
//!
//! Resolves the browser origin, checks `packages/tofu-front-rs/host/src/auth_mode.rs`-compatible auth mode
//! (`TOFU_AUTH_MODE` -> `<data_dir>/config/auth.json` -> `open`), and reads/validates
//! `<data_dir>/config/.first_run_token` only when explicitly requested by an operator.

use crate::ctl::CtlConfig;
use crate::http_client::percent_encode;
use serde_json::{json, Value};
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::python_pretty;
use tofu_manager::resource_policy;

const MAX_TOKEN_BYTES: u64 = 8192;

pub fn parse_env_boolean(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "enabled" => Some(true),
        "0" | "false" | "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

fn project_setting(ambient: &Env, dotenv: &Env, name: &str, default: &str) -> String {
    let mut candidates = vec![name.to_owned()];
    if let Some(rest) = name.strip_prefix("TOFU_") {
        candidates.push(format!("CHATUI_{rest}"));
    }
    for key in &candidates {
        if let Some(val) = ambient.get(key) {
            return val.trim().to_owned();
        }
    }
    for key in &candidates {
        if let Some(val) = dotenv.get(key) {
            if !val.trim().is_empty() {
                return val.trim().to_owned();
            }
        }
    }
    default.to_owned()
}

/// Validate and normalize one http(s) origin URL without credentials, query, fragment, or path.
pub fn validate_origin_url(candidate: &str) -> Result<String, String> {
    let trimmed = candidate.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "login base URL must be an http(s) origin".to_owned())?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return Err("login base URL must be an http(s) origin".into());
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("login base URL must not contain credentials, a query, or a fragment".into());
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err("login base URL must not contain credentials, a query, or a fragment".into());
    }
    if !path.is_empty() && path != "/" {
        return Err("login base URL must not contain a path".into());
    }
    if authority.is_empty() {
        return Err("login base URL must be an http(s) origin".into());
    }

    let (host, port_part) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket
            .find(']')
            .ok_or_else(|| "login base URL must be an http(s) origin".to_owned())?;
        let host_inner = &after_bracket[..close];
        let tail = &after_bracket[close + 1..];
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err("login base URL must be an http(s) origin".into());
        };
        (host_inner, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err("login base URL must be an http(s) origin".into());
        }
        (h, Some(p))
    } else {
        (authority, None)
    };

    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err("login base URL must be an http(s) origin".into());
    }
    if let Some(p_raw) = port_part {
        if !p_raw.is_empty() && envpolicy::valid_port(p_raw).is_none() {
            return Err(format!("invalid login base URL port: {candidate:?}"));
        }
    }
    Ok(format!("{scheme_lower}://{authority}"))
}

/// Resolve the copyable browser origin with exact `tofu ctl::_login_base_url` precedence.
pub fn resolve_login_base_url(
    explicit: &str,
    ambient: &Env,
    dotenv: &Env,
) -> Result<String, String> {
    let configured = if !explicit.trim().is_empty() {
        explicit.trim().to_owned()
    } else {
        ambient
            .get("TOFU_PUBLIC_URL")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
    };

    let candidate = if !configured.is_empty() {
        configured
    } else {
        let raw_tls = project_setting(ambient, dotenv, "TOFU_TLS", "");
        let tls = if raw_tls.is_empty() {
            false
        } else {
            parse_env_boolean(&raw_tls)
                .ok_or_else(|| format!("unsupported TOFU_TLS={raw_tls:?}; run tofu doctor"))?
        };
        let scheme = if tls { "https" } else { "http" };
        let published_port = ambient
            .get("TOFU_PUBLISHED_PORT")
            .and_then(|v| envpolicy::valid_port(v));
        let configured_port = ambient
            .get("PORT")
            .or_else(|| dotenv.get("PORT"))
            .and_then(|v| envpolicy::valid_port(v))
            .unwrap_or(envpolicy::DEFAULT_SERVER_PORT);
        let port = published_port.unwrap_or(configured_port);

        let raw_host = ambient
            .get("TOFU_PUBLIC_HOST")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| project_setting(ambient, dotenv, "BIND_HOST", "localhost"));
        let host = if raw_host.is_empty() || matches!(raw_host.as_str(), "0.0.0.0" | "::" | "[::]")
        {
            "localhost".to_owned()
        } else if raw_host.contains(':') && !raw_host.starts_with('[') {
            format!("[{raw_host}]")
        } else {
            raw_host
        };
        format!("{scheme}://{host}:{port}")
    };

    validate_origin_url(&candidate)
}

fn normalize_auth_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "open" | "public" | "none" | "off" | "disabled" | "no-auth" | "noauth" => Some("open"),
        "private" | "on" | "enabled" | "token" | "bearer" => Some("private"),
        "multi-user" | "multi" | "multiuser" | "multi_user" => Some("multi-user"),
        _ => None,
    }
}

/// Resolve auth mode identically to `packages/tofu-front-rs/host/src/auth_mode.rs()`.
pub fn resolve_auth_mode(worker_data_dir: &Path, ambient: &Env) -> String {
    if let Some(raw) = ambient.get("TOFU_AUTH_MODE") {
        if let Some(mode) = normalize_auth_mode(raw) {
            return mode.to_owned();
        }
    }
    let auth_path = worker_data_dir.join("config/auth.json");
    if let Ok(bytes) = crate::companion::read_bounded_file_nofollow(
        &auth_path,
        tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES,
    ) {
        if let Ok(text) = String::from_utf8(bytes) {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if let Some(raw) = val.get("mode").and_then(Value::as_str) {
                    if let Some(mode) = normalize_auth_mode(raw) {
                        return mode.to_owned();
                    }
                }
            }
        }
    }
    "open".into()
}

/// Whether a single authority host (with optional `[...]` around IPv6) refers
/// to a loopback peer (`localhost`, `127.0.0.0/8`, `::1`, or
/// `::ffff:127.0.0.0/104`).
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    bare.parse::<IpAddr>()
        .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
}

/// Whether the origin hostname refers to a loopback peer.
pub fn origin_is_loopback(base_url: &str) -> bool {
    let Some((_, rest)) = base_url.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let raw_host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(authority)
    };
    let host = raw_host.trim().to_ascii_lowercase();
    if host == "localhost" || host == "<local>" {
        return true;
    }
    let addr_text = host.split('%').next().unwrap_or(&host);
    addr_text
        .parse::<IpAddr>()
        .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
}

#[derive(Debug, PartialEq, Eq)]
pub enum TokenReadError {
    NotFound(PathBuf),
    Permission(String),
    Invalid(String),
}

impl std::fmt::Display for TokenReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenReadError::NotFound(p) => write!(f, "not found: {}", p.display()),
            TokenReadError::Permission(msg) | TokenReadError::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

/// Read and strictly validate `<worker_data_dir>/config/.first_run_token`.
pub fn read_first_run_token(worker_data_dir: &Path) -> Result<(String, PathBuf), TokenReadError> {
    let path = worker_data_dir.join("config/.first_run_token");
    let file = match crate::companion::open_regular_nofollow(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(TokenReadError::NotFound(path));
        }
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
            return Err(TokenReadError::Invalid(format!(
                "bootstrap token path is not a regular file: {}",
                path.display()
            )));
        }
        Err(err) => return Err(TokenReadError::Invalid(err.to_string())),
    };
    #[cfg(unix)]
    {
        let meta = file
            .metadata()
            .map_err(|err| TokenReadError::Invalid(err.to_string()))?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(TokenReadError::Permission(format!(
                "bootstrap token permissions are too broad: {}; run chmod 600",
                path.display()
            )));
        }
    }
    let bytes = match crate::companion::read_open_file_bounded(file, MAX_TOKEN_BYTES as usize) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            return Err(TokenReadError::Invalid(format!(
                "bootstrap token file has an invalid size: {}",
                path.display()
            )));
        }
        Err(err) => return Err(TokenReadError::Invalid(err.to_string())),
    };
    if bytes.is_empty() {
        return Err(TokenReadError::Invalid(format!(
            "bootstrap token file has an invalid size: {}",
            path.display()
        )));
    }
    let text = String::from_utf8(bytes).map_err(|err| TokenReadError::Invalid(err.to_string()))?;
    let token = text.trim().to_owned();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(TokenReadError::Invalid(format!(
            "bootstrap token file is malformed: {}",
            path.display()
        )));
    }
    Ok((token, path))
}

pub fn cmd_login_url(config: &CtlConfig, args: &[String]) -> i32 {
    let mut base_url_arg = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--base-url" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --base-url requires a URL");
                    return 2;
                };
                base_url_arg = val.clone();
                i += 2;
            }
            s if s.starts_with("--base-url=") => {
                base_url_arg = s["--base-url=".len()..].to_owned();
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: tofu ctl login-url [--base-url URL] [--project PATH] [--json]\n\n\
                     Print a copyable browser URL. In private mode this explicitly reveals the\n\
                     still-valid first-run admin token; do not share the output or include it\n\
                     in support bundles."
                );
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl login-url`");
                return 2;
            }
        }
    }

    let project = std::fs::canonicalize(&config.project).unwrap_or_else(|_| config.project.clone());
    let ambient = envpolicy::process_environment();
    let dotenv = resource_policy::read_project_dotenv(&project);
    let empty = Env::new();
    let worker_data_dir = datapaths::worker_data_directory(&project, &dotenv, &empty);

    let base_url = match resolve_login_base_url(&base_url_arg, &ambient, &dotenv) {
        Ok(url) => url,
        Err(err) => {
            if config.json {
                println!("{}", python_pretty(&json!({"ok": false, "error": err})));
            } else {
                eprintln!("Could not resolve login URL: {err}");
            }
            return 1;
        }
    };
    let mode = resolve_auth_mode(&worker_data_dir, &ambient);
    let is_loopback = origin_is_loopback(&base_url);

    if mode == "open" && is_loopback {
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "ok": true,
                    "authMode": mode,
                    "tokenRequired": false,
                    "url": base_url,
                }))
            );
        } else {
            println!("Auth mode is open; no login token is required.");
            println!("Open: {base_url}");
        }
        return 0;
    }

    let open_remote = mode == "open";
    if open_remote && !config.json {
        eprintln!(
            "Auth mode is open, but {base_url} is not a loopback origin; \
             open-mode remote peers are refused by default."
        );
    }

    let (token, path) = match read_first_run_token(&worker_data_dir) {
        Ok(pair) => pair,
        Err(TokenReadError::NotFound(_)) => {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "authMode": mode,
                        "baseUrl": base_url,
                        "error": "No recoverable first-run token exists.",
                    }))
                );
            } else {
                eprintln!("No recoverable first-run token exists.");
                if open_remote {
                    eprintln!(
                        "Open a loopback or forwarded URL, switch to private mode, \
                         or opt in with TOFU_OPEN_MODE_ALLOW_REMOTE=1."
                    );
                } else {
                    eprintln!(
                        "Use an existing API key, or create a new key from an already \
                         authenticated Settings session."
                    );
                }
            }
            return 1;
        }
        Err(err) => {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "authMode": mode,
                        "baseUrl": base_url,
                        "error": err.to_string(),
                    }))
                );
            } else {
                eprintln!("Could not read first-run token: {err}");
            }
            return 1;
        }
    };

    let login_url = format!("{base_url}/?token={}", percent_encode(&token));
    if config.json {
        println!(
            "{}",
            python_pretty(&json!({
                "ok": true,
                "authMode": mode,
                "tokenRequired": true,
                "url": login_url,
                "tokenSource": path.to_string_lossy(),
            }))
        );
    } else {
        println!("Open once: {login_url}");
        println!("Token source: {}", path.display());
        eprintln!(
            "This URL contains an admin credential. Do not share it or paste it \
             into logs/support bundles."
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    fn scratch(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-cli-login-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn login_base_url_normalizes_wildcard_and_published_port() {
        let mut ambient = Env::new();
        let mut dotenv = Env::new();
        dotenv.insert("BIND_HOST".into(), "0.0.0.0".into());
        dotenv.insert("PORT".into(), "15000".into());
        ambient.insert("TOFU_PUBLISHED_PORT".into(), "18080".into());
        assert_eq!(
            resolve_login_base_url("", &ambient, &dotenv).unwrap(),
            "http://localhost:18080"
        );
        ambient.insert("TOFU_TLS".into(), "1".into());
        assert_eq!(
            resolve_login_base_url("", &ambient, &dotenv).unwrap(),
            "https://localhost:18080"
        );
    }

    #[test]
    fn origin_validation_rejects_paths_and_credentials() {
        assert_eq!(
            validate_origin_url("http://user:pass@localhost:15000").unwrap_err(),
            "login base URL must not contain credentials, a query, or a fragment"
        );
        assert_eq!(
            validate_origin_url("http://localhost:15000/api").unwrap_err(),
            "login base URL must not contain a path"
        );
        assert_eq!(
            validate_origin_url("http://localhost:15000?a=1").unwrap_err(),
            "login base URL must not contain credentials, a query, or a fragment"
        );
        assert_eq!(
            validate_origin_url("ftp://localhost:15000").unwrap_err(),
            "login base URL must be an http(s) origin"
        );
        assert_eq!(
            validate_origin_url("https://tofu.example.com:8443/").unwrap(),
            "https://tofu.example.com:8443"
        );
    }

    #[test]
    fn loopback_detection_handles_v4_v6_and_remote() {
        assert!(origin_is_loopback("http://localhost:15000"));
        assert!(origin_is_loopback("http://127.0.0.1:15000"));
        assert!(origin_is_loopback("http://[::1]:15000"));
        assert!(origin_is_loopback("http://[::ffff:127.0.0.1]:15000"));
        assert!(!origin_is_loopback("http://[::ffff:1.1.1.1]:15000"));
        assert!(!origin_is_loopback("http://[::ffff:10.0.0.1]:15000"));
        assert!(!origin_is_loopback("https://app.example.com:15000"));

        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "[::1]",
            "::1",
            "[::ffff:127.0.0.1]",
            "[::FFFF:7F00:1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_loopback_host(host), "expected loopback host: {host}");
        }
        for host in [
            "[::ffff:1.1.1.1]",
            "[::ffff:10.0.0.1]",
            "[::127.0.0.1]",
            "[::1",
            "::1]",
            "<local>",
            "example.com",
        ] {
            assert!(
                !is_loopback_host(host),
                "expected non-loopback host: {host}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn first_run_token_refuses_broad_permissions() {
        let dir = scratch("perms");
        let cfg = dir.join("config");
        fs::create_dir_all(&cfg).unwrap();
        let tok = cfg.join(".first_run_token");
        fs::write(&tok, "tofu_admin_secret123\n").unwrap();
        fs::set_permissions(&tok, fs::Permissions::from_mode(0o644)).unwrap();
        let err = read_first_run_token(&dir).unwrap_err();
        assert!(matches!(err, TokenReadError::Permission(_)));

        fs::set_permissions(&tok, fs::Permissions::from_mode(0o600)).unwrap();
        let (val, _) = read_first_run_token(&dir).unwrap();
        assert_eq!(val, "tofu_admin_secret123");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn w30_login_url_reads_reject_symlink_fifo_and_oversized() {
        let dir = scratch("w30-bounds");
        let cfg = dir.join("config");
        fs::create_dir_all(&cfg).unwrap();
        let env = Env::new();

        let real_auth = dir.join("auth.json");
        fs::write(&real_auth, r#"{"mode":"private"}"#).unwrap();
        let auth_path = cfg.join("auth.json");
        std::os::unix::fs::symlink(&real_auth, &auth_path).unwrap();
        assert_eq!(resolve_auth_mode(&dir, &env), "open");
        fs::remove_file(&auth_path).unwrap();

        assert!(std::process::Command::new("mkfifo")
            .arg(&auth_path)
            .status()
            .unwrap()
            .success());
        let dir_clone = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(resolve_auth_mode(&dir_clone, &Env::new()));
        });
        let mode = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(m) => m,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&auth_path);
                let _ = handle.join();
                panic!("resolve_auth_mode blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert_eq!(mode, "open");
        fs::remove_file(&auth_path).unwrap();

        let mut oversized_auth =
            vec![b' '; tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES];
        oversized_auth.extend_from_slice(br#"{"mode":"private"}"#);
        fs::write(&auth_path, &oversized_auth).unwrap();
        assert_eq!(resolve_auth_mode(&dir, &env), "open");

        let real_tok = dir.join("real_tok");
        fs::write(&real_tok, "secret\n").unwrap();
        fs::set_permissions(&real_tok, fs::Permissions::from_mode(0o600)).unwrap();
        let tok_path = cfg.join(".first_run_token");
        std::os::unix::fs::symlink(&real_tok, &tok_path).unwrap();
        assert!(matches!(
            read_first_run_token(&dir),
            Err(TokenReadError::Invalid(_))
        ));
        fs::remove_file(&tok_path).unwrap();

        assert!(std::process::Command::new("mkfifo")
            .arg(&tok_path)
            .status()
            .unwrap()
            .success());
        fs::set_permissions(&tok_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            read_first_run_token(&dir),
            Err(TokenReadError::Invalid(_))
        ));
        fs::remove_file(&tok_path).unwrap();

        fs::write(&tok_path, vec![b'a'; MAX_TOKEN_BYTES as usize + 1]).unwrap();
        fs::set_permissions(&tok_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            read_first_run_token(&dir),
            Err(TokenReadError::Invalid(_))
        ));

        fs::write(&tok_path, vec![b'a'; MAX_TOKEN_BYTES as usize]).unwrap();
        fs::set_permissions(&tok_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_first_run_token(&dir).unwrap().0.len(),
            MAX_TOKEN_BYTES as usize
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
