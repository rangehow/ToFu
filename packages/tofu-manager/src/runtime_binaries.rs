//! One committed runtime generation for every long-lived native process.
//!
//! A source restart must replace the API, the resident execution engine and the
//! SQL authority from the same Git revision. Building only `tofu-server` left
//! the residents on whatever executable happened to sit in an old target
//! directory, so a new API could talk to an old engine. This owner resolves one
//! generation from the committed revision (or a complete published release /
//! explicit operator pins), fingerprints every selected executable, and returns
//! the exact paths and digests the manager must launch.
//!
//! The storage engine keeps its own certification gate
//! (`native_engine::prepare_managed_engine`), but it receives the same
//! committed source snapshot as its identity root, so the engine decision,
//! the API build and the execution engine all describe one revision.

use crate::certification::sha256_file;
use crate::child::{self, CaptureError, CaptureSpec, Spec};
use crate::envpolicy::Env;
use crate::flock::FlockLease;
use crate::json::{read_object, write_private_atomic, Object, ObjectExt};
use crate::native_engine;
use crate::preparation::{ARTIFACT_PREPARATION_SECONDS, PREFLIGHT_TERMINATION_GRACE};
use crate::resident;
use crate::server_binary::{self, PreparedServer};
use crate::toml_lite;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const GENERATION_FORMAT: &str = "tofu.runtime-generation/v1";
pub const GENERATION_ENV: &str = "TOFU_RUNTIME_GENERATION";
pub const SOURCE_REVISION_ENV: &str = "TOFU_RUNTIME_SOURCE_REVISION";
pub const ENGINE_SOURCE_ROOT_ENV: &str = native_engine::ENGINE_SOURCE_ROOT_ENV;
pub const SQL_AUTHORITY_ENV: &str = "TOFU_SQL_AUTHORITY_BIN";

const ROOT_MANIFEST: &str = "Cargo.toml";
const GENERATION_FILE: &str = "generation.json";
const SNAPSHOT_STATE_FILE: &str = "snapshot-state.json";
const BUILD_LOCK_FILE: &str = ".build.lock";
const GENERATIONS_DIR: &str = "generations";
const BUILD_RECEIPT_SCHEMA: &str = "tofu.build-receipt/v1";
const SERVER_BIN: &str = "tofu-server";
const ENGINE_BIN: &str = "tofu-engine";
const SQL_AUTHORITY_BIN: &str = "tofu-sql-authority";
const STORAGE_BIN: &str = if cfg!(windows) {
    "tofu-db.exe"
} else {
    "tofu-db"
};

/// Repository paths outside workspace crate directories that can affect
/// compiled runtime binaries (`include_str!`, manifests, lockfile, toolchain).
const STATIC_RUNTIME_INPUT_PATHS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "VERSION",
    ".cargo",
    "rust-toolchain",
    "rust-toolchain.toml",
    "contracts",
    "lib/model_info",
    "frontend/src/application-shell/trading-replays.html",
    "static/login.html",
];

const RUNTIME_ROOT_CRATES: &[&str] = &[
    "packages/tofu-server",
    "packages/tofu-core-rs",
    "packages/tofu-sql-authority",
];

const SNAPSHOT_EXTRA_CRATES: &[&str] = &["packages/tofu-db"];

static STAGE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct PreparedBinary {
    pub name: &'static str,
    pub binary: PathBuf,
    pub sha256: String,
}

impl PreparedBinary {
    pub fn verify(&self) -> Result<(), String> {
        if server_binary::is_executable_file(&self.binary)
            && sha256_file(&self.binary).ok().as_ref() == Some(&self.sha256)
        {
            Ok(())
        } else {
            Err(format!(
                "Prepared {} executable changed: {}",
                self.name,
                self.binary.display()
            ))
        }
    }

    pub(crate) fn verify_with(
        &self,
        fingerprints: &mut crate::fingerprint::BinaryFingerprints,
    ) -> Result<(), String> {
        if server_binary::is_executable_file(&self.binary)
            && fingerprints.sha256(&self.binary).ok().as_ref() == Some(&self.sha256)
        {
            Ok(())
        } else {
            Err(format!(
                "Prepared {} executable changed: {}",
                self.name,
                self.binary.display()
            ))
        }
    }
}

#[derive(Clone, Debug)]
pub struct PreparedRuntime {
    pub server: PreparedServer,
    pub engine: PreparedBinary,
    pub sql_authority: Option<PreparedBinary>,
    pub source_revision: Option<String>,
    /// The committed snapshot used for source identity in engine preparation.
    pub source_root: Option<PathBuf>,
    pub generation: String,
}

impl PreparedRuntime {
    /// Add the exact runtime selections to an already composed launch
    /// environment. The storage engine destination stays owned by
    /// `native_engine`; this method never pins it to a mutable build output.
    pub fn apply(&self, environment: &Env) -> Env {
        let mut env = environment.clone();
        env.insert(
            resident::EXECUTION_ENGINE_BIN_ENV.to_owned(),
            self.engine.binary.to_string_lossy().into_owned(),
        );
        if let Some(sql) = &self.sql_authority {
            env.insert(
                SQL_AUTHORITY_ENV.to_owned(),
                sql.binary.to_string_lossy().into_owned(),
            );
        }
        env.insert(GENERATION_ENV.to_owned(), self.generation.clone());
        if let Some(revision) = &self.source_revision {
            env.insert(SOURCE_REVISION_ENV.to_owned(), revision.clone());
        }
        if let Some(root) = &self.source_root {
            env.insert(
                ENGINE_SOURCE_ROOT_ENV.to_owned(),
                root.to_string_lossy().into_owned(),
            );
            // NOTE: frontend assets intentionally stay owned by the
            // prepare-frontend preflight on the live checkout. Pinning the
            // snapshot's committed static/ here would freeze yesterday's
            // bundle into every generation and silently hide freshly built
            // frontend changes; skew is instead surfaced via the update
            // panel's code-pending/prepared state and server-config runtime.
        }
        env
    }

    pub fn verify(&self) -> Result<(), String> {
        let mut fingerprints =
            crate::fingerprint::BinaryFingerprints::load(self.server.fingerprints_path.clone());
        let outcome = (|| {
            self.server.verify_with(&mut fingerprints)?;
            self.engine.verify_with(&mut fingerprints)?;
            if let Some(sql) = &self.sql_authority {
                sql.verify_with(&mut fingerprints)?;
            }
            Ok(())
        })();
        let _ = fingerprints.flush();
        outcome
    }
}

struct BuiltGeneration {
    server: PreparedServer,
    engine: PreparedBinary,
    sql_authority: Option<PreparedBinary>,
    source_root: PathBuf,
    generation: String,
}

fn canonical(path: &Path) -> PathBuf {
    crate::win32::canonical_path(path)
}

fn same_path(left: &Path, right: &Path) -> bool {
    canonical(left) == canonical(right)
}

fn manifest_source_revision(manifest: &Object) -> Option<String> {
    let revision = manifest.str_of("sourceRevision");
    if revision.is_empty()
        || !matches!(revision.len(), 40 | 64)
        || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        || manifest.get("sourceDirty").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    Some(revision.to_owned())
}

fn release_source_revision(project: &Path) -> Option<String> {
    let manifest = read_object(
        &project
            .join("data")
            .join("releases")
            .join("current")
            .join("manifest.json"),
    );
    manifest_source_revision(&manifest)
}

fn release_matches(project: &Path, canonical_release: &Path, revision: &str) -> bool {
    let manifest = read_object(
        &project
            .join("data")
            .join("releases")
            .join("current")
            .join("manifest.json"),
    );
    if manifest.str_of("sourceRevision") != revision
        || manifest.get("sourceDirty").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    let declared = manifest.str_of("sha256");
    declared.is_empty() || sha256_file(canonical_release).ok().as_deref() == Some(declared)
}

pub(crate) fn git_revision(project: &Path, environment: &Env) -> Result<Option<String>, String> {
    if !project.join(".git").exists() || !project.join(ROOT_MANIFEST).is_file() {
        return Ok(None);
    }
    let mut git_env = environment.clone();
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        git_env.remove(key);
    }
    let result = child::run(Spec {
        argv: ["git", "rev-parse", "--verify", "HEAD^{commit}"]
            .map(str::to_owned)
            .to_vec(),
        cwd: project,
        environment: &git_env,
        timeout: ARTIFACT_PREPARATION_SECONDS,
        progress: Some("Resolve runtime source revision"),
        termination_grace: PREFLIGHT_TERMINATION_GRACE,
        failure_subject: "Resolve runtime source revision",
        stdin: None,
        cancel: None,
    });
    match result {
        Ok(output) => {
            let revision = output.stdout.trim().to_owned();
            if !matches!(revision.len(), 40 | 64)
                || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err("Git did not return a valid runtime source revision".into());
            }
            Ok(Some(revision))
        }
        // A directory named `.git` that is not a repository is a test/fixture
        // shape; fall back to the selected release or explicit pin rather than
        // inventing a revision.
        Err(error) if error.contains("not a git repository") => Ok(None),
        Err(error) => Err(error),
    }
}

/// Resolve the `cargo` executable for a build environment in order:
/// `PATH` entries in `build_environment`, `CARGO_HOME/bin/cargo`,
/// `HOME/.cargo/bin/cargo`, then bare `"cargo"`.
///
/// Whenever `cargo` resolves to an explicit path whose parent directory is not
/// yet in `build_environment["PATH"]`, prepend that parent directory to `PATH`
/// so child `rustc`, `rustup`, and build scripts also resolve under minimal
/// service environments (such as cron or systemd).
pub fn resolve_cargo_for_build(build_environment: &mut Env) -> Result<String, String> {
    let mut resolved: Option<PathBuf> = None;
    let mut searched: Vec<PathBuf> = Vec::new();

    let cargo_bin = crate::win32::exe_name("cargo");
    if let Some(path_var) = build_environment.get("PATH").filter(|v| !v.is_empty()) {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(&cargo_bin);
            searched.push(candidate.clone());
            if server_binary::is_executable_file(&candidate) {
                resolved = Some(candidate);
                break;
            }
        }
    }

    if resolved.is_none() {
        if let Some(cargo_home) = build_environment
            .get("CARGO_HOME")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            let candidate = PathBuf::from(cargo_home).join("bin").join(&cargo_bin);
            searched.push(candidate.clone());
            if server_binary::is_executable_file(&candidate) {
                resolved = Some(candidate);
            }
        }
    }

    if resolved.is_none() {
        for home_key in ["HOME", "USERPROFILE"] {
            if let Some(home) = build_environment
                .get(home_key)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
            {
                let candidate = PathBuf::from(home)
                    .join(".cargo")
                    .join("bin")
                    .join(&cargo_bin);
                searched.push(candidate.clone());
                if server_binary::is_executable_file(&candidate) {
                    resolved = Some(candidate);
                    break;
                }
            }
        }
    }

    // Never fall back to a bare "cargo": the build child runs with a
    // cleared environment, so an unresolved name dies as an opaque
    // spawn ENOENT that names neither the searched locations nor the
    // intent. Fail here, where the searched paths are known.
    let Some(cargo_path) = resolved else {
        let locations = searched
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "cargo executable not found; searched: {}",
            if locations.is_empty() {
                "PATH, CARGO_HOME and HOME (all unset or empty)".to_owned()
            } else {
                locations
            }
        ));
    };

    if let Some(parent) = cargo_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let existing = build_environment
            .get("PATH")
            .map(String::as_str)
            .unwrap_or_default();
        let already_present = std::env::split_paths(existing).any(|entry| entry == parent);
        if !already_present {
            let mut entries = vec![parent.to_path_buf()];
            entries.extend(
                std::env::split_paths(existing).filter(|entry| !entry.as_os_str().is_empty()),
            );
            let joined = std::env::join_paths(&entries)
                .map(|os| os.to_string_lossy().into_owned())
                .unwrap_or_else(|_| {
                    if existing.is_empty() {
                        parent.to_string_lossy().into_owned()
                    } else {
                        format!("{}:{existing}", parent.display())
                    }
                });
            build_environment.insert("PATH".to_owned(), joined);
        }
    }

    Ok(cargo_path.to_string_lossy().into_owned())
}

fn run_cargo(
    snapshot: &Path,
    environment: &Env,
    target: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let mut build_environment = environment.clone();
    let cargo = resolve_cargo_for_build(&mut build_environment)?;
    // `tofu-server` embeds `tofu-engine` via argv[0] multicall dispatch
    // (`packages/tofu-server/src/bin/tofu_server.rs`), so we build `tofu-server`
    // once and hardlink `tofu-engine` to it after compilation.
    let argv = vec![
        cargo,
        "build".into(),
        "--release".into(),
        "--locked".into(),
        "--offline".into(),
        "--bin".into(),
        SERVER_BIN.into(),
        "--bin".into(),
        SQL_AUTHORITY_BIN.into(),
        "--manifest-path".into(),
        ROOT_MANIFEST.into(),
        "--target-dir".into(),
        target.to_string_lossy().into_owned(),
    ];
    child::run(Spec {
        argv,
        cwd: snapshot,
        environment: &build_environment,
        timeout: ARTIFACT_PREPARATION_SECONDS,
        progress: Some("Build runtime generation"),
        termination_grace: PREFLIGHT_TERMINATION_GRACE,
        failure_subject: "Build runtime generation",
        stdin: None,
        cancel,
    })
    .map(|_| ())
}

fn clean_git_env(environment: &Env) -> Env {
    let mut git_env = environment.clone();
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        git_env.remove(key);
    }
    git_env
}

fn acquire_build_lock(root: &Path, cancel: Option<&AtomicBool>) -> Result<FlockLease, String> {
    fs::create_dir_all(root)
        .map_err(|error| format!("Cannot prepare runtime build directory: {error}"))?;
    let lock_path = root.join(BUILD_LOCK_FILE);
    #[cfg(not(unix))]
    {
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(format!(
                "Cannot open runtime build lock {}: refusing to follow symlink",
                lock_path.display()
            ));
        }
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = options.open(&lock_path).map_err(|error| {
        format!(
            "Cannot open runtime build lock {}: {error}",
            lock_path.display()
        )
    })?;
    let metadata = file.metadata().map_err(|error| {
        format!(
            "Cannot inspect runtime build lock {}: {error}",
            lock_path.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "Cannot open runtime build lock {}: path is not a regular file",
            lock_path.display()
        ));
    }
    let deadline = Instant::now() + Duration::from_secs_f64(ARTIFACT_PREPARATION_SECONDS);
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("Build runtime generation cancelled while waiting for build lock".into());
        }
        #[cfg(unix)]
        {
            // SAFETY: `file` is a valid open file descriptor owned by this scope.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                let owned: OwnedFd = file.into();
                return Ok(FlockLease::from_owned(owned));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() != std::io::ErrorKind::WouldBlock {
                return Err(format!(
                    "Cannot lock runtime build directory {}: {err}",
                    lock_path.display()
                ));
            }
        }
        #[cfg(windows)]
        {
            match crate::win32::lock_file(&file, true, true) {
                Ok(()) => return Ok(FlockLease::from_file(file)),
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.raw_os_error() == Some(33) => {}
                Err(err) => {
                    return Err(format!(
                        "Cannot lock runtime build directory {}: {err}",
                        lock_path.display()
                    ));
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out waiting for another runtime build holding {}",
                lock_path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn clean_stale_index_lock(root: &Path) {
    let stale = root.join("source.index.lock");
    if stale.exists() {
        match fs::remove_file(&stale) {
            Ok(()) => crate::mlog!(
                Warning,
                "Removed stale runtime snapshot index lock {}",
                stale.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => crate::mlog!(
                Warning,
                "Could not remove stale runtime snapshot index lock {}: {error}",
                stale.display()
            ),
        }
    }
}

fn normalize_repo_path(base_dir: &str, relative: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(base_dir).join(relative).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(segment) => {
                parts.push(segment.to_str()?.to_owned());
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn collect_non_dev_dep_paths(manifest: &Object, out: &mut Vec<String>) {
    fn visit_table(section: Option<&Value>, out: &mut Vec<String>) {
        let Some(Value::Object(table)) = section else {
            return;
        };
        let mut keys: Vec<&String> = table.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(path) = table[key]
                .as_object()
                .and_then(|entry| entry.get("path"))
                .and_then(Value::as_str)
            {
                out.push(path.to_owned());
            }
        }
    }
    for key in ["dependencies", "build-dependencies"] {
        visit_table(manifest.get(key), out);
    }
    if let Some(Value::Object(targets)) = manifest.get("target") {
        let mut target_keys: Vec<&String> = targets.keys().collect();
        target_keys.sort();
        for key in target_keys {
            if let Some(target) = targets[key].as_object() {
                for dep_key in ["dependencies", "build-dependencies"] {
                    visit_table(target.get(dep_key), out);
                }
            }
        }
    }
}

fn git_read_blobs_batch(
    project: &Path,
    git_env: &Env,
    revision: &str,
    paths: &[String],
    cancel: Option<&AtomicBool>,
) -> Result<Vec<Option<String>>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut stdin_buf = String::new();
    for path in paths {
        stdin_buf.push_str(revision);
        stdin_buf.push(':');
        stdin_buf.push_str(path);
        stdin_buf.push('\n');
    }
    let envs: Vec<(OsString, OsString)> = git_env
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    let output = child::run_captured(CaptureSpec {
        program: OsStr::new("git"),
        args: vec![OsString::from("cat-file"), OsString::from("--batch")],
        cwd: Some(project),
        env_clear: true,
        envs,
        timeout: ARTIFACT_PREPARATION_SECONDS,
        stdin: Some(stdin_buf.as_bytes()),
        cancel,
    })
    .map_err(|error| match error {
        CaptureError::Spawn(err) | CaptureError::Setup(err) => {
            format!("Read runtime Cargo manifests failed to start git: {err}")
        }
        CaptureError::Cancelled => {
            "Read runtime Cargo manifests was cancelled because a restart needs the generation."
                .into()
        }
        other => format!("Read runtime Cargo manifests failed: {other}"),
    })?;
    if !output.status.success() {
        return Err(format!(
            "Read runtime Cargo manifests failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let bytes = output.stdout.as_slice();
    let mut pos = 0usize;
    let mut results = Vec::with_capacity(paths.len());
    for _ in paths {
        let Some(nl_rel) = bytes[pos..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let header = std::str::from_utf8(&bytes[pos..pos + nl_rel]).unwrap_or("");
        pos += nl_rel + 1;
        if header.ends_with(" missing") {
            results.push(None);
            continue;
        }
        let mut parts = header.split_whitespace();
        let _oid = parts.next();
        let kind = parts.next().unwrap_or("");
        let size: usize = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("Unexpected git cat-file header: {header}"))?;
        let Some(end) = pos.checked_add(size) else {
            return Err("Truncated git cat-file --batch output".into());
        };
        if end > bytes.len() {
            return Err("Truncated git cat-file --batch output".into());
        }
        let body = if kind == "blob" {
            Some(String::from_utf8_lossy(&bytes[pos..end]).into_owned())
        } else {
            None
        };
        pos = end;
        if pos < bytes.len() && bytes[pos] == b'\n' {
            pos += 1;
        }
        results.push(body);
    }
    Ok(results)
}

fn resolve_transitive_crate_dirs(
    project: &Path,
    git_env: &Env,
    revision: &str,
    seeds: &[&str],
    cancel: Option<&AtomicBool>,
) -> Result<Option<BTreeSet<String>>, String> {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut frontier: VecDeque<String> = seeds.iter().map(|s| (*s).to_owned()).collect();
    while !frontier.is_empty() {
        let batch_dirs: Vec<String> = frontier.drain(..).collect();
        let mut to_fetch_dirs = Vec::new();
        let mut manifest_paths = Vec::new();
        for dir in batch_dirs {
            if visited.insert(dir.clone()) {
                manifest_paths.push(format!("{dir}/Cargo.toml"));
                to_fetch_dirs.push(dir);
            }
        }
        if manifest_paths.is_empty() {
            continue;
        }
        let manifests = git_read_blobs_batch(project, git_env, revision, &manifest_paths, cancel)?;
        if manifests.len() != to_fetch_dirs.len() {
            return Ok(None);
        }
        for (dir, maybe_text) in to_fetch_dirs.into_iter().zip(manifests) {
            let Some(text) = maybe_text else {
                if seeds.contains(&dir.as_str()) {
                    return Ok(None);
                }
                continue;
            };
            let Ok(parsed) = toml_lite::parse(&text) else {
                return Ok(None);
            };
            let mut dep_paths = Vec::new();
            collect_non_dev_dep_paths(&parsed, &mut dep_paths);
            for rel in dep_paths {
                let Some(norm) = normalize_repo_path(&dir, &rel) else {
                    return Ok(None);
                };
                if !visited.contains(&norm) {
                    frontier.push_back(norm);
                }
            }
        }
    }
    Ok(Some(visited))
}

#[derive(Clone, Debug)]
struct TreeFingerprints {
    runtime_input_digest: String,
    snapshot_input_digest: String,
}

fn digest_tree_lines(domain: &[u8], lines: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update([0u8]);
    for line in lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

fn compute_tree_fingerprints(
    project: &Path,
    environment: &Env,
    revision: &str,
    cancel: Option<&AtomicBool>,
) -> Result<TreeFingerprints, String> {
    let git_env = clean_git_env(environment);
    let runtime_crates =
        resolve_transitive_crate_dirs(project, &git_env, revision, RUNTIME_ROOT_CRATES, cancel)?;
    let Some(runtime_crates) = runtime_crates else {
        // Minimal fixture without workspace crate manifests: key on full root tree OID.
        let tree_oid = child::run(Spec {
            argv: vec![
                "git".into(),
                "rev-parse".into(),
                "--verify".into(),
                format!("{revision}^{{tree}}"),
            ],
            cwd: project,
            environment: &git_env,
            timeout: ARTIFACT_PREPARATION_SECONDS,
            progress: Some("Fingerprint runtime source tree"),
            termination_grace: PREFLIGHT_TERMINATION_GRACE,
            failure_subject: "Fingerprint runtime source tree",
            stdin: None,
            cancel,
        })?
        .stdout
        .trim()
        .to_owned();
        let digest = digest_tree_lines(b"tofu-runtime-tree-fallback/v1", &[tree_oid]);
        return Ok(TreeFingerprints {
            runtime_input_digest: digest.clone(),
            snapshot_input_digest: digest,
        });
    };

    let snapshot_extra_crates =
        resolve_transitive_crate_dirs(project, &git_env, revision, SNAPSHOT_EXTRA_CRATES, cancel)?
            .unwrap_or_default();

    let mut runtime_paths: BTreeSet<String> = STATIC_RUNTIME_INPUT_PATHS
        .iter()
        .map(|p| (*p).to_owned())
        .collect();
    runtime_paths.extend(runtime_crates);

    let mut all_paths = runtime_paths.clone();
    all_paths.extend(snapshot_extra_crates);

    let mut argv: Vec<String> = vec![
        "git".into(),
        "ls-tree".into(),
        revision.to_owned(),
        "--".into(),
    ];
    argv.extend(all_paths.iter().cloned());
    let output = child::run(Spec {
        argv,
        cwd: project,
        environment: &git_env,
        timeout: ARTIFACT_PREPARATION_SECONDS,
        progress: Some("Fingerprint runtime source tree"),
        termination_grace: PREFLIGHT_TERMINATION_GRACE,
        failure_subject: "Fingerprint runtime source tree",
        stdin: None,
        cancel,
    })?;

    let mut runtime_lines = Vec::new();
    let mut snapshot_lines = Vec::new();
    for line in output.stdout.lines() {
        let Some((_meta, path)) = line.split_once('\t') else {
            continue;
        };
        if runtime_paths.contains(path) {
            runtime_lines.push(line.to_owned());
        }
        snapshot_lines.push(line.to_owned());
    }
    runtime_lines.sort();
    snapshot_lines.sort();
    Ok(TreeFingerprints {
        runtime_input_digest: digest_tree_lines(b"tofu-runtime-inputs/v1", &runtime_lines),
        snapshot_input_digest: digest_tree_lines(b"tofu-snapshot-inputs/v1", &snapshot_lines),
    })
}

fn is_incremental_cache_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "incremental",
        "dep-graph",
        "query-cache",
        "work-products",
        "internal compiler error",
        "failed to load dep-graph",
        "corrupt",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn run_cargo_with_recovery(
    snapshot: &Path,
    environment: &Env,
    target: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    match run_cargo(snapshot, environment, target, cancel) {
        Ok(()) => Ok(()),
        Err(first_error) => {
            let cancelled = cancel.is_some_and(|flag| flag.load(Ordering::Acquire));
            let incremental_dir = target.join("release/incremental");
            if cancelled || !incremental_dir.is_dir() || !is_incremental_cache_error(&first_error) {
                return Err(first_error);
            }
            crate::mlog!(
                Warning,
                "Runtime cargo build hit incremental cache error; clearing {} and retrying once cleanly",
                incremental_dir.display()
            );
            let _ = fs::remove_dir_all(&incremental_dir);
            run_cargo(snapshot, environment, target, cancel)
        }
    }
}

fn content_key_for(binaries: &[(&str, &str)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-runtime-slot/v1\0");
    let mut sorted = binaries.to_vec();
    sorted.sort_by(|left, right| left.0.cmp(right.0));
    for (name, sha) in sorted {
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        hasher.update(sha.as_bytes());
        hasher.update([0u8]);
    }
    let hex: String = hex::encode(hasher.finalize());
    hex[..24].to_owned()
}

fn stage_one_binary(
    slot_dir: &Path,
    name: &'static str,
    source: &Path,
    expected_sha: &str,
) -> Result<PreparedBinary, String> {
    let dest = slot_dir.join(name);
    if fs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_file())
        && server_binary::is_executable_file(&dest)
        && sha256_file(&dest).ok().as_deref() == Some(expected_sha)
    {
        return Ok(PreparedBinary {
            name,
            binary: dest,
            sha256: expected_sha.to_owned(),
        });
    }
    let seq = STAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = slot_dir.join(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    let copy_result = (|| -> Result<(), String> {
        fs::copy(source, &tmp).map_err(|error| {
            format!(
                "Cannot stage {name} from {} to {}: {error}",
                source.display(),
                tmp.display()
            )
        })?;
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&tmp)
                .map_err(|error| format!("Cannot stat staged {name}: {error}"))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&tmp, perms)
                .map_err(|error| format!("Cannot chmod staged {name}: {error}"))?;
        }
        let staged_sha = sha256_file(&tmp)
            .map_err(|error| format!("Cannot fingerprint staged {name}: {error}"))?;
        if staged_sha != expected_sha {
            return Err(format!(
                "Staged {name} checksum mismatch (expected {expected_sha}, got {staged_sha})"
            ));
        }
        fs::rename(&tmp, &dest).map_err(|error| {
            format!(
                "Cannot atomically publish staged {name} to {}: {error}",
                dest.display()
            )
        })
    })();
    if let Err(error) = copy_result {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(PreparedBinary {
        name,
        binary: dest,
        sha256: expected_sha.to_owned(),
    })
}

/// Storage has its own admission and lifetime. Runtime prewarm must never
/// prune a storage generation between the disposable probe and replacement.
pub(crate) fn storage_slots(project: &Path) -> PathBuf {
    server_binary::build_root(project).join("storage-generations")
}

pub(crate) fn stage_storage_binary(
    project: &Path,
    source: &Path,
    sha256: &str,
) -> Result<PathBuf, String> {
    if !crate::certification::is_sha256(sha256) {
        return Err("Invalid storage engine SHA-256".into());
    }
    let slot = storage_slots(project).join(sha256);
    fs::create_dir_all(&slot).map_err(|error| {
        format!(
            "Cannot create storage generation {}: {error}",
            slot.display()
        )
    })?;
    if crate::win32::canonical_path(&slot) != slot {
        return Err(format!(
            "Storage generation must not be a symlink: {}",
            slot.display()
        ));
    }
    Ok(stage_one_binary(&slot, STORAGE_BIN, source, sha256)?.binary)
}

/// Only the restart owner, holding both preparation and lifecycle locks,
/// can retire unused copies after a successful swap. Known-good is separate.
pub(crate) fn retire_storage_slots(project: &Path, serving: &str) {
    let root = storage_slots(project);
    if !crate::certification::is_sha256(serving) || crate::win32::canonical_path(&root) != root {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name != serving
            && name.to_str().is_some_and(crate::certification::is_sha256)
            && entry.file_type().is_ok_and(|ty| ty.is_dir())
        {
            let _ = fs::remove_file(entry.path().join(STORAGE_BIN));
            let _ = fs::remove_dir(entry.path());
        }
    }
}

fn prune_old_generation_slots(generations_root: &Path, keep: &[&str]) {
    let Ok(entries) = fs::read_dir(generations_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if keep
            .iter()
            .any(|kept| !kept.is_empty() && *kept == name_str)
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

fn link_multicall_alias(source: &Path, dest: &Path) -> Result<(), String> {
    let seq = STAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("binary");
    let tmp = dest.with_file_name(format!(".{file_name}.link-{}-{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = fs::hard_link(source, &tmp)
        .or_else(|_| fs::copy(source, &tmp).map(|_| ()))
        .and_then(|()| fs::rename(&tmp, dest));
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "Cannot hardlink multicall alias {} -> {}: {error}",
            dest.display(),
            source.display()
        ));
    }
    Ok(())
}

fn stage_generation_binaries(
    root: &Path,
    previous_content_key: Option<&str>,
    server: PreparedBinary,
    engine: PreparedBinary,
    sql_authority: PreparedBinary,
) -> Result<(String, PreparedBinary, PreparedBinary, PreparedBinary), String> {
    let pairs = [
        (SERVER_BIN, server.sha256.as_str()),
        (ENGINE_BIN, engine.sha256.as_str()),
        (SQL_AUTHORITY_BIN, sql_authority.sha256.as_str()),
    ];
    let content_key = content_key_for(&pairs);
    let generations_root = root.join(GENERATIONS_DIR);
    let slot_dir = generations_root.join(&content_key);
    fs::create_dir_all(&slot_dir).map_err(|error| {
        format!(
            "Cannot create immutable generation slot {}: {error}",
            slot_dir.display()
        )
    })?;
    let engine_is_multicall = engine.sha256 == server.sha256;
    let (staged_server, staged_engine_opt, staged_sql) = std::thread::scope(|scope| {
        let h_server =
            scope.spawn(|| stage_one_binary(&slot_dir, SERVER_BIN, &server.binary, &server.sha256));
        let h_engine = (!engine_is_multicall).then(|| {
            scope.spawn(|| stage_one_binary(&slot_dir, ENGINE_BIN, &engine.binary, &engine.sha256))
        });
        let h_sql = scope.spawn(|| {
            stage_one_binary(
                &slot_dir,
                SQL_AUTHORITY_BIN,
                &sql_authority.binary,
                &sql_authority.sha256,
            )
        });
        (
            h_server
                .join()
                .unwrap_or_else(|_| Err("server staging worker panicked".into())),
            h_engine.map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("engine staging worker panicked".into()))
            }),
            h_sql
                .join()
                .unwrap_or_else(|_| Err("sql-authority staging worker panicked".into())),
        )
    });
    let staged_server = staged_server?;
    let staged_engine = match staged_engine_opt {
        Some(res) => res?,
        None => {
            let dest = slot_dir.join(ENGINE_BIN);
            link_multicall_alias(&staged_server.binary, &dest)?;
            PreparedBinary {
                name: ENGINE_BIN,
                binary: dest,
                sha256: staged_server.sha256.clone(),
            }
        }
    };
    let staged_sql = staged_sql?;
    let keep = [content_key.as_str(), previous_content_key.unwrap_or("")];
    prune_old_generation_slots(&generations_root, &keep);
    Ok((content_key, staged_server, staged_engine, staged_sql))
}

fn prepare_binaries_parallel(
    server_path: PathBuf,
    engine_path: PathBuf,
    sql_path: PathBuf,
) -> Result<(PreparedBinary, PreparedBinary, PreparedBinary), String> {
    let (server, engine, sql) = std::thread::scope(|scope| {
        let h_server = scope.spawn(|| prepared_binary(SERVER_BIN, server_path));
        let h_engine = scope.spawn(|| prepared_binary(ENGINE_BIN, engine_path));
        let h_sql = scope.spawn(|| prepared_binary(SQL_AUTHORITY_BIN, sql_path));
        (
            h_server
                .join()
                .unwrap_or_else(|_| Err("server fingerprint worker panicked".into())),
            h_engine
                .join()
                .unwrap_or_else(|_| Err("engine fingerprint worker panicked".into())),
            h_sql
                .join()
                .unwrap_or_else(|_| Err("sql-authority fingerprint worker panicked".into())),
        )
    });
    Ok((server?, engine?, sql?))
}

fn write_generation_manifest(
    manifest_path: &Path,
    revision: &str,
    fingerprints: &TreeFingerprints,
    content_key: &str,
    generation: &str,
    server: &PreparedBinary,
    engine: &PreparedBinary,
    sql_authority: &PreparedBinary,
) -> Result<(), String> {
    let mut binaries = Object::new();
    binaries.insert(SERVER_BIN.into(), binary_record(server));
    binaries.insert(ENGINE_BIN.into(), binary_record(engine));
    binaries.insert(SQL_AUTHORITY_BIN.into(), binary_record(sql_authority));
    let manifest = json!({
        "format": GENERATION_FORMAT,
        "sourceRevision": revision,
        "runtimeInputDigest": fingerprints.runtime_input_digest,
        "snapshotInputDigest": fingerprints.snapshot_input_digest,
        "contentKey": content_key,
        "generation": generation,
        "binaries": binaries,
    });
    write_private_atomic(manifest_path, &manifest).map_err(|error| {
        format!(
            "The runtime generation manifest {} could not be written: {error}",
            manifest_path.display()
        )
    })
}

fn ensure_snapshot_materialized(
    project: &Path,
    environment: &Env,
    revision: &str,
    fingerprints: &TreeFingerprints,
    root: &Path,
    snapshot: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let state_path = root.join(SNAPSHOT_STATE_FILE);
    let state = read_object(&state_path);
    if state.str_of("snapshotInputDigest") == fingerprints.snapshot_input_digest
        && snapshot.join(ROOT_MANIFEST).is_file()
    {
        return Ok(());
    }
    materialize_revision(project, environment, revision, root, snapshot, cancel)?;
    let next_state = json!({
        "sourceRevision": revision,
        "snapshotInputDigest": fingerprints.snapshot_input_digest,
    });
    let _ = write_private_atomic(&state_path, &next_state);
    Ok(())
}

fn try_reuse_audited_build_receipt(
    project: &Path,
    revision: &str,
    fingerprints: &TreeFingerprints,
    root: &Path,
    snapshot: &Path,
    manifest_path: &Path,
    previous_content_key: Option<&str>,
) -> Option<BuiltGeneration> {
    let short_rev = revision.get(..12)?;
    let releases_dir = project.join("data/releases");
    let prefix = format!("build-{short_rev}-");
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(&releases_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if !name_str.starts_with(&prefix) || !name_str.ends_with(".json") {
                return None;
            }
            let path = entry.path();
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    let canonical_project = canonical(project);

    for (_mtime, receipt_path) in candidates {
        let receipt = read_object(&receipt_path);
        if receipt.str_of("schema") != BUILD_RECEIPT_SCHEMA
            || receipt.str_of("sourceRevision") != revision
            || receipt.get("sourceClean").and_then(Value::as_bool) != Some(true)
            || receipt.str_of("profile") != "release"
            || receipt.get("locked").and_then(Value::as_bool) != Some(true)
        {
            continue;
        }
        let Some(artifacts) = receipt.get("artifacts").and_then(Value::as_array) else {
            continue;
        };
        let find_role = |wanted: &str| -> Option<(PathBuf, String)> {
            for entry in artifacts {
                let obj = entry.as_object()?;
                if obj.get("role").and_then(Value::as_str) != Some(wanted) {
                    continue;
                }
                if obj.get("kind").and_then(Value::as_str).unwrap_or("file") != "file" {
                    return None;
                }
                let rel = obj.get("path").and_then(Value::as_str)?;
                let sha = obj.get("sha256").and_then(Value::as_str)?;
                if rel.is_empty() || sha.len() != 64 {
                    return None;
                }
                let resolved = if Path::new(rel).is_absolute() {
                    PathBuf::from(rel)
                } else {
                    project.join(rel)
                };
                let canon = canonical(&resolved);
                if !canon.starts_with(&canonical_project) {
                    return None;
                }
                return Some((canon, sha.to_ascii_lowercase()));
            }
            None
        };
        let (
            Some((server_path, server_sha)),
            Some((engine_path, engine_sha)),
            Some((sql_path, sql_sha)),
        ) = (
            find_role("server"),
            find_role("engine"),
            find_role("sql-authority"),
        )
        else {
            continue;
        };
        let verified = std::thread::scope(|scope| {
            let verify_one = |name: &'static str, path: PathBuf, expected: String| {
                if server_binary::is_executable_file(&path)
                    && sha256_file(&path).ok().as_deref() == Some(expected.as_str())
                {
                    Some(PreparedBinary {
                        name,
                        binary: path,
                        sha256: expected,
                    })
                } else {
                    None
                }
            };
            let h_s = scope.spawn(move || verify_one(SERVER_BIN, server_path, server_sha));
            let h_e = scope.spawn(move || verify_one(ENGINE_BIN, engine_path, engine_sha));
            let h_q = scope.spawn(move || verify_one(SQL_AUTHORITY_BIN, sql_path, sql_sha));
            (
                h_s.join().ok().flatten(),
                h_e.join().ok().flatten(),
                h_q.join().ok().flatten(),
            )
        });
        let (Some(server_bin), Some(engine_bin), Some(sql_bin)) = verified else {
            continue;
        };
        let Ok((content_key, server_bin, engine_bin, sql_bin)) =
            stage_generation_binaries(root, previous_content_key, server_bin, engine_bin, sql_bin)
        else {
            continue;
        };
        let pairs = [
            (SERVER_BIN, server_bin.sha256.as_str()),
            (ENGINE_BIN, engine_bin.sha256.as_str()),
            (SQL_AUTHORITY_BIN, sql_bin.sha256.as_str()),
        ];
        let generation = generation_digest(Some(revision), &pairs);
        if write_generation_manifest(
            manifest_path,
            revision,
            fingerprints,
            &content_key,
            &generation,
            &server_bin,
            &engine_bin,
            &sql_bin,
        )
        .is_err()
        {
            continue;
        }
        crate::mlog!(
            Info,
            "Reused clean audited build receipt {} for {revision} (generation {generation})",
            receipt_path.display()
        );
        return Some(BuiltGeneration {
            server: PreparedServer {
                binary: server_bin.binary,
                sha256: server_bin.sha256,
                source_revision: Some(revision.to_owned()),
                fingerprints_path: project
                    .join("data")
                    .join(crate::fingerprint::BINARY_FINGERPRINTS_FILE),
            },
            engine: engine_bin,
            sql_authority: Some(sql_bin),
            source_root: snapshot.to_path_buf(),
            generation,
        });
    }
    None
}

fn materialize_revision(
    project: &Path,
    environment: &Env,
    revision: &str,
    root: &Path,
    snapshot: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    fs::create_dir_all(snapshot)
        .map_err(|error| format!("Cannot prepare runtime source snapshot: {error}"))?;
    clean_stale_index_lock(root);
    let mut git_env = clean_git_env(environment);
    git_env.insert(
        "GIT_INDEX_FILE".into(),
        root.join("source.index").to_string_lossy().into_owned(),
    );
    child::run(Spec {
        argv: vec![
            "git".into(),
            format!("--work-tree={}", snapshot.display()),
            "-c".into(),
            "core.sparseCheckout=false".into(),
            "read-tree".into(),
            "--reset".into(),
            "-u".into(),
            revision.to_owned(),
        ],
        cwd: project,
        environment: &git_env,
        timeout: ARTIFACT_PREPARATION_SECONDS,
        progress: Some("Prepare committed runtime source"),
        termination_grace: PREFLIGHT_TERMINATION_GRACE,
        failure_subject: "Prepare committed runtime source",
        stdin: None,
        cancel,
    })
    .map(|_| ())
}

fn generation_digest(revision: Option<&str>, binaries: &[(&str, &str)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(GENERATION_FORMAT.as_bytes());
    hasher.update([0u8]);
    hasher.update(revision.unwrap_or("").as_bytes());
    let mut sorted = binaries.to_vec();
    sorted.sort_by(|left, right| left.0.cmp(right.0));
    for (name, sha) in sorted {
        hasher.update([0u8]);
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        hasher.update(sha.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn binary_record(binary: &PreparedBinary) -> Value {
    json!({
        "path": binary.binary.to_string_lossy(),
        "sha256": binary.sha256,
    })
}

fn cached_generation(
    project: &Path,
    manifest_path: &Path,
    revision: &str,
    fingerprints: &TreeFingerprints,
    snapshot: &Path,
) -> Option<BuiltGeneration> {
    let manifest = read_object(manifest_path);
    if manifest.str_of("format") != GENERATION_FORMAT {
        return None;
    }
    let stored_revision = manifest.str_of("sourceRevision");
    let exact_revision = stored_revision == revision;
    let stored_input_digest = manifest.str_of("runtimeInputDigest");
    let input_digest_match =
        !stored_input_digest.is_empty() && stored_input_digest == fingerprints.runtime_input_digest;
    if !exact_revision && !input_digest_match {
        return None;
    }
    let binaries = manifest.obj_of("binaries");
    let specs: Vec<(&'static str, PathBuf, String)> = [SERVER_BIN, ENGINE_BIN, SQL_AUTHORITY_BIN]
        .into_iter()
        .map(|name| {
            let entry = binaries.obj_of(name);
            (
                name,
                PathBuf::from(entry.str_of("path")),
                entry.str_of("sha256").to_owned(),
            )
        })
        .collect();
    let verified: Vec<Option<PreparedBinary>> = std::thread::scope(|scope| {
        let handles: Vec<_> = specs
            .into_iter()
            .map(|(name, path, sha)| {
                scope.spawn(move || {
                    if !sha.is_empty()
                        && server_binary::is_executable_file(&path)
                        && sha256_file(&path).ok().as_deref() == Some(sha.as_str())
                    {
                        Some(PreparedBinary {
                            name,
                            binary: path,
                            sha256: sha,
                        })
                    } else {
                        None
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    let mut prepared: Vec<PreparedBinary> = verified.into_iter().collect::<Option<Vec<_>>>()?;
    let pairs: Vec<(&str, &str)> = prepared
        .iter()
        .map(|binary| (binary.name, binary.sha256.as_str()))
        .collect();
    let expected_stored_generation = generation_digest(Some(stored_revision), &pairs);
    if expected_stored_generation != manifest.str_of("generation") {
        return None;
    }
    let generation = if exact_revision {
        expected_stored_generation
    } else {
        generation_digest(Some(revision), &pairs)
    };
    let server = prepared.remove(0);
    let engine = prepared.remove(0);
    let sql = prepared.remove(0);
    if !exact_revision {
        let content_key = manifest.str_of("contentKey");
        let fallback_key = content_key_for(&[
            (SERVER_BIN, server.sha256.as_str()),
            (ENGINE_BIN, engine.sha256.as_str()),
            (SQL_AUTHORITY_BIN, sql.sha256.as_str()),
        ]);
        let key = if content_key.is_empty() {
            fallback_key.as_str()
        } else {
            content_key
        };
        let _ = write_generation_manifest(
            manifest_path,
            revision,
            fingerprints,
            key,
            &generation,
            &server,
            &engine,
            &sql,
        );
    }
    Some(BuiltGeneration {
        server: PreparedServer {
            binary: server.binary,
            sha256: server.sha256,
            source_revision: Some(revision.to_owned()),
            fingerprints_path: project
                .join("data")
                .join(crate::fingerprint::BINARY_FINGERPRINTS_FILE),
        },
        engine,
        sql_authority: Some(sql),
        source_root: snapshot.to_path_buf(),
        generation,
    })
}

fn build_generation(
    project: &Path,
    environment: &Env,
    revision: &str,
    cancel: Option<&AtomicBool>,
) -> Result<BuiltGeneration, String> {
    let root = project.join("target/tofu-managed-server");
    let _build_lock = acquire_build_lock(&root, cancel)?;
    let snapshot = root.join("source");
    let target = root.join("build");
    let manifest_path = root.join(GENERATION_FILE);
    let previous_content_key = {
        let previous = read_object(&manifest_path);
        let key = previous.str_of("contentKey");
        (!key.is_empty()).then(|| key.to_owned())
    };
    let fingerprints = compute_tree_fingerprints(project, environment, revision, cancel)?;
    ensure_snapshot_materialized(
        project,
        environment,
        revision,
        &fingerprints,
        &root,
        &snapshot,
        cancel,
    )?;
    if let Some(cached) =
        cached_generation(project, &manifest_path, revision, &fingerprints, &snapshot)
    {
        crate::mlog!(
            Info,
            "Reusing Rust runtime generation from {revision} ({})",
            cached.generation
        );
        return Ok(cached);
    }
    if let Some(reused) = try_reuse_audited_build_receipt(
        project,
        revision,
        &fingerprints,
        &root,
        &snapshot,
        &manifest_path,
        previous_content_key.as_deref(),
    ) {
        return Ok(reused);
    }
    crate::mlog!(Info, "Preparing Rust runtime generation from {revision}");
    let mut build_environment = environment.clone();
    build_environment.insert("TOFU_SERVER_SOURCE_REVISION".into(), revision.to_owned());
    run_cargo_with_recovery(&snapshot, &build_environment, &target, cancel)?;
    let release = target.join("release");
    // Hardlink `tofu-engine` to the compiled multicall `tofu-server` image.
    link_multicall_alias(&release.join(SERVER_BIN), &release.join(ENGINE_BIN))?;
    let (raw_server, raw_engine, raw_sql) = prepare_binaries_parallel(
        release.join(SERVER_BIN),
        release.join(ENGINE_BIN),
        release.join(SQL_AUTHORITY_BIN),
    )?;
    let (content_key, server, engine, sql_authority) = stage_generation_binaries(
        &root,
        previous_content_key.as_deref(),
        raw_server,
        raw_engine,
        raw_sql,
    )?;
    let pairs: Vec<(&str, &str)> = vec![
        (SERVER_BIN, server.sha256.as_str()),
        (ENGINE_BIN, engine.sha256.as_str()),
        (SQL_AUTHORITY_BIN, sql_authority.sha256.as_str()),
    ];
    let generation = generation_digest(Some(revision), &pairs);
    write_generation_manifest(
        &manifest_path,
        revision,
        &fingerprints,
        &content_key,
        &generation,
        &server,
        &engine,
        &sql_authority,
    )?;
    let server = PreparedServer {
        binary: server.binary,
        sha256: server.sha256,
        source_revision: Some(revision.to_owned()),
        fingerprints_path: project
            .join("data")
            .join(crate::fingerprint::BINARY_FINGERPRINTS_FILE),
    };
    crate::mlog!(
        Info,
        "Rust runtime generation {generation} ready from {revision}"
    );
    Ok(BuiltGeneration {
        server,
        engine,
        sql_authority: Some(sql_authority),
        source_root: snapshot,
        generation,
    })
}

fn prepared_binary(name: &'static str, binary: PathBuf) -> Result<PreparedBinary, String> {
    if !server_binary::is_executable_file(&binary) {
        return Err(format!(
            "Required {} executable is missing or not executable: {}",
            name,
            binary.display()
        ));
    }
    Ok(PreparedBinary {
        sha256: sha256_file(&binary)
            .map_err(|error| format!("Cannot fingerprint {}: {error}", binary.display()))?,
        binary,
        name,
    })
}

fn prepared_server(
    project: &Path,
    binary: PathBuf,
    revision: Option<String>,
) -> Result<PreparedServer, String> {
    if !server_binary::is_executable_file(&binary) {
        return Err(format!(
            "Rust serving binary '{SERVER_BIN}' is missing or not executable: {}",
            binary.display()
        ));
    }
    Ok(PreparedServer {
        sha256: sha256_file(&binary)
            .map_err(|error| format!("Cannot fingerprint {}: {error}", binary.display()))?,
        source_revision: revision,
        binary,
        fingerprints_path: project
            .join("data")
            .join(crate::fingerprint::BINARY_FINGERPRINTS_FILE),
    })
}

fn prepared_binary_with(
    name: &'static str,
    binary: PathBuf,
    fingerprints: &mut crate::fingerprint::BinaryFingerprints,
) -> Result<PreparedBinary, String> {
    if !server_binary::is_executable_file(&binary) {
        return Err(format!(
            "Required {} executable is missing or not executable: {}",
            name,
            binary.display()
        ));
    }
    Ok(PreparedBinary {
        sha256: fingerprints
            .sha256(&binary)
            .map_err(|error| format!("Cannot fingerprint {}: {error}", binary.display()))?,
        binary,
        name,
    })
}

/// Resolve a published release pinned by its exact server digest, without
/// consulting checkout HEAD or invoking cargo.
///
/// `data/releases/current/tofu-server` is canonicalized once: the returned
/// runtime names the immutable slot binary, so a concurrent symlink flip of
/// `current` cannot change the bytes between verification and launch. Every
/// mismatch or missing binary fails closed; this never falls back to building
/// the checkout from HEAD.
pub fn prepare_pinned_release(
    project: &Path,
    expected_sha: &str,
) -> Result<PreparedRuntime, String> {
    if !crate::certification::is_sha256(expected_sha) {
        return Err(format!(
            "Pinned release digest '{expected_sha}' is not a lowercase SHA-256 digest"
        ));
    }
    let project = canonical(project);
    let release_binary =
        crate::win32::join_posix_rel(&project, crate::deploy_receipt::RELEASES_RELATIVE)
            .join(crate::deploy_receipt::CURRENT_LINK)
            .join(crate::win32::exe_name(SERVER_BIN));
    let binary = fs::canonicalize(&release_binary)
        .map(crate::win32::normalize_path)
        .map_err(|error| {
            format!(
                "Pinned release binary {} cannot be resolved: {error}",
                release_binary.display()
            )
        })?;
    let slot_dir = binary.parent().ok_or_else(|| {
        format!(
            "Pinned release binary {} has no release slot directory",
            binary.display()
        )
    })?;
    if !server_binary::is_executable_file(&binary) {
        return Err(format!(
            "Required {SERVER_BIN} executable is missing or not executable: {}",
            binary.display()
        ));
    }
    let fingerprints_path = project
        .join("data")
        .join(crate::fingerprint::BINARY_FINGERPRINTS_FILE);
    let mut fingerprints = crate::fingerprint::BinaryFingerprints::load(fingerprints_path.clone());
    let server_sha256 = fingerprints
        .sha256(&binary)
        .map_err(|error| format!("Cannot fingerprint {}: {error}", binary.display()))?;
    if server_sha256 != expected_sha {
        let _ = fingerprints.flush();
        return Err(format!(
            "Pinned release server {} hashes to {server_sha256}, expected {expected_sha}; refusing to restart",
            binary.display()
        ));
    }
    let manifest_path = slot_dir.join(crate::deploy_receipt::MANIFEST_FILE);
    let manifest = read_object(&manifest_path);
    let declared = manifest.str_of("sha256").trim().to_ascii_lowercase();
    if !declared.is_empty() && declared != expected_sha {
        let _ = fingerprints.flush();
        return Err(format!(
            "Pinned release manifest {} declares server sha256 {declared}, expected {expected_sha}; refusing to restart",
            manifest_path.display()
        ));
    }
    let revision = manifest_source_revision(&manifest);
    let engine = prepared_binary_with(
        ENGINE_BIN,
        slot_dir.join(crate::win32::exe_name(ENGINE_BIN)),
        &mut fingerprints,
    )?;
    let sql_authority = prepared_binary_with(
        SQL_AUTHORITY_BIN,
        slot_dir.join(crate::win32::exe_name(SQL_AUTHORITY_BIN)),
        &mut fingerprints,
    )?;
    let _ = fingerprints.flush();
    let pairs = vec![
        (SERVER_BIN, server_sha256.as_str()),
        (ENGINE_BIN, engine.sha256.as_str()),
        (SQL_AUTHORITY_BIN, sql_authority.sha256.as_str()),
    ];
    let generation = generation_digest(revision.as_deref(), &pairs);
    Ok(PreparedRuntime {
        server: PreparedServer {
            binary,
            sha256: server_sha256,
            source_revision: revision.clone(),
            fingerprints_path,
        },
        engine,
        sql_authority: Some(sql_authority),
        source_revision: revision,
        source_root: None,
        generation,
    })
}

/// Resolve one runtime generation. Source checkouts build from the committed
/// revision; a published release is reused only when its own manifest names
/// the same revision. Explicit operator pins keep their selected executables.
pub fn prepare(
    project: &Path,
    source_root: &Path,
    environment: &Env,
) -> Result<PreparedRuntime, String> {
    prepare_with_cancel(project, source_root, environment, None)
}

pub fn prepare_with_cancel(
    project: &Path,
    source_root: &Path,
    environment: &Env,
    cancel: Option<&AtomicBool>,
) -> Result<PreparedRuntime, String> {
    let project = canonical(project);
    let canonical_release = project
        .join("data")
        .join("releases")
        .join("current")
        .join(crate::win32::exe_name(SERVER_BIN));
    let explicit_pin = environment
        .get(server_binary::EXPLICIT_ENV)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| !same_path(path, &canonical_release));
    let revision = git_revision(&project, environment)?;
    let release_revision = release_source_revision(&project);

    if explicit_pin.is_none() {
        if let Some(revision) = revision.as_deref() {
            let reuse_release = server_binary::is_executable_file(&canonical_release)
                && release_matches(&project, &canonical_release, revision);
            if reuse_release {
                let server = prepared_server(
                    &project,
                    canonical_release.clone(),
                    Some(revision.to_owned()),
                )?;
                let release_dir = canonical_release.parent().unwrap_or(&project);
                let bundled_engine = release_dir.join(crate::win32::exe_name(ENGINE_BIN));
                let bundled_sql = release_dir.join(crate::win32::exe_name(SQL_AUTHORITY_BIN));
                if server_binary::is_executable_file(&bundled_engine)
                    && server_binary::is_executable_file(&bundled_sql)
                {
                    let engine = prepared_binary(ENGINE_BIN, bundled_engine)?;
                    let sql_authority = prepared_binary(SQL_AUTHORITY_BIN, bundled_sql)?;
                    let pairs = vec![
                        (SERVER_BIN, server.sha256.as_str()),
                        (ENGINE_BIN, engine.sha256.as_str()),
                        (SQL_AUTHORITY_BIN, sql_authority.sha256.as_str()),
                    ];
                    let generation = generation_digest(Some(revision), &pairs);
                    return Ok(PreparedRuntime {
                        server,
                        engine,
                        sql_authority: Some(sql_authority),
                        source_revision: Some(revision.to_owned()),
                        source_root: None,
                        generation,
                    });
                }
                let built = build_generation(&project, environment, revision, cancel)?;
                let generation = {
                    let mut pairs = vec![
                        (SERVER_BIN, server.sha256.as_str()),
                        (ENGINE_BIN, built.engine.sha256.as_str()),
                    ];
                    if let Some(sql) = &built.sql_authority {
                        pairs.push((SQL_AUTHORITY_BIN, sql.sha256.as_str()));
                    }
                    generation_digest(Some(revision), &pairs)
                };
                return Ok(PreparedRuntime {
                    server,
                    engine: built.engine,
                    sql_authority: built.sql_authority,
                    source_revision: Some(revision.to_owned()),
                    source_root: Some(built.source_root),
                    generation,
                });
            }
            let built = build_generation(&project, environment, revision, cancel)?;
            return Ok(PreparedRuntime {
                server: built.server,
                engine: built.engine,
                sql_authority: built.sql_authority,
                source_revision: Some(revision.to_owned()),
                source_root: Some(built.source_root),
                generation: built.generation,
            });
        }
    }

    let binary = explicit_pin
        .or_else(|| server_binary::discover(&project, source_root, environment))
        .ok_or_else(|| {
            format!(
                "Rust serving binary '{SERVER_BIN}' not found; build it with: {}",
                server_binary::BUILD_HINT
            )
        })?;
    let selected_revision = if same_path(&binary, &canonical_release) {
        release_revision.clone()
    } else {
        environment
            .get(SOURCE_REVISION_ENV)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let server = prepared_server(&project, binary, selected_revision.clone())?;
    let engine_binary =
        resident::resolve_execution_runtime(&project, Some(source_root), environment)?;
    let engine = prepared_binary(ENGINE_BIN, engine_binary)?;
    // A pinned/packaged runtime has no committed snapshot to build from. The
    // selected storage backend still resolves its own SQL authority at plan
    // time; this generation only pins the API and execution engine.
    let sql_authority = None;
    let pairs = vec![
        (SERVER_BIN, server.sha256.as_str()),
        (ENGINE_BIN, engine.sha256.as_str()),
    ];
    let generation = generation_digest(selected_revision.as_deref(), &pairs);
    Ok(PreparedRuntime {
        server,
        engine,
        sql_authority,
        source_revision: selected_revision,
        source_root: None,
        generation,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tofu-runtime-binaries-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn make_exec(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn repository(label: &str) -> PathBuf {
        let root = scratch(label);
        for package in ["tofu-server", "tofu-core-rs", "tofu-sql-authority"] {
            fs::create_dir_all(root.join("packages").join(package)).unwrap();
            fs::write(
                root.join("packages").join(package).join("Cargo.toml"),
                format!("[package]\nname = \"{package}\"\n"),
            )
            .unwrap();
        }
        fs::write(root.join(ROOT_MANIFEST), "[workspace]\nmembers = []\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(
            &root,
            &[
                "-c",
                "user.name=Tofu Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        );
        root
    }

    fn fake_cargo(root: &Path) {
        let cargo = root.join("tools/cargo");
        make_exec(
            &cargo,
            r#"#!/bin/sh
set -eu
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
mkdir -p "$target/release"
printf '%s' "${TOFU_SERVER_SOURCE_REVISION:-}" > "$target/release/build-env.txt"
for bin in tofu-server tofu-engine tofu-sql-authority; do
  printf '%s committed\n' "$bin" > "$target/release/$bin"
  chmod 700 "$target/release/$bin"
done
"#,
        );
    }

    fn env_with_cargo(root: &Path) -> Env {
        Env::from([(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", root.join("tools").display()),
        )])
    }

    #[test]
    fn a_source_generation_builds_every_long_lived_binary_from_the_commit() {
        let root = repository("source");
        fake_cargo(&root);
        let environment = env_with_cargo(&root);
        let revision = git(&root, &["rev-parse", "HEAD"]);
        fs::write(root.join("README.md"), "concurrent local edit\n").unwrap();

        let runtime = prepare(&root, &root, &environment).unwrap();
        assert_eq!(runtime.source_revision.as_deref(), Some(revision.as_str()));
        assert_eq!(
            fs::read_to_string(root.join("target/tofu-managed-server/build/release/build-env.txt"))
                .unwrap(),
            revision,
            "the build must embed the committed revision for the update check"
        );
        assert_eq!(
            fs::read_to_string(&runtime.server.binary).unwrap(),
            "tofu-server committed\n"
        );
        // `tofu-engine` is hardlinked to the multicall `tofu-server` image.
        assert_eq!(
            fs::read_to_string(&runtime.engine.binary).unwrap(),
            "tofu-server committed\n"
        );
        assert_eq!(runtime.engine.sha256, runtime.server.sha256);
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(&runtime.engine.binary).unwrap().ino(),
                fs::metadata(&runtime.server.binary).unwrap().ino(),
                "staged tofu-engine must share inode with multicall tofu-server"
            );
        }
        assert!(runtime
            .server
            .binary
            .starts_with(root.join("target/tofu-managed-server")));
        assert!(runtime
            .engine
            .binary
            .starts_with(root.join("target/tofu-managed-server")));
        assert!(runtime.verify().is_ok());

        // A cached generation survives a broken cargo; nothing is rebuilt.
        fs::write(root.join("tools/cargo"), "#!/bin/sh\nexit 1\n").unwrap();
        let cached = prepare(&root, &root, &environment).unwrap();
        assert_eq!(cached.generation, runtime.generation);
        assert_eq!(
            fs::read_to_string(&cached.engine.binary).unwrap(),
            "tofu-server committed\n"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_release_from_another_revision_does_not_win_over_the_commit() {
        let root = repository("release-stale");
        fake_cargo(&root);
        let release = root.join("data/releases/current");
        make_exec(&release.join("tofu-server"), "#!/bin/sh\n# stale release\n");
        fs::write(
            release.join("manifest.json"),
            r#"{"sourceRevision":"0000000000000000000000000000000000000000"}"#,
        )
        .unwrap();
        let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
        assert_ne!(runtime.server.binary, release.join("tofu-server"));
        assert!(runtime
            .server
            .binary
            .starts_with(root.join("target/tofu-managed-server")));
        assert_eq!(
            fs::read_to_string(&runtime.server.binary).unwrap(),
            "tofu-server committed\n"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_release_at_head_is_paired_with_a_fresh_resident_generation() {
        let root = repository("release-current");
        fake_cargo(&root);
        let revision = git(&root, &["rev-parse", "HEAD"]);
        let release = root.join("data/releases/current");
        make_exec(&release.join("tofu-server"), "#!/bin/sh\n# published\n");
        fs::write(
            release.join("manifest.json"),
            format!(r#"{{"sourceRevision":"{revision}"}}"#),
        )
        .unwrap();
        let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
        assert_eq!(runtime.server.binary, release.join("tofu-server"));
        assert!(runtime
            .engine
            .binary
            .starts_with(root.join("target/tofu-managed-server")));
        assert!(runtime.verify().is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn explicit_pins_skip_the_source_build() {
        let root = repository("pinned");
        fake_cargo(&root);
        fs::remove_dir_all(root.join("tools")).unwrap();
        let server = root.join("pins/tofu-server");
        let engine = root.join("pins/tofu-engine");
        make_exec(&server, "#!/bin/sh\n# pinned server\n");
        make_exec(&engine, "#!/bin/sh\n# pinned engine\n");
        let mut environment = Env::new();
        environment.insert(
            server_binary::EXPLICIT_ENV.into(),
            server.to_string_lossy().into_owned(),
        );
        environment.insert(
            resident::EXECUTION_ENGINE_BIN_ENV.into(),
            engine.to_string_lossy().into_owned(),
        );
        environment.insert(SQL_AUTHORITY_ENV.into(), "/pins/sql-authority".into());
        let runtime = prepare(&root, &root, &environment).unwrap();
        assert_eq!(runtime.server.binary, server);
        assert_eq!(runtime.engine.binary, engine);
        assert!(runtime.source_revision.is_none());
        assert!(!root.join("target/tofu-managed-server").exists());
        // A pinned/packaged runtime has no SQL generation; it must not erase
        // the operator's own SQL authority selection.
        assert_eq!(
            runtime
                .apply(&environment)
                .get(SQL_AUTHORITY_ENV)
                .map(String::as_str),
            Some("/pins/sql-authority")
        );
        let _ = fs::remove_dir_all(root);
    }

    fn write_toolchain_stubs(bin_dir: &Path) {
        make_exec(
            &bin_dir.join("rustc"),
            "#!/bin/sh\nprintf 'rustc-from-prepended-path\\n'\n",
        );
        make_exec(
            &bin_dir.join("cargo"),
            r#"#!/bin/sh
set -eu
rustc_out="$(rustc --version)"
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
printf '%s' "$rustc_out" > "$target/release/rustc-probe.txt"
"#,
        );
    }

    #[test]
    fn run_cargo_resolves_cargo_home_bin_and_prepends_path_when_path_is_stripped() {
        let root = scratch("cargo-home");
        let empty_bin = root.join("empty-bin");
        let cargo_home = root.join("cargo-home");
        let cargo_bin = cargo_home.join("bin");
        let target = root.join("target");
        fs::create_dir_all(&empty_bin).unwrap();
        fs::create_dir_all(target.join("release")).unwrap();
        write_toolchain_stubs(&cargo_bin);

        let mut env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            (
                "CARGO_HOME".into(),
                cargo_home.to_string_lossy().into_owned(),
            ),
        ]);
        let mut resolved_env = env.clone();
        let resolved = resolve_cargo_for_build(&mut resolved_env).unwrap();
        assert_eq!(PathBuf::from(&resolved), cargo_bin.join("cargo"));
        let path_entries: Vec<PathBuf> =
            std::env::split_paths(resolved_env.get("PATH").unwrap()).collect();
        assert_eq!(path_entries.first(), Some(&cargo_bin));
        assert!(path_entries.contains(&empty_bin));

        // Running `run_cargo` directly with the stripped PATH must find both
        // `cargo` and sibling `rustc` via the prepended PATH entry.
        run_cargo(&root, &env, &target, None).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("release/rustc-probe.txt")).unwrap(),
            "rustc-from-prepended-path"
        );

        // If PATH already contains cargo_bin, resolve_cargo_for_build does not
        // duplicate it.
        env.insert(
            "PATH".into(),
            format!("{}:{}", cargo_bin.display(), empty_bin.display()),
        );
        let before_path = env.get("PATH").cloned().unwrap();
        let resolved_again = resolve_cargo_for_build(&mut env).unwrap();
        assert_eq!(PathBuf::from(resolved_again), cargo_bin.join("cargo"));
        assert_eq!(env.get("PATH").unwrap(), &before_path);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn run_cargo_resolves_home_dot_cargo_bin_and_falls_back_cleanly() {
        let root = scratch("home-cargo");
        let empty_bin = root.join("empty-bin");
        let fake_home = root.join("fake-home");
        let cargo_bin = fake_home.join(".cargo/bin");
        let target = root.join("target");
        fs::create_dir_all(&empty_bin).unwrap();
        fs::create_dir_all(target.join("release")).unwrap();
        write_toolchain_stubs(&cargo_bin);

        let env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            ("HOME".into(), fake_home.to_string_lossy().into_owned()),
        ]);
        let mut resolved_env = env.clone();
        let resolved = resolve_cargo_for_build(&mut resolved_env).unwrap();
        assert_eq!(PathBuf::from(&resolved), cargo_bin.join("cargo"));
        assert_eq!(
            std::env::split_paths(resolved_env.get("PATH").unwrap()).next(),
            Some(cargo_bin.clone())
        );

        run_cargo(&root, &env, &target, None).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("release/rustc-probe.txt")).unwrap(),
            "rustc-from-prepended-path"
        );

        // When no cargo executable exists anywhere, fail naming the
        // searched locations, without mutating PATH.
        let mut bare_env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            (
                "HOME".into(),
                root.join("missing-home").to_string_lossy().into_owned(),
            ),
        ]);
        let error = resolve_cargo_for_build(&mut bare_env).unwrap_err();
        assert!(error.contains("cargo executable not found"), "{error}");
        assert!(error.contains("missing-home"), "{error}");
        assert_eq!(
            bare_env.get("PATH").unwrap(),
            &empty_bin.to_string_lossy().into_owned()
        );

        let _ = fs::remove_dir_all(root);
    }

    fn commit_all(root: &Path, message: &str) -> String {
        git(root, &["add", "."]);
        git(
            root,
            &[
                "-c",
                "user.name=Tofu Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                message,
            ],
        );
        git(root, &["rev-parse", "HEAD"])
    }

    #[test]
    fn non_runtime_commit_reuses_immutable_generation_without_rebuilding() {
        let root = repository("reuse-doc-commit");
        fake_cargo(&root);
        let environment = env_with_cargo(&root);
        let first_rev = git(&root, &["rev-parse", "HEAD"]);
        let first = prepare(&root, &root, &environment).unwrap();
        assert_eq!(first.source_revision.as_deref(), Some(first_rev.as_str()));
        assert!(
            first
                .server
                .binary
                .starts_with(root.join("target/tofu-managed-server/generations")),
            "staged binaries must live in an immutable generation slot: {}",
            first.server.binary.display()
        );

        // Overwriting mutable build/release must NOT invalidate the staged generation.
        fs::write(
            root.join("target/tofu-managed-server/build/release/tofu-server"),
            "corrupted in-place build output\n",
        )
        .unwrap();
        assert!(first.verify().is_ok());

        // Break cargo and commit a docs-only change: runtime must reuse the
        // existing staged binaries and advance sourceRevision without cargo.
        make_exec(&root.join("tools/cargo"), "#!/bin/sh\nexit 1\n");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/notes.md"), "docs change\n").unwrap();
        let second_rev = commit_all(&root, "docs only");
        assert_ne!(second_rev, first_rev);

        let second = prepare(&root, &root, &environment).unwrap();
        assert_eq!(second.source_revision.as_deref(), Some(second_rev.as_str()));
        assert_eq!(second.server.binary, first.server.binary);
        assert_eq!(second.server.sha256, first.server.sha256);
        assert_ne!(second.generation, first.generation);
        assert!(second.verify().is_ok());

        // A tofu-db-only commit refreshes the committed snapshot for native_engine
        // while still reusing the staged server/engine/sql binaries without cargo.
        fs::create_dir_all(root.join("packages/tofu-db/src")).unwrap();
        fs::write(
            root.join("packages/tofu-db/Cargo.toml"),
            "[package]\nname = \"tofu-db\"\n",
        )
        .unwrap();
        fs::write(root.join("packages/tofu-db/src/lib.rs"), "pub fn v1() {}\n").unwrap();
        let third_rev = commit_all(&root, "tofu-db only");
        let third = prepare(&root, &root, &environment).unwrap();
        assert_eq!(third.source_revision.as_deref(), Some(third_rev.as_str()));
        assert_eq!(third.server.sha256, first.server.sha256);
        assert_eq!(
            fs::read_to_string(
                third
                    .source_root
                    .as_ref()
                    .unwrap()
                    .join("packages/tofu-db/src/lib.rs")
            )
            .unwrap(),
            "pub fn v1() {}\n"
        );

        // Editing a runtime crate MUST trigger cargo (which now fails because cargo exits 1).
        fs::write(
            root.join("packages/tofu-server/lib.rs"),
            "pub fn changed() {}\n",
        )
        .unwrap();
        let _fourth_rev = commit_all(&root, "runtime crate change");
        assert!(prepare(&root, &root, &environment).is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stale_snapshot_index_lock_is_cleaned_automatically_under_build_lock() {
        let root = repository("stale-index-lock");
        fake_cargo(&root);
        let environment = env_with_cargo(&root);
        let managed = root.join("target/tofu-managed-server");
        fs::create_dir_all(&managed).unwrap();
        fs::write(managed.join("source.index.lock"), "leftover from SIGKILL\n").unwrap();

        let runtime = prepare(&root, &root, &environment).unwrap();
        assert!(runtime.verify().is_ok());
        assert!(!managed.join("source.index.lock").exists());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn clean_audited_build_receipt_is_reused_without_running_cargo() {
        let root = repository("audited-receipt");
        // Cargo would fail if invoked.
        make_exec(&root.join("tools/cargo"), "#!/bin/sh\nexit 1\n");
        let environment = env_with_cargo(&root);
        let revision = git(&root, &["rev-parse", "HEAD"]);
        let release_dir = root.join("target/release");
        make_exec(
            &release_dir.join("tofu-server"),
            "#!/bin/sh\necho audited-server\n",
        );
        make_exec(
            &release_dir.join("tofu-engine"),
            "#!/bin/sh\necho audited-engine\n",
        );
        make_exec(
            &release_dir.join("tofu-sql-authority"),
            "#!/bin/sh\necho audited-sql\n",
        );
        let s_sha = sha256_file(&release_dir.join("tofu-server")).unwrap();
        let e_sha = sha256_file(&release_dir.join("tofu-engine")).unwrap();
        let q_sha = sha256_file(&release_dir.join("tofu-sql-authority")).unwrap();
        let receipt_path = root.join(format!(
            "data/releases/build-{}-{}.json",
            &revision[..12],
            &s_sha[..12]
        ));
        fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
        fs::write(
            &receipt_path,
            serde_json::to_string_pretty(&json!({
                "schema": BUILD_RECEIPT_SCHEMA,
                "sourceRevision": revision,
                "sourceClean": true,
                "profile": "release",
                "locked": true,
                "artifacts": [
                    { "role": "server", "path": "target/release/tofu-server", "kind": "file", "sha256": s_sha },
                    { "role": "engine", "path": "target/release/tofu-engine", "kind": "file", "sha256": e_sha },
                    { "role": "sql-authority", "path": "target/release/tofu-sql-authority", "kind": "file", "sha256": q_sha }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let runtime = prepare(&root, &root, &environment).unwrap();
        assert_eq!(runtime.server.sha256, s_sha);
        assert_eq!(runtime.engine.sha256, e_sha);
        assert_eq!(runtime.sql_authority.as_ref().unwrap().sha256, q_sha);
        assert!(runtime
            .server
            .binary
            .starts_with(root.join("target/tofu-managed-server/generations")));
        assert!(runtime.verify().is_ok());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn corrupted_incremental_cache_triggers_clean_single_retry() {
        let root = repository("incremental-recovery");
        let cargo = root.join("tools/cargo");
        make_exec(
            &cargo,
            r#"#!/bin/sh
set -eu
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
if [ -d "$target/release/incremental" ]; then
  echo "error: failed to load dep-graph from incremental cache" >&2
  exit 101
fi
mkdir -p "$target/release"
for bin in tofu-server tofu-engine tofu-sql-authority; do
  printf '%s recovered\n' "$bin" > "$target/release/$bin"
  chmod 700 "$target/release/$bin"
done
"#,
        );
        let corrupted = root.join("target/tofu-managed-server/build/release/incremental/bad");
        fs::create_dir_all(&corrupted).unwrap();
        fs::write(corrupted.join("dep-graph.bin"), "corrupt").unwrap();

        let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
        assert!(runtime.verify().is_ok());
        assert_eq!(
            fs::read_to_string(&runtime.server.binary).unwrap(),
            "tofu-server recovered\n"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn acquire_build_lock_rejects_symlink_and_fifo_without_blocking() {
        let root = scratch("build-lock-special");

        let target = root.join("target-lock");
        fs::write(&target, b"real").unwrap();
        let sym_dir = root.join("sym");
        fs::create_dir_all(&sym_dir).unwrap();
        std::os::unix::fs::symlink(&target, sym_dir.join(BUILD_LOCK_FILE)).unwrap();
        let sym_err = match acquire_build_lock(&sym_dir, None) {
            Ok(_) => panic!("acquire_build_lock must reject a symlink lockfile"),
            Err(err) => err,
        };
        assert!(!sym_err.is_empty());

        let dangling_target = root.join("dangling-target");
        let dangling_dir = root.join("dangling");
        fs::create_dir_all(&dangling_dir).unwrap();
        std::os::unix::fs::symlink(&dangling_target, dangling_dir.join(BUILD_LOCK_FILE)).unwrap();
        assert!(acquire_build_lock(&dangling_dir, None).is_err());
        assert!(
            !dangling_target.exists(),
            "acquire_build_lock must not create a dangling symlink target"
        );

        let clean_dir = root.join("clean");
        let lease = acquire_build_lock(&clean_dir, None).unwrap();
        let mode = fs::symlink_metadata(clean_dir.join(BUILD_LOCK_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        drop(lease);

        let fifo_dir = root.join("fifo");
        fs::create_dir_all(&fifo_dir).unwrap();
        let fifo = fifo_dir.join(BUILD_LOCK_FILE);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let fifo_dir_clone = fifo_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let result = acquire_build_lock(&fifo_dir_clone, None).map(|_| ());
            let _ = tx.send(result);
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            let _ = OpenOptions::new().write(true).open(&fifo);
        }
        handle.join().unwrap();
        let result = outcome.expect("acquire_build_lock blocked on FIFO");
        assert!(
            result.is_err(),
            "acquire_build_lock must reject FIFO lockfile"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn git_read_blobs_batch_reads_binary_and_respects_cancel() {
        let root = repository("blob-batch");
        let binary_bytes: &[u8] = b"\xff\xfe\x00not-utf8\nline2";
        fs::write(root.join("bin.dat"), binary_bytes).unwrap();
        fs::write(root.join("after.txt"), "hello after binary\n").unwrap();
        let revision = commit_all(&root, "add binary and text blobs");
        let git_env = clean_git_env(&env_with_cargo(&root));

        let paths = vec![
            "bin.dat".to_owned(),
            "missing.txt".to_owned(),
            "after.txt".to_owned(),
        ];
        let blobs = git_read_blobs_batch(&root, &git_env, &revision, &paths, None).unwrap();
        assert_eq!(blobs.len(), 3);
        assert_eq!(
            blobs[0].as_deref(),
            Some(String::from_utf8_lossy(binary_bytes).as_ref())
        );
        assert_eq!(blobs[1], None);
        assert_eq!(blobs[2].as_deref(), Some("hello after binary\n"));

        let cancel = AtomicBool::new(true);
        let err =
            git_read_blobs_batch(&root, &git_env, &revision, &paths, Some(&cancel)).unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("cancel"),
            "expected cancellation error, got: {err}"
        );

        let _ = fs::remove_dir_all(root);
    }

    fn pinned_release_fixture(root: &Path, revision: &str) -> (PathBuf, String) {
        let slot = root.join("data/releases/slot-old");
        make_exec(
            &slot.join("tofu-server"),
            "#!/bin/sh\n# pinned old server\n",
        );
        make_exec(
            &slot.join("tofu-engine"),
            "#!/bin/sh\n# pinned old engine\n",
        );
        make_exec(
            &slot.join("tofu-sql-authority"),
            "#!/bin/sh\n# pinned old sql\n",
        );
        let server_sha = sha256_file(&slot.join("tofu-server")).unwrap();
        fs::write(
            slot.join("manifest.json"),
            format!(r#"{{"sourceRevision":"{revision}","sha256":"{server_sha}"}}"#),
        )
        .unwrap();
        let releases = root.join("data/releases");
        fs::create_dir_all(&releases).unwrap();
        std::os::unix::fs::symlink("slot-old", releases.join("current")).unwrap();
        (slot, server_sha)
    }

    #[test]
    fn prepare_pinned_release_reuses_the_older_slot_when_head_has_moved() {
        let root = repository("pinned-release-older");
        let old_revision = git(&root, &["rev-parse", "HEAD"]);
        let (slot, server_sha) = pinned_release_fixture(&root, &old_revision);
        let new_revision = commit_all(&root, "advance HEAD past the release");
        assert_ne!(new_revision, old_revision);
        let marker = root.join("cargo-invoked");
        make_exec(
            &root.join("tools/cargo"),
            &format!(
                "#!/bin/sh\nprintf invoked > '{}'\nexit 1\n",
                marker.display()
            ),
        );
        let environment = env_with_cargo(&root);
        assert_eq!(
            git_revision(&root, &environment).unwrap().as_deref(),
            Some(new_revision.as_str()),
            "the checkout HEAD must have advanced before pinning"
        );

        let runtime = prepare_pinned_release(&root, &server_sha).unwrap();
        let canonical_slot = fs::canonicalize(&slot).unwrap();
        assert_eq!(runtime.server.binary, canonical_slot.join("tofu-server"));
        assert_eq!(runtime.server.sha256, server_sha);
        assert_eq!(
            runtime.source_revision.as_deref(),
            Some(old_revision.as_str())
        );
        assert_eq!(runtime.engine.binary, canonical_slot.join("tofu-engine"));
        assert_eq!(
            runtime
                .sql_authority
                .as_ref()
                .map(|sql| sql.binary.as_path()),
            Some(canonical_slot.join("tofu-sql-authority").as_path())
        );
        assert!(runtime.source_root.is_none());
        assert!(runtime.verify().is_ok());
        assert!(!marker.exists(), "pinned release must never invoke cargo");
        assert!(!root.join("target/tofu-managed-server").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prepare_pinned_release_fails_closed_on_digest_or_manifest_mismatch() {
        let root = repository("pinned-release-mismatch");
        let revision = git(&root, &["rev-parse", "HEAD"]);
        let (slot, server_sha) = pinned_release_fixture(&root, &revision);
        let marker = root.join("cargo-invoked");
        make_exec(
            &root.join("tools/cargo"),
            &format!(
                "#!/bin/sh\nprintf invoked > '{}'\nexit 1\n",
                marker.display()
            ),
        );

        let wrong = "f".repeat(64);
        let error = prepare_pinned_release(&root, &wrong).unwrap_err();
        assert!(
            error.contains("hashes to") || error.contains(&wrong),
            "{error}"
        );

        // The binary matches expected_sha, but the slot manifest declares another digest.
        fs::write(
            slot.join("manifest.json"),
            format!(r#"{{"sourceRevision":"{revision}","sha256":"{wrong}"}}"#),
        )
        .unwrap();
        let error = prepare_pinned_release(&root, &server_sha).unwrap_err();
        assert!(error.contains("manifest"), "{error}");
        assert!(!marker.exists(), "pinned release must never invoke cargo");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prepare_pinned_release_fails_closed_when_sibling_binaries_are_missing() {
        let root = repository("pinned-release-siblings");
        let revision = git(&root, &["rev-parse", "HEAD"]);
        let (slot, server_sha) = pinned_release_fixture(&root, &revision);

        fs::remove_file(slot.join("tofu-engine")).unwrap();
        let error = prepare_pinned_release(&root, &server_sha).unwrap_err();
        assert!(
            error.contains(ENGINE_BIN) || error.contains("tofu-engine"),
            "{error}"
        );

        make_exec(
            &slot.join("tofu-engine"),
            "#!/bin/sh\n# pinned old engine\n",
        );
        fs::remove_file(slot.join("tofu-sql-authority")).unwrap();
        let error = prepare_pinned_release(&root, &server_sha).unwrap_err();
        assert!(
            error.contains(SQL_AUTHORITY_BIN) || error.contains("tofu-sql-authority"),
            "{error}"
        );
        let _ = fs::remove_dir_all(root);
    }
}
