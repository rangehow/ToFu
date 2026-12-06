//! Resolve the Rust `tofu-server` serving binary for a managed worker.
//!
//! The lifecycle owner is `tofu-manager`; the HTTP/API process is
//! `tofu-server serve`. Discovery is deterministic and fail-closed: an explicit
//! `TOFU_SERVER_BINARY`, the last ready managed build, checkout build outputs,
//! then installed binaries. Explicit source restarts prepare a fenced Cargo
//! build before the manager stops the current worker.

use crate::child::{self, Spec};
use crate::envpolicy::Env;
use crate::fingerprint::{cached_binary_sha256, BinaryFingerprints, BINARY_FINGERPRINTS_FILE};
use crate::preparation::{ARTIFACT_PREPARATION_SECONDS, PREFLIGHT_TERMINATION_GRACE};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const EXPLICIT_ENV: &str = "TOFU_SERVER_BINARY";
pub const BUILD_HINT: &str =
    "cargo build --release --manifest-path packages/tofu-server/Cargo.toml";
const MANIFEST: &str = "packages/tofu-server/Cargo.toml";

fn build_root(project: &Path) -> PathBuf {
    project.join("target/tofu-managed-server")
}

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
        // The published release is the serving authority. Checkout outputs are
        // development artifacts that any concurrent build may overwrite, so
        // they are only a fallback when no release has been published.
        project.join("data/releases/current/tofu-server"),
        build_root(project).join("current/tofu-server"),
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

/// Build the project's committed source with Cargo's ordinary incremental
/// cache. The private index changes only the manager-owned source snapshot.
/// The shared index, worktree, and currently serving executable are untouched.
pub fn prepare_restart(
    project: &Path,
    source_root: &Path,
    env: &Env,
) -> Result<PreparedServer, String> {
    let pinned = env
        .get(EXPLICIT_ENV)
        .is_some_and(|value| !value.trim().is_empty());
    // A published release is already a committed, verified artifact. Building
    // the checkout again would be slower and would reintroduce the mutable
    // build-output race the release directory exists to remove.
    let published = is_executable_file(&project.join("data/releases/current/tofu-server"));
    let (binary, source_revision) = if !pinned
        && !published
        && project.join(".git").exists()
        && project.join(MANIFEST).is_file()
    {
        let root = build_root(project);
        let snapshot = root.join("source");
        let target = root.join("build");
        fs::create_dir_all(&snapshot)
            .map_err(|error| format!("Cannot prepare server source snapshot: {error}"))?;
        let mut git_env = env.clone();
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
        ] {
            git_env.remove(key);
        }
        let run = |argv: Vec<String>, cwd: &Path, environment: &Env, failure_subject: &str| {
            child::run(Spec {
                argv,
                cwd,
                environment,
                timeout: ARTIFACT_PREPARATION_SECONDS,
                progress: Some(failure_subject),
                termination_grace: PREFLIGHT_TERMINATION_GRACE,
                failure_subject,
                stdin: None,
            })
        };
        let revision = run(
            ["git", "rev-parse", "--verify", "HEAD^{commit}"]
                .map(str::to_owned)
                .to_vec(),
            project,
            &git_env,
            "Resolve server source revision",
        )?
        .stdout
        .trim()
        .to_owned();
        if !matches!(revision.len(), 40 | 64)
            || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("Git did not return a valid server source revision".into());
        }
        git_env.insert(
            "GIT_INDEX_FILE".into(),
            root.join("source.index").to_string_lossy().into_owned(),
        );
        run(
            vec![
                "git".into(),
                format!("--work-tree={}", snapshot.display()),
                "-c".into(),
                "core.sparseCheckout=false".into(),
                "read-tree".into(),
                "--reset".into(),
                "-u".into(),
                revision.clone(),
            ],
            project,
            &git_env,
            "Prepare committed server source",
        )?;
        crate::mlog!(Info, "Preparing Rust server executable from {revision}");
        run(
            vec![
                "cargo".into(),
                "build".into(),
                "--release".into(),
                "--locked".into(),
                "--offline".into(),
                "--bin".into(),
                "tofu-server".into(),
                "--manifest-path".into(),
                MANIFEST.into(),
                "--target-dir".into(),
                target.to_string_lossy().into_owned(),
            ],
            &snapshot,
            env,
            "Build Rust server executable",
        )?;
        (target.join("release/tofu-server"), Some(revision))
    } else {
        (
            discover(project, source_root, env).ok_or_else(|| {
                format!("Rust serving binary 'tofu-server' not found; build it with: {BUILD_HINT}")
            })?,
            None,
        )
    };
    if !is_executable_file(&binary) {
        return Err(format!(
            "Rust build did not produce an executable at {}",
            binary.display()
        ));
    }
    let fingerprints_path = project.join("data").join(BINARY_FINGERPRINTS_FILE);
    let sha256 = cached_binary_sha256(project, &binary)?;
    Ok(PreparedServer {
        binary,
        sha256,
        source_revision,
        fingerprints_path,
    })
}

/// Retain the verified executable only after a replacement reports ready.
/// Cargo builds never write to this recovery slot.
pub fn retain_ready(project: &Path, pid: i64, candidate: &PreparedServer) -> Result<(), String> {
    candidate.verify()?;
    let mut fingerprints =
        BinaryFingerprints::load(project.join("data").join(BINARY_FINGERPRINTS_FILE));
    if fingerprints
        .sha256(&PathBuf::from(format!("/proc/{pid}/exe")))
        .ok()
        .as_ref()
        != Some(&candidate.sha256)
    {
        return Err(format!(
            "Ready server PID {pid} is not running the prepared executable"
        ));
    }
    let current = build_root(project).join("current");
    fs::create_dir_all(&current).map_err(|error| error.to_string())?;
    let staged = current.join(format!("tofu-server.{}.new", std::process::id()));
    fs::copy(&candidate.binary, &staged).map_err(|error| error.to_string())?;
    let result = fs::rename(&staged, current.join("tofu-server"));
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
    fn published_release_wins_over_checkout_outputs() {
        let root = scratch("release");
        let release = root.join("data/releases/current/tofu-server");
        make_exec(&release);
        make_exec(&root.join("target/release/tofu-server"));
        make_exec(&root.join("packages/tofu-server/target/release/tofu-server"));
        assert_eq!(discover(&root, &root, &Env::new()), Some(release));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn published_release_skips_the_source_build() {
        let root = scratch("published-restart");
        let release = root.join("data/releases/current/tofu-server");
        make_exec(&release);
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("packages/tofu-server")).unwrap();
        fs::write(root.join(MANIFEST), "committed input\n").unwrap();
        let candidate = prepare_restart(&root, &root, &Env::new()).unwrap();
        assert_eq!(candidate.binary, release);
        assert_eq!(candidate.source_revision, None);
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
        let manifest = root.join(MANIFEST);
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, "committed input\n").unwrap();
        git(&["add", MANIFEST]);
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
