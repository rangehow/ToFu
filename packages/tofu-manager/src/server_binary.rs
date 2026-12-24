//! Resolve the Rust `tofu-server` serving binary for a managed worker.
//!
//! The lifecycle owner is `tofu-manager`; the HTTP/API process is
//! `tofu-server serve`. Discovery is deterministic and fail-closed: an explicit
//! `TOFU_SERVER_BINARY`, the last ready managed build, checkout build outputs,
//! then installed binaries. Source restarts prepare the complete runtime
//! generation in [`crate::runtime_binaries`] before the manager stops the
//! current worker, so the server, engine and SQL authority share one revision.

use crate::envpolicy::{self, Env};
use crate::fingerprint::{BinaryFingerprints, BINARY_FINGERPRINTS_FILE};
use std::fs;
use std::net::SocketAddr;
#[cfg(all(test, unix))]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const EXPLICIT_ENV: &str = "TOFU_SERVER_BINARY";
pub const BUILD_HINT: &str = "cargo build --release -p tofu-server";

pub(crate) fn build_root(project: &Path) -> PathBuf {
    project.join("target").join("tofu-managed-server")
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    tofu_bytes_util::is_executable_file(path)
}

/// Resolve the serving binary from an explicit override, checkout outputs,
/// `source_root` outputs, a sibling next to the current executable, or `PATH`.
pub fn discover(project: &Path, source_root: &Path, env: &Env) -> Option<PathBuf> {
    let bin = crate::win32::exe_name("tofu-server");
    if let Some(raw) = env
        .get(EXPLICIT_ENV)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let candidate = PathBuf::from(raw);
        return is_executable_file(&candidate).then_some(candidate);
    }
    let mut candidates = vec![
        // The published release is the serving authority. Checkout outputs are
        // development artifacts that any concurrent build may overwrite, so
        // they are only a fallback when no release has been published.
        project
            .join("data")
            .join("releases")
            .join("current")
            .join(&bin),
        project.join("current").join("bin").join(&bin),
        project.join("bin").join(&bin),
        build_root(project).join("current").join(&bin),
        project.join("target").join("release").join(&bin),
        project.join("target").join("debug").join(&bin),
    ];
    if let Ok(exe) = std::env::current_exe() {
        let exe = crate::win32::normalize_path(exe);
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&bin));
        }
    }
    candidates.extend([
        source_root.join("target").join("release").join(&bin),
        source_root.join("target").join("debug").join(&bin),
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
        let candidate = entry.join(&bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct PreparedServer {
    pub binary: PathBuf,
    pub sha256: String,
    pub source_revision: Option<String>,
    pub(crate) fingerprints_path: PathBuf,
}

impl PreparedServer {
    pub fn verify(&self) -> Result<(), String> {
        let mut fingerprints = BinaryFingerprints::load(self.fingerprints_path.clone());
        let ok = self.verify_with(&mut fingerprints);
        let _ = fingerprints.flush();
        ok
    }

    pub(crate) fn verify_with(&self, fingerprints: &mut BinaryFingerprints) -> Result<(), String> {
        if is_executable_file(&self.binary)
            && fingerprints.sha256(&self.binary).ok().as_ref() == Some(&self.sha256)
        {
            Ok(())
        } else {
            Err(format!(
                "Prepared server executable changed: {}",
                self.binary.display()
            ))
        }
    }
}

/// Prepare the complete runtime generation, not only the serving executable.
/// The caller uses the returned server; the runtime's engine and SQL authority
/// are selected by the same owner, so every component comes from one revision.
pub fn prepare_restart(
    project: &Path,
    source_root: &Path,
    env: &Env,
) -> Result<PreparedServer, String> {
    crate::runtime_binaries::prepare(project, source_root, env).map(|runtime| runtime.server)
}

/// Retain the verified executable only after a replacement reports ready.
/// Cargo builds never write to this recovery slot.
pub fn retain_ready(project: &Path, pid: i64, candidate: &PreparedServer) -> Result<(), String> {
    let mut fingerprints =
        BinaryFingerprints::load(project.join("data").join(BINARY_FINGERPRINTS_FILE));
    candidate.verify_with(&mut fingerprints)?;
    let running_exe = crate::procfs::executable_path(pid)
        .ok_or_else(|| format!("Ready server PID {pid} executable path could not be queried"))?;
    let running_ok = fingerprints.sha256(&running_exe).ok().as_ref() == Some(&candidate.sha256);
    let _ = fingerprints.flush();
    if !running_ok {
        return Err(format!(
            "Ready server PID {pid} is not running the prepared executable"
        ));
    }
    let bin = crate::win32::exe_name("tofu-server");
    let current = build_root(project).join("current");
    fs::create_dir_all(&current).map_err(|error| error.to_string())?;
    let staged = current.join(format!("tofu-server.{}.new", std::process::id()));
    let _ = fs::remove_file(&staged);
    // Immutable content-addressed release slots under `data/releases/` are
    // never modified in place, so hardlinking avoids duplicating ~180 MiB.
    let releases_root = crate::win32::canonical_path(&project.join("data").join("releases"));
    let candidate_canon = crate::win32::canonical_path(&candidate.binary);
    let linked = candidate_canon.starts_with(&releases_root)
        && fs::hard_link(&candidate.binary, &staged).is_ok();
    if !linked {
        fs::copy(&candidate.binary, &staged).map_err(|error| error.to_string())?;
    }
    let result = fs::rename(&staged, current.join(&bin));
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result.map_err(|error| error.to_string())
}

/// Resolve the operator CLI (`tofu`) that owns artifact preparation.
///
/// An explicit `TOFU_CLI_BINARY` wins, then the checkout's release/debug
/// outputs, then a sibling next to the manager, then `PATH`.
pub fn discover_tofu(project: &Path, source_root: &Path, env: &Env) -> Option<PathBuf> {
    discover_companion_binary(project, source_root, env, "tofu", "TOFU_CLI_BINARY")
}

/// Resolve the project hygiene CLI (`tofu-project-cli`) used for fail-closed
/// multi-repo worktree pruning.
pub fn discover_project_cli(project: &Path, source_root: &Path, env: &Env) -> Option<PathBuf> {
    discover_companion_binary(
        project,
        source_root,
        env,
        "tofu-project-cli",
        "TOFU_PROJECT_CLI_BINARY",
    )
}

fn discover_companion_binary(
    project: &Path,
    source_root: &Path,
    env: &Env,
    name: &str,
    override_env: &str,
) -> Option<PathBuf> {
    let bin = crate::win32::exe_name(name);
    if let Some(raw) = env
        .get(override_env)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let candidate = PathBuf::from(raw);
        return is_executable_file(&candidate).then_some(candidate);
    }
    let mut candidates = vec![
        project.join("current/bin").join(&bin),
        project.join("bin").join(&bin),
        project.join("target/release").join(&bin),
        project.join("target/debug").join(&bin),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&bin));
        }
    }
    candidates.extend([
        source_root.join("target/release").join(&bin),
        source_root.join("target/debug").join(&bin),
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
        let candidate = entry.join(&bin);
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
            if let Some(value) = legacy_args
                .get(index + 1)
                .and_then(|v| v.trim().parse().ok())
            {
                port = value;
            }
            index += 2;
        } else if let Some(value) = argument
            .strip_prefix("--port=")
            .and_then(|value| value.trim().parse().ok())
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
            // The manager resolves host and port into the native listener.
            // A legacy single-worker setting already matches the native host.
            "--host" | "--port" | "--workers" => {
                let value = legacy_args
                    .get(index + 1)
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| format!("{argument} requires a value"))?;
                validate_legacy_option(argument, value)?;
                index += 2;
            }
            value
                if value.starts_with("--host=")
                    || value.starts_with("--port=")
                    || value.starts_with("--workers=") =>
            {
                let (option, value) = value.split_once('=').expect("matched option with equals");
                validate_legacy_option(option, value)?;
                index += 1;
            }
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

fn validate_legacy_option(option: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{option} requires a value"));
    }
    match option {
        "--port" if value.trim().parse::<u16>().is_err() => {
            Err("--port requires a TCP port from 0 to 65535".into())
        }
        "--workers" if value.trim().parse::<i64>().ok() != Some(1) => {
            Err("--workers must be 1; scale with separate replicas".into())
        }
        _ => Ok(()),
    }
}

/// tofu-server loads ServerConfig::from_env before applying --listen. A valid
/// command cannot rescue a configuration error in that first step.
fn validate_front_environment(env: &Env) -> Result<(), String> {
    let setting = |name: &str| env.get(name).map(|v| v.trim()).filter(|v| !v.is_empty());
    if setting("TOFU_FRONT_UPSTREAM").is_some_and(|value| {
        !value.eq_ignore_ascii_case("none") && !value.eq_ignore_ascii_case("standalone")
    }) {
        return Err("TOFU_FRONT_UPSTREAM must be unset, none or standalone".into());
    }
    // The server checks TLS even with the legacy --no-tls flag.
    if setting("TOFU_TLS").is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "tls" | "https"
        )
    }) {
        return Err("TOFU_TLS requests HTTPS/HTTP2, unsupported by tofu-server".into());
    }
    for name in ["TLS_CERTFILE", "TLS_KEYFILE"] {
        if setting(name).is_some() {
            return Err(format!("{name} requests TLS, unsupported by tofu-server"));
        }
    }
    if let Some(front) = setting("TOFU_FRONT_LISTEN") {
        front
            .parse::<SocketAddr>()
            .map_err(|_| "TOFU_FRONT_LISTEN requires a socket address")?;
    } else if setting("PORT").is_some_and(|value| envpolicy::valid_port(value).is_none()) {
        return Err("PORT must be a TCP port from 1 to 65535".into());
    }
    Ok(())
}

/// Build and validate the native worker command for lifecycle clients and the manager.
pub fn worker_argv(env: &Env, port: u16, args: &[String]) -> Result<Vec<String>, String> {
    validate_front_environment(env)?;
    let address = listen(env.get("BIND_HOST").map(String::as_str), port, args);
    let argv = serve_argv(&address, args)?;
    // tofu-server's parse_cli parses the final --listen value as a SocketAddr.
    // Check after the native override, without resolving or binding a listener.
    let listener = argv[2]
        .trim()
        .parse::<SocketAddr>()
        .map_err(|_| "--listen requires a socket address".to_owned())?;
    // The manager probes a fixed port and cannot discover an ephemeral
    // port from the worker's argv after the OS assigns it.
    if listener.port() == 0 {
        return Err("managed workers require a fixed port from 1 to 65535".into());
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
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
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
    fn published_release_wins_over_checkout_outputs() {
        let root = scratch("release");
        let release = root.join("data/releases/current/tofu-server");
        make_exec(&release);
        make_exec(&root.join("target/release/tofu-server"));
        make_exec(&root.join("target/debug/tofu-server"));
        assert_eq!(discover(&root, &root, &Env::new()), Some(release));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn published_release_skips_the_source_build() {
        let root = scratch("published-restart");
        let release = root.join("data/releases/current/tofu-server");
        make_exec(&release);
        make_exec(&root.join("target/release/tofu-engine"));
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("packages/tofu-server")).unwrap();
        fs::write(
            root.join("packages/tofu-server/Cargo.toml"),
            "committed input\n",
        )
        .unwrap();
        let candidate = prepare_restart(&root, &root, &Env::new()).unwrap();
        assert_eq!(candidate.binary, release);
        assert_eq!(candidate.source_revision, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checkout_outputs_are_preferred_over_path() {
        let root = scratch("outputs");
        let package = root.join("target/release/tofu-server");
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
    fn restart_builds_committed_source_and_preserves_the_ready_image_on_failure() {
        let root = scratch("source-restart");
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&root)
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        let manifest = root.join("packages/tofu-server/Cargo.toml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, "committed input\n").unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        git(&["add", "Cargo.toml", "packages/tofu-server/Cargo.toml"]);
        git(&[
            "-c",
            "user.name=Tofu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ]);
        let revision = git(&["rev-parse", "HEAD"]);
        fs::write(&manifest, "concurrent local edit\n").unwrap();

        let cargo = root.join("tools/cargo");
        make_exec(&cargo);
        fs::write(
            &cargo,
            r#"#!/bin/sh
set -eu
while [ "$1" != '--target-dir' ]; do shift; done
mkdir -p "$2/release"
cp packages/tofu-server/Cargo.toml "$2/release/tofu-server"
chmod 700 "$2/release/tofu-server"
printf 'engine\n' > "$2/release/tofu-engine"
chmod 700 "$2/release/tofu-engine"
printf 'sql\n' > "$2/release/tofu-sql-authority"
chmod 700 "$2/release/tofu-sql-authority"
"#,
        )
        .unwrap();
        let env = Env::from([(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", cargo.parent().unwrap().display()),
        )]);
        let ready = build_root(&root).join("current/tofu-server");
        make_exec(&ready);
        let ready_before = fs::read(&ready).unwrap();

        let candidate = prepare_restart(&root, &root, &env).unwrap();
        assert_eq!(
            candidate.source_revision.as_deref(),
            Some(revision.as_str())
        );
        assert_eq!(
            fs::read_to_string(&candidate.binary).unwrap(),
            "committed input\n"
        );
        assert_eq!(
            fs::read_to_string(&manifest).unwrap(),
            "concurrent local edit\n"
        );
        assert_eq!(git(&["diff", "--cached", "--name-only"]), "");
        assert!(candidate.verify().is_ok());

        // A new committed revision invalidates the cached generation, so the
        // broken cargo below exercises the build-failure path.
        fs::write(&manifest, "second committed input\n").unwrap();
        git(&["add", "packages/tofu-server/Cargo.toml"]);
        git(&[
            "-c",
            "user.name=Tofu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "second fixture",
        ]);
        fs::write(
            &cargo,
            "#!/bin/sh\nprintf 'fixture build failed\\n' >&2\nexit 1\n",
        )
        .unwrap();
        let error = prepare_restart(&root, &root, &env).unwrap_err();
        assert!(error.contains("fixture build failed"), "{error}");
        assert_eq!(discover(&root, &root, &env), Some(ready.clone()));
        assert_eq!(fs::read(ready).unwrap(), ready_before);
        fs::remove_dir_all(root).unwrap();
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
    fn worker_argv_requires_a_fixed_port_on_the_final_listener() {
        let env = Env::from([("PORT".into(), "18765".into())]);
        for args in [
            vec!["--port=0".into()],
            vec!["--port=18765".into(), "--port".into(), "0".into()],
            vec!["--port=18765".into(), "--listen".into(), "[::1]:0".into()],
        ] {
            let port = envpolicy::server_port(&args, &env);
            assert_eq!(port, 18765);
            let error = worker_argv(&env, port, &args).unwrap_err();
            assert!(error.contains("fixed port"), "{error}");
        }

        let args = [
            "--port=0".into(),
            "--listen".into(),
            "127.0.0.1:18765".into(),
        ];
        assert_eq!(worker_argv(&env, 18765, &args).unwrap()[2], args[2]);
    }

    #[test]
    fn worker_argv_checks_the_front_environment_before_the_listener_override() {
        let args = ["--listen".into(), "127.0.0.1:18765".into()];
        for (name, value) in [
            ("PORT", "not-a-port"),
            ("PORT", "65536"),
            ("TOFU_FRONT_LISTEN", "bad-address"),
            ("TOFU_FRONT_UPSTREAM", "http://legacy.invalid"),
        ] {
            let env = Env::from([(name.into(), value.into())]);
            let error = worker_argv(&env, 18765, &args).unwrap_err();
            assert!(error.contains(name), "{error}");
            assert!(!error.contains(value), "{error}");
        }

        // A valid environment listener bypasses PORT, then the CLI wins.
        for upstream in ["", " None ", "STANDALONE"] {
            let env = Env::from([
                ("TOFU_FRONT_UPSTREAM".into(), upstream.into()),
                ("TOFU_FRONT_LISTEN".into(), " [::1]:0 ".into()),
                ("PORT".into(), "0".into()),
            ]);
            assert_eq!(worker_argv(&env, 18765, &args).unwrap()[2], args[1]);
        }
    }

    #[test]
    fn worker_argv_validates_legacy_options_for_the_native_process() {
        let env = Env::new();
        for args in [
            vec![
                "--workers".into(),
                "1".into(),
                "--port".into(),
                " 18765 ".into(),
            ],
            vec!["--workers=1".into(), "--port=18765".into()],
        ] {
            let argv = worker_argv(&env, envpolicy::server_port(&args, &env), &args).unwrap();
            assert_eq!(argv, ["serve", "--listen", "0.0.0.0:18765"]);
        }
        for (args, expected) in [
            (vec!["--workers=2".into()], "--workers must be 1"),
            (
                vec!["--host".into(), "--listen".into(), "127.0.0.1:18765".into()],
                "--host requires a value",
            ),
            (vec!["--port=65536".into()], "--port requires a TCP port"),
        ] {
            let result = worker_argv(&env, 18765, &args).unwrap_err();
            assert!(result.contains(expected), "{result}");
        }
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
