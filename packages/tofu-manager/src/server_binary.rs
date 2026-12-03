//! Resolve the Rust `tofu-server` serving binary for a managed worker.
//!
//! The lifecycle owner is `tofu-manager`; the HTTP/API process is
//! `tofu-server serve`. Discovery is deterministic and fail-closed: an explicit
//! `TOFU_SERVER_BINARY`, then the checkout's release/debug outputs, then the
//! standalone package's outputs and any sibling next to the manager, then
//! `PATH`. There is no Python fallback.

use crate::envpolicy::Env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const EXPLICIT_ENV: &str = "TOFU_SERVER_BINARY";
pub const BUILD_HINT: &str =
    "cargo build --release --manifest-path packages/tofu-server/Cargo.toml";

fn is_executable_file(path: &Path) -> bool {
    path.metadata()
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Resolve the serving binary from an explicit override, checkout outputs,
/// `source_root` outputs, a sibling next to the current executable, or `PATH`.
pub fn discover(project: &Path, source_root: &Path, env: &Env) -> Option<PathBuf> {
    if let Some(raw) = env
        .get(EXPLICIT_ENV)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let candidate = PathBuf::from(raw);
        return is_executable_file(&candidate).then_some(candidate);
    }
    let mut candidates = vec![
        project.join("target/release/tofu-server"),
        project.join("target/debug/tofu-server"),
        project.join("packages/tofu-server/target/release/tofu-server"),
        project.join("packages/tofu-server/target/debug/tofu-server"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("tofu-server"));
        }
    }
    candidates.extend([
        source_root.join("target/release/tofu-server"),
        source_root.join("target/debug/tofu-server"),
        source_root.join("packages/tofu-server/target/release/tofu-server"),
        source_root.join("packages/tofu-server/target/debug/tofu-server"),
    ]);
    for candidate in candidates {
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    let path_var = env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for entry in std::env::split_paths(&path_var) {
        let candidate = entry.join("tofu-server");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve the operator CLI (`tofu`) that owns artifact preparation.
///
/// An explicit `TOFU_CLI_BINARY` wins, then the checkout's release/debug
/// outputs, then a sibling next to the manager, then `PATH`.
pub fn discover_tofu(project: &Path, source_root: &Path, env: &Env) -> Option<PathBuf> {
    if let Some(raw) = env
        .get("TOFU_CLI_BINARY")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let candidate = PathBuf::from(raw);
        return is_executable_file(&candidate).then_some(candidate);
    }
    let mut candidates = vec![
        project.join("target/release/tofu"),
        project.join("target/debug/tofu"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("tofu"));
        }
    }
    candidates.extend([
        source_root.join("target/release/tofu"),
        source_root.join("target/debug/tofu"),
    ]);
    for candidate in candidates {
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    let path_var = env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for entry in std::env::split_paths(&path_var) {
        let candidate = entry.join("tofu");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve the listener from the launch environment and retained `serverArgs`.
/// A legacy `--host`/`--port` still wins, exactly as it did for `server.py`;
/// otherwise the manager's resolved port and `BIND_HOST` apply. The default
/// remains all interfaces, matching the owner's 2026-08-04 LAN decision.
pub fn listen(env_host: Option<&str>, port: u16, legacy_args: &[String]) -> String {
    let mut host = env_host
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("0.0.0.0")
        .to_owned();
    let mut port = port;
    let mut index = 0;
    while index < legacy_args.len() {
        let argument = legacy_args[index].as_str();
        if argument == "--host" {
            if let Some(value) = legacy_args
                .get(index + 1)
                .map(String::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                host = value.to_owned();
            }
            index += 2;
        } else if let Some(value) = argument.strip_prefix("--host=") {
            if !value.trim().is_empty() {
                host = value.trim().to_owned();
            }
            index += 1;
        } else if argument == "--port" {
            if let Some(value) = legacy_args.get(index + 1).and_then(|v| v.parse().ok()) {
                port = value;
            }
            index += 2;
        } else if let Some(value) = argument
            .strip_prefix("--port=")
            .and_then(|value| value.parse().ok())
        {
            port = value;
            index += 1;
        } else {
            index += 1;
        }
    }
    format!("{host}:{port}")
}

/// The serving argv. The manager owns the port; the binary only receives the
/// explicit listener so a launcher env without `PORT` cannot silently move it.
pub fn serve_argv(listen: &str, legacy_args: &[String]) -> Result<Vec<String>, String> {
    let mut argv = vec!["serve".to_owned(), "--listen".to_owned(), listen.to_owned()];
    let mut index = 0;
    while index < legacy_args.len() {
        let argument = legacy_args[index].as_str();
        match argument {
            // `--listen` is the composition's own spelling; accept it once.
            "--listen" => {
                let Some(value) = legacy_args.get(index + 1) else {
                    return Err("--listen requires a value".into());
                };
                argv[2] = value.clone();
                index += 2;
            }
            "--no-tls" => index += 1,
            // The manager already resolved host/port into `listen`.
            "--host" | "--port" => index += 2,
            value if value.starts_with("--host=") || value.starts_with("--port=") => index += 1,
            // A TLS or protocol option has no native listener; refuse instead
            // of starting a plaintext server that was asked to be HTTPS.
            "--certfile" | "--keyfile" => {
                return Err(format!(
                    "{argument} requests TLS, but tofu-server composes plaintext HTTP only"
                ));
            }
            value if value.starts_with("--certfile=") || value.starts_with("--keyfile=") => {
                return Err("TLS certificate options are not supported by tofu-server".to_owned());
            }
            other => return Err(format!("unsupported server argument: {other}")),
        }
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tofu-manager-server-binary-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn make_exec(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn explicit_override_wins_and_missing_override_fails_closed() {
        let root = scratch("explicit");
        let binary = root.join("bin/tofu-server");
        make_exec(&binary);
        let mut env = Env::new();
        env.insert(EXPLICIT_ENV.into(), binary.to_string_lossy().into_owned());
        assert_eq!(discover(&root, &root, &env), Some(binary));
        env.insert(
            EXPLICIT_ENV.into(),
            root.join("missing/tofu-server")
                .to_string_lossy()
                .into_owned(),
        );
        assert_eq!(discover(&root, &root, &env), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checkout_outputs_are_preferred_over_path() {
        let root = scratch("outputs");
        let package = root.join("packages/tofu-server/target/release/tofu-server");
        make_exec(&package);
        let path_dir = root.join("path");
        let path_binary = path_dir.join("tofu-server");
        make_exec(&path_binary);
        let mut env = Env::new();
        env.insert("PATH".into(), path_dir.to_string_lossy().into_owned());
        assert_eq!(discover(&root, &root, &env), Some(package));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn listen_honours_env_then_legacy_flags_and_keeps_lan_default() {
        assert_eq!(listen(None, 15000, &[]), "0.0.0.0:15000");
        assert_eq!(listen(Some("127.0.0.1"), 15000, &[]), "127.0.0.1:15000");
        assert_eq!(
            listen(
                Some("127.0.0.1"),
                15000,
                &[
                    "--host".into(),
                    "0.0.0.0".into(),
                    "--port".into(),
                    "16000".into()
                ]
            ),
            "0.0.0.0:16000"
        );
        assert_eq!(
            listen(None, 15000, &["--port=17000".into()]),
            "0.0.0.0:17000"
        );
    }

    #[test]
    fn serve_argv_maps_legacy_host_port_and_refuses_tls() {
        let argv = serve_argv(
            "0.0.0.0:15000",
            &["--host".into(), "0.0.0.0".into(), "--no-tls".into()],
        )
        .unwrap();
        assert_eq!(argv, vec!["serve", "--listen", "0.0.0.0:15000"]);

        let err = serve_argv("127.0.0.1:1", &["--certfile".into(), "x.pem".into()]).unwrap_err();
        assert!(err.contains("TLS"), "{err}");
        let err = serve_argv("127.0.0.1:1", &["--unknown".into()]).unwrap_err();
        assert!(err.contains("unsupported"), "{err}");
    }
}
