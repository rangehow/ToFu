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
use crate::child::{self, Spec};
use crate::envpolicy::Env;
use crate::json::{read_object, write_private_atomic, Object, ObjectExt};
use crate::native_engine;
use crate::preparation::{ARTIFACT_PREPARATION_SECONDS, PREFLIGHT_TERMINATION_GRACE};
use crate::resident;
use crate::server_binary::{self, PreparedServer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub const GENERATION_FORMAT: &str = "tofu.runtime-generation/v1";
pub const GENERATION_ENV: &str = "TOFU_RUNTIME_GENERATION";
pub const SOURCE_REVISION_ENV: &str = "TOFU_RUNTIME_SOURCE_REVISION";
pub const ENGINE_SOURCE_ROOT_ENV: &str = native_engine::ENGINE_SOURCE_ROOT_ENV;
pub const SQL_AUTHORITY_ENV: &str = "TOFU_SQL_AUTHORITY_BIN";

const ROOT_MANIFEST: &str = "Cargo.toml";
const GENERATION_FILE: &str = "generation.json";
const SERVER_BIN: &str = "tofu-server";
const ENGINE_BIN: &str = "tofu-engine";
const SQL_AUTHORITY_BIN: &str = "tofu-sql-authority";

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
            // Serve the generation snapshot's own frontend assets so the
            // browser bundle can never skew ahead of (or behind) the
            // server/engine binaries it talks to. Explicit operator env
            // (TOFU_FRONT_STATIC/INDEX in the base environment) still wins
            // for direct launches that bypass generation preparation.
            let static_root = root.join("static");
            if static_root.is_dir() && !env.contains_key("TOFU_FRONT_STATIC") {
                env.insert(
                    "TOFU_FRONT_STATIC".to_owned(),
                    static_root.to_string_lossy().into_owned(),
                );
            }
            let index_file = root.join("index.html");
            if index_file.is_file() && !env.contains_key("TOFU_FRONT_INDEX") {
                env.insert(
                    "TOFU_FRONT_INDEX".to_owned(),
                    index_file.to_string_lossy().into_owned(),
                );
            }
        }
        env
    }

    pub fn verify(&self) -> Result<(), String> {
        self.server.verify()?;
        self.engine.verify()?;
        if let Some(sql) = &self.sql_authority {
            sql.verify()?;
        }
        Ok(())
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
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn same_path(left: &Path, right: &Path) -> bool {
    canonical(left) == canonical(right)
}

fn release_source_revision(project: &Path) -> Option<String> {
    let manifest = read_object(&project.join("data/releases/current/manifest.json"));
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

fn release_matches(project: &Path, canonical_release: &Path, revision: &str) -> bool {
    let manifest = read_object(&project.join("data/releases/current/manifest.json"));
    if manifest.str_of("sourceRevision") != revision
        || manifest.get("sourceDirty").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    let declared = manifest.str_of("sha256");
    declared.is_empty() || sha256_file(canonical_release).ok().as_deref() == Some(declared)
}

fn git_revision(project: &Path, environment: &Env) -> Result<Option<String>, String> {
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
pub fn resolve_cargo_for_build(build_environment: &mut Env) -> String {
    let mut resolved: Option<PathBuf> = None;

    if let Some(path_var) = build_environment.get("PATH").filter(|v| !v.is_empty()) {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("cargo");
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
            let candidate = PathBuf::from(cargo_home).join("bin").join("cargo");
            if server_binary::is_executable_file(&candidate) {
                resolved = Some(candidate);
            }
        }
    }

    if resolved.is_none() {
        if let Some(home) = build_environment
            .get("HOME")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            let candidate = PathBuf::from(home).join(".cargo").join("bin").join("cargo");
            if server_binary::is_executable_file(&candidate) {
                resolved = Some(candidate);
            }
        }
    }

    let Some(cargo_path) = resolved else {
        return "cargo".to_owned();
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

    cargo_path.to_string_lossy().into_owned()
}

fn run_cargo(
    snapshot: &Path,
    environment: &Env,
    target: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let mut build_environment = environment.clone();
    let cargo = resolve_cargo_for_build(&mut build_environment);
    let argv = vec![
        cargo,
        "build".into(),
        "--release".into(),
        "--locked".into(),
        "--offline".into(),
        "--bin".into(),
        SERVER_BIN.into(),
        "--bin".into(),
        ENGINE_BIN.into(),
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
    let mut git_env = environment.clone();
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        git_env.remove(key);
    }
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
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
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
    snapshot: &Path,
) -> Option<BuiltGeneration> {
    let manifest = read_object(manifest_path);
    if manifest.str_of("format") != GENERATION_FORMAT
        || manifest.str_of("sourceRevision") != revision
    {
        return None;
    }
    let binaries = manifest.obj_of("binaries");
    let mut prepared = Vec::new();
    for name in [SERVER_BIN, ENGINE_BIN, SQL_AUTHORITY_BIN] {
        let entry = binaries.obj_of(name);
        let path = PathBuf::from(entry.str_of("path"));
        let sha = entry.str_of("sha256");
        if !server_binary::is_executable_file(&path)
            || sha256_file(&path).ok().as_deref() != Some(sha)
        {
            return None;
        }
        prepared.push(PreparedBinary {
            name,
            binary: path,
            sha256: sha.to_owned(),
        });
    }
    let pairs: Vec<(&str, &str)> = prepared
        .iter()
        .map(|binary| (binary.name, binary.sha256.as_str()))
        .collect();
    let generation = generation_digest(Some(revision), &pairs);
    if generation != manifest.str_of("generation") {
        return None;
    }
    let server = prepared.remove(0);
    let engine = prepared.remove(0);
    let sql = prepared.remove(0);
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
    let snapshot = root.join("source");
    let target = root.join("build");
    let manifest_path = root.join(GENERATION_FILE);
    materialize_revision(project, environment, revision, &root, &snapshot, cancel)?;
    if let Some(cached) = cached_generation(project, &manifest_path, revision, &snapshot) {
        crate::mlog!(
            Info,
            "Reusing Rust runtime generation from {revision} ({})",
            cached.generation
        );
        return Ok(cached);
    }
    crate::mlog!(Info, "Preparing Rust runtime generation from {revision}");
    let mut build_environment = environment.clone();
    build_environment.insert("TOFU_SERVER_SOURCE_REVISION".into(), revision.to_owned());
    run_cargo(&snapshot, &build_environment, &target, cancel)?;
    let release = target.join("release");
    let server = prepared_binary(SERVER_BIN, release.join(SERVER_BIN))?;
    let engine = prepared_binary(ENGINE_BIN, release.join(ENGINE_BIN))?;
    let sql_authority = prepared_binary(SQL_AUTHORITY_BIN, release.join(SQL_AUTHORITY_BIN))?;
    let mut binaries = Object::new();
    binaries.insert(SERVER_BIN.into(), binary_record(&server));
    binaries.insert(ENGINE_BIN.into(), binary_record(&engine));
    binaries.insert(SQL_AUTHORITY_BIN.into(), binary_record(&sql_authority));
    let pairs: Vec<(&str, &str)> = vec![
        (SERVER_BIN, server.sha256.as_str()),
        (ENGINE_BIN, engine.sha256.as_str()),
        (SQL_AUTHORITY_BIN, sql_authority.sha256.as_str()),
    ];
    let generation = generation_digest(Some(revision), &pairs);
    let manifest = json!({
        "format": GENERATION_FORMAT,
        "sourceRevision": revision,
        "generation": generation,
        "binaries": binaries,
    });
    write_private_atomic(&manifest_path, &manifest).map_err(|error| {
        format!(
            "The runtime generation manifest {} could not be written: {error}",
            manifest_path.display()
        )
    })?;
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
    let canonical_release = project.join("data/releases/current/tofu-server");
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
                let bundled_engine = release_dir.join(ENGINE_BIN);
                let bundled_sql = release_dir.join(SQL_AUTHORITY_BIN);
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

#[cfg(test)]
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
        assert_eq!(
            fs::read_to_string(&runtime.engine.binary).unwrap(),
            "tofu-engine committed\n"
        );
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
            "tofu-engine committed\n"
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
    fn apply_pins_generation_frontend_assets_unless_overridden() {
        let root = repository("static-pins");
        fake_cargo(&root);
        let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
        let snapshot = runtime.source_root.clone().expect("generation snapshot");
        fs::create_dir_all(snapshot.join("static")).unwrap();
        fs::write(snapshot.join("index.html"), "<html></html>").unwrap();

        let env = runtime.apply(&Env::new());
        assert_eq!(
            env.get("TOFU_FRONT_STATIC").map(String::as_str),
            Some(snapshot.join("static").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("TOFU_FRONT_INDEX").map(String::as_str),
            Some(snapshot.join("index.html").to_string_lossy().as_ref())
        );

        let mut operator = Env::new();
        operator.insert("TOFU_FRONT_STATIC".into(), "/operator/static".into());
        let env = runtime.apply(&operator);
        assert_eq!(
            env.get("TOFU_FRONT_STATIC").map(String::as_str),
            Some("/operator/static")
        );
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
        let resolved = resolve_cargo_for_build(&mut resolved_env);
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
        let resolved_again = resolve_cargo_for_build(&mut env);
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
        let resolved = resolve_cargo_for_build(&mut resolved_env);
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

        // When no cargo executable exists anywhere, fall back to bare "cargo"
        // without mutating PATH.
        let mut bare_env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            (
                "HOME".into(),
                root.join("missing-home").to_string_lossy().into_owned(),
            ),
        ]);
        assert_eq!(resolve_cargo_for_build(&mut bare_env), "cargo");
        assert_eq!(
            bare_env.get("PATH").unwrap(),
            &empty_bin.to_string_lossy().into_owned()
        );

        let _ = fs::remove_dir_all(root);
    }
}
