//! Native storage engine identity, contract binding, known-good retention,
//! rollback deployment, and source-bound engine preparation.
//!
//! Ports the manager-owned surface of these historical Python owners; the
//! Python tree and its engine-certification writer were retired on 2026-12-05:
//! - `packages/tofu-manager/src` (`source_fingerprint`,
//!   `storage_contract_sha256`, `retention_refusal`, `engine_input_paths`,
//!   `managed_engine_destination`)
//! - `packages/tofu-manager/src` (`retain_known_good`,
//!   `restore_known_good`)
//! - `packages/tofu-xtask/src` (`deploy`)
//! - `packages/tofu-manager/src` (`require_readable`)

use crate::certification::{self, is_sha256, sha256_file};
use crate::child::{self, CaptureError, CaptureSpec, Spec};
use crate::datapaths;
use crate::envpolicy::{self, process_environment, Env};
use crate::flock::FlockLease;
use crate::json::{python_pretty, Object, ObjectExt};
use crate::local_placement::{expanduser, realpath_non_strict};
use crate::timing::now;
use crate::toml_lite;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const ENGINE_SOURCE_ROOT_ENV: &str = "TOFU_ENGINE_SOURCE_ROOT";
pub const STORAGE_CONTRACT_DIGEST_DOMAIN: &[u8] = b"tofu-storage-contract-v1\0";
pub const APPLICATION_STORAGE_CONTRACTS: [&str; 3] = [
    "contracts/storage_v2.json",
    "contracts/native_storage_connection_v2.json",
    "contracts/tofudb_ir_v1.json",
];
pub const ENGINE_GENERATED_SOURCE_ROOT: &str = "packages/tofu-db/src";
/// The unified workspace target; `tofu-db` is built here by `make build-native`.
pub const MANAGED_ENGINE_ROOT: &str = "target";
pub const ENGINE_PREPARATION_TARGET: &str = "target/engine-preparation";
pub const CERTIFICATION_GATE_LOCK: &str = "target/engine-certifications/.gate.lock";
/// Cooperative cancellation poll cadence while waiting on another holder's
/// certification gate lock; matches the supervisor child poll (`child::run`).
const GATE_LOCK_POLL_SECONDS: f64 = 0.05;
pub(crate) const KNOWN_GOOD_ENGINE_DIRECTORY: &str = "native-storage-known-good";

const MAX_ENGINE_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const SMOKE_TIMEOUT_SECS: f64 = 10.0;
pub(crate) const GIT_TIMEOUT_SECS: f64 = 30.0;
const INSTALLED_ARTIFACT_MODE: u32 = 0o555;
const INSTALLED_PIN_MODE: u32 = 0o444;
const ENV_PIN_KEY: &str = "TOFUDB_EXPECTED_SHA256";
const BLOCK_STORE_ROOTS: [&str; 3] = [
    "tofudb-authority",
    "projections/tofudb-search",
    "backups/tofudb/closed",
];
const ARTIFACT_PROVENANCE_FIELDS: [&str; 3] =
    ["evidence", "certification", "storage_contract_sha256"];
const CARGO_ALWAYS_INCLUDE: [&str; 3] = ["Cargo.toml", "Cargo.toml.orig", "Cargo.lock"];

/// `contracts/storage_v2.json`, embedded at compile time for `nativeStoreFeatures`.
const STORAGE_V2_CONTRACT_JSON: &str = include_str!("../../../contracts/storage_v2.json");

// ── Manifest parsing and source/contract identities ────────────────────

#[derive(Clone, Debug)]
struct ManifestSummary {
    package: String,
    publish_false: bool,
    include: Option<Vec<String>>,
    external_inputs: Option<Value>,
    dependencies: Vec<String>,
}

fn collect_dep_paths(section: Option<&Value>, out: &mut Vec<String>) {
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

fn read_manifest_summary(manifest_path: &Path) -> Result<ManifestSummary, String> {
    let text = fs::read_to_string(manifest_path).map_err(|err| {
        format!(
            "Cannot read the storage engine source manifest {}: {err}",
            manifest_path.display()
        )
    })?;
    let manifest = toml_lite::parse(&text).map_err(|err| {
        format!(
            "Cannot read the storage engine source manifest {}: {err}",
            manifest_path.display()
        )
    })?;
    let mut dependencies = Vec::new();
    for key in ["dependencies", "build-dependencies", "dev-dependencies"] {
        collect_dep_paths(manifest.get(key), &mut dependencies);
    }
    if let Some(Value::Object(targets)) = manifest.get("target") {
        let mut target_keys: Vec<&String> = targets.keys().collect();
        target_keys.sort();
        for key in target_keys {
            if let Some(target) = targets[key].as_object() {
                for dep_key in ["dependencies", "build-dependencies", "dev-dependencies"] {
                    collect_dep_paths(target.get(dep_key), &mut dependencies);
                }
            }
        }
    }
    let package_tbl = manifest.get("package").and_then(Value::as_object);
    let package = package_tbl
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let publish_false = package_tbl
        .and_then(|p| p.get("publish"))
        .and_then(Value::as_bool)
        == Some(false);
    let include = if publish_false {
        None
    } else {
        package_tbl
            .and_then(|p| p.get("include"))
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
    };
    let external_inputs = package_tbl
        .and_then(|p| p.get("metadata"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("tofu"))
        .and_then(Value::as_object)
        .and_then(|t| t.get("external-inputs"))
        .cloned();
    Ok(ManifestSummary {
        package,
        publish_false,
        include,
        external_inputs,
        dependencies,
    })
}

fn normalized_relative(parts: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    for segment in parts {
        for piece in segment.split('/') {
            match piece {
                "" | "." => {}
                ".." => {
                    out.pop();
                }
                other => out.push(other.to_owned()),
            }
        }
    }
    if out.is_empty() {
        ".".to_owned()
    } else {
        out.join("/")
    }
}

fn walk_files(dir: &Path, rust_only: bool, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        } else if !rust_only || path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
    subdirs.sort();
    files.sort();
    out.extend(files);
    for sub in subdirs {
        walk_files(&sub, rust_only, out);
    }
}

fn crate_source_paths(crate_root: &Path, manifest: &ManifestSummary) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if !manifest.publish_false {
        if let Some(include) = &manifest.include {
            let mut seen = BTreeSet::new();
            for pattern in include
                .iter()
                .map(String::as_str)
                .chain(CARGO_ALWAYS_INCLUDE)
            {
                let candidate = crate_root.join(pattern.trim_end_matches('/'));
                if seen.insert(candidate.clone()) && candidate.is_file() {
                    paths.push(candidate);
                }
            }
        } else {
            for name in ["Cargo.toml", "Cargo.toml.orig", "Cargo.lock", "build.rs"] {
                let candidate = crate_root.join(name);
                if candidate.is_file() {
                    paths.push(candidate);
                }
            }
            walk_files(&crate_root.join("src"), true, &mut paths);
        }
    } else {
        for name in ["Cargo.toml", "Cargo.toml.orig", "Cargo.lock", "build.rs"] {
            let candidate = crate_root.join(name);
            if candidate.is_file() {
                paths.push(candidate);
            }
        }
        walk_files(&crate_root.join("src"), true, &mut paths);
    }
    walk_files(&crate_root.join(".cargo"), false, &mut paths);
    paths.sort();
    paths
}

fn discover_path_dependencies(
    crate_dir: &Path,
    relative: &str,
    discovered: &mut Vec<(PathBuf, String, ManifestSummary)>,
    seen: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let anchor = fs::canonicalize(crate_dir)
        .map(crate::win32::normalize_path)
        .map_err(|err| format!("Cannot resolve {}: {err}", crate_dir.display()))?;
    if !seen.insert(anchor.clone()) {
        return Ok(());
    }
    let manifest_path = anchor.join("Cargo.toml");
    let manifest = read_manifest_summary(&manifest_path)?;
    if manifest.package.is_empty() {
        return Err(format!(
            "The storage engine source manifest {} names no package.",
            manifest_path.display()
        ));
    }
    let deps = manifest.dependencies.clone();
    discovered.push((anchor.clone(), relative.to_owned(), manifest));
    let container = anchor.parent().ok_or_else(|| {
        "The storage engine path dependency escapes its packages directory.".to_owned()
    })?;
    for segments in deps {
        let joined = anchor.join(&segments);
        let dependency = fs::canonicalize(&joined)
            .map(crate::win32::normalize_path)
            .unwrap_or_else(|_| realpath_non_strict(&joined));
        if !dependency.starts_with(container) {
            return Err(
                "The storage engine path dependency escapes its packages directory.".into(),
            );
        }
        if !dependency.join("Cargo.toml").is_file() {
            return Err(format!(
                "The storage engine path dependency has no manifest at {}.",
                dependency.display()
            ));
        }
        let child = normalized_relative(&[relative.to_owned(), segments]);
        discover_path_dependencies(&dependency, &child, discovered, seen)?;
    }
    Ok(())
}

pub fn external_source_inputs(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let manifest = read_manifest_summary(&root.join("packages/tofu-db/Cargo.toml"))?;
    let values = match manifest.external_inputs {
        None => return Ok(Vec::new()),
        Some(Value::Array(arr)) => arr,
        Some(_) => return Err("External native inputs must be a path list.".into()),
    };
    let root_real = crate::win32::canonical_path(root);
    let mut entries = Vec::new();
    let mut keys = BTreeSet::new();
    for item in values {
        let Some(value) = item.as_str() else {
            return Err("External native input must be a relative path.".into());
        };
        let rel = Path::new(value);
        let all_normal = rel.components().all(|c| matches!(c, Component::Normal(_)));
        let normalized_str = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if value.is_empty()
            || rel.is_absolute()
            || !all_normal
            || normalized_str != value
            || !(value == "VERSION" || value.starts_with("contracts/"))
        {
            return Err("External native input escapes its declared source namespace.".into());
        }
        let path = crate::win32::join_posix_rel(root, value);
        if !path.is_file()
            || fs::canonicalize(&path)
                .map(crate::win32::normalize_path)
                .ok()
                != Some(crate::win32::join_posix_rel(&root_real, value))
        {
            return Err("External native input is missing or uses a symlink.".into());
        }
        if !keys.insert(value.to_owned()) {
            return Err("External native input paths collide.".into());
        }
        entries.push((value.to_owned(), path));
    }
    Ok(entries)
}

#[cfg(unix)]
fn file_change_stamp(meta: &fs::Metadata) -> (u64, i64, i64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

#[cfg(not(unix))]
fn file_change_stamp(
    meta: &fs::Metadata,
) -> (
    u64,
    Option<std::time::SystemTime>,
    Option<std::time::SystemTime>,
) {
    (meta.len(), meta.modified().ok(), meta.created().ok())
}

fn update_source_digest(digest: &mut Sha256, key: &str, path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            format!("Storage source disappeared while fingerprinting {key}.")
        } else {
            format!("Cannot read {key}: {err}")
        }
    })?;
    let before = file
        .metadata()
        .map_err(|err| format!("Cannot stat {key}: {err}"))?;
    let mut remaining = before.len();
    digest.update(key.as_bytes());
    digest.update([0u8]);
    digest.update(remaining.to_le_bytes());

    let mut buffer = vec![0u8; 1024 * 1024];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buffer.len());
        let read = file
            .read(&mut buffer[..to_read])
            .map_err(|err| format!("Cannot read {key}: {err}"))?;
        if read == 0 {
            return Err(format!(
                "Storage source changed while fingerprinting {key}."
            ));
        }
        digest.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0u8; 1];
    let extra_read = file
        .read(&mut extra)
        .map_err(|err| format!("Cannot read {key}: {err}"))?;
    let after = file
        .metadata()
        .map_err(|err| format!("Cannot stat {key}: {err}"))?;
    if extra_read > 0 || file_change_stamp(&before) != file_change_stamp(&after) {
        return Err(format!(
            "Storage source changed while fingerprinting {key}."
        ));
    }
    Ok(())
}

/// Exact port of `native_engine.source_fingerprint`.
pub fn source_fingerprint(root: &Path) -> Result<Option<String>, String> {
    let crate_dir = root.join("packages/tofu-db");
    if !crate_dir.join("Cargo.toml").is_file() {
        return Ok(None);
    }
    let mut discovered = Vec::new();
    let mut seen = BTreeSet::new();
    discover_path_dependencies(&crate_dir, ".", &mut discovered, &mut seen)?;

    let mut entries: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (location, relative, manifest) in discovered {
        let prefix = if relative == "." {
            "tofu-db".to_owned()
        } else {
            relative
        };
        for path in crate_source_paths(&location, &manifest) {
            let rel_in_crate = path
                .strip_prefix(&location)
                .map_err(|err| err.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let key = format!("{prefix}/{rel_in_crate}");
            if entries.insert(key, path).is_some() {
                return Err("The storage engine source identity has colliding paths.".into());
            }
        }
    }
    for (key, path) in external_source_inputs(root)? {
        if entries.insert(format!("@external/{key}"), path).is_some() {
            return Err("The storage engine source identity has colliding paths.".into());
        }
    }
    let mut digest = Sha256::new();
    digest.update(b"tofu-db-source-v2\0");
    for (key, path) in entries {
        update_source_digest(&mut digest, &key, &path)?;
    }
    Ok(Some(hex::encode(digest.finalize())))
}

fn generated_engine_sources(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut files = Vec::new();
    walk_files(&root.join(ENGINE_GENERATED_SOURCE_ROOT), true, &mut files);
    let mut out = BTreeMap::new();
    for path in files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("generated_") || name.ends_with(".generated.rs") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_string_lossy().replace('\\', "/"), path);
            }
        }
    }
    out
}

/// Exact port of `native_engine.storage_contract_sha256`.
pub fn storage_contract_sha256(root: &Path) -> Result<String, String> {
    let mut entries: BTreeMap<String, PathBuf> = BTreeMap::new();
    for relative in APPLICATION_STORAGE_CONTRACTS {
        entries.insert(relative.to_owned(), root.join(relative));
    }
    for (key, path) in external_source_inputs(root)? {
        if key.starts_with("contracts/") {
            entries.insert(key, path);
        }
    }
    for (key, path) in generated_engine_sources(root) {
        entries.insert(key, path);
    }
    let mut digest = Sha256::new();
    digest.update(STORAGE_CONTRACT_DIGEST_DOMAIN);
    for (key, path) in entries {
        if !path.is_file() {
            return Err(format!(
                "The storage contract {key} is missing from {}.",
                root.display()
            ));
        }
        update_source_digest(&mut digest, &key, &path)?;
    }
    Ok(hex::encode(digest.finalize()))
}

/// `native_engine.engine_input_paths`.
pub fn engine_input_paths(root: &Path) -> Result<Vec<String>, String> {
    let root_real = crate::win32::canonical_path(root);
    let mut discovered = Vec::new();
    let mut seen = BTreeSet::new();
    discover_path_dependencies(
        &root.join("packages/tofu-db"),
        ".",
        &mut discovered,
        &mut seen,
    )?;
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for (location, _, _) in discovered {
        if let Ok(rel) = location.strip_prefix(&root_real) {
            paths.insert(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    for (key, _) in external_source_inputs(root)? {
        paths.insert(key);
    }
    for contract in APPLICATION_STORAGE_CONTRACTS {
        paths.insert(contract.to_owned());
    }
    Ok(paths.into_iter().collect())
}

fn deployment_receipt(binary: &Path) -> Object {
    let Some(parent) = binary.parent() else {
        return Object::new();
    };
    let Ok(text) = fs::read_to_string(parent.join("build.json")) else {
        return Object::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => map,
        _ => Object::new(),
    }
}

// The resident runs an immutable copy. Receipts, pins and rollback still
// belong to the original destination. Older records only have `binary`.
fn deployment_binary(plan: &Value) -> &str {
    plan.get("deploymentBinary")
        .or_else(|| plan.get("binary"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Exact port of `native_engine.retention_refusal`.
pub fn retention_refusal(root: &Path, plan: &Value) -> String {
    retention_refusal_for_source(root, root, plan)
}

pub(crate) fn retention_refusal_for_source(
    project: &Path,
    source_root: &Path,
    plan: &Value,
) -> String {
    let binary_sha256 = plan
        .get("binarySha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project = crate::win32::canonical_path(project);
    let source_root = crate::win32::canonical_path(source_root);
    if !source_root
        .join("packages")
        .join("tofu-db")
        .join("Cargo.toml")
        .is_file()
    {
        if source_root == project {
            return String::new();
        }
        return format!(
            "the selected storage source {} has no TofuDB manifest",
            source_root.display()
        );
    }
    if !is_sha256(binary_sha256) {
        return "the retained storage host has no valid engine SHA-256".into();
    }
    let contract = match storage_contract_sha256(&source_root) {
        Ok(c) => c,
        Err(exc) => {
            return format!("the storage contract of this source could not be read: {exc}");
        }
    };
    storage_contract_refusal(
        &project,
        Path::new(deployment_binary(plan)),
        binary_sha256,
        &contract,
    )
}

fn deployment_contract_binding(
    project: &Path,
    binary_path: &Path,
    binary_sha256: &str,
) -> Option<String> {
    binary_path.file_name()?;
    let resolved_binary = realpath_non_strict(binary_path);
    if !resolved_binary.starts_with(managed_engine_root(project)) {
        return None;
    }
    let receipt = deployment_receipt(&resolved_binary);
    let contract = receipt.str_of("storage_contract_sha256");
    (receipt.str_of("binary_sha256") == binary_sha256 && is_sha256(contract))
        .then(|| contract.to_owned())
}

fn storage_contract_refusal(
    project: &Path,
    binary_path: &Path,
    binary_sha256: &str,
    contract: &str,
) -> String {
    let bound = deployment_contract_binding(project, binary_path, binary_sha256).or_else(|| {
        certification::record_for_binary(project, binary_sha256, contract)
            .map(|_| contract.to_owned())
    });
    let short_bin: String = binary_sha256.chars().take(12).collect();
    let short_contract: String = contract.chars().take(12).collect();
    match bound {
        None => format!(
            "the retained storage host runs engine {short_bin}, whose storage contract is not recorded; this source needs storage contract {short_contract}"
        ),
        Some(b) if b != contract => {
            let short_bound: String = b.chars().take(12).collect();
            format!(
                "the retained storage host runs engine {short_bin} with storage contract {short_bound}; this source needs storage contract {short_contract}"
            )
        }
        Some(_) => String::new(),
    }
}

// ── Known-good retention and rollback deployment ───────────────────────

fn copy2(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::metadata(src)?;
    fs::copy(src, dst)?;
    let _ = fs::set_permissions(dst, meta.permissions());
    if let (Ok(modified), Ok(file)) = (meta.modified(), File::options().write(true).open(dst)) {
        let _ = file.set_modified(modified);
    }
    Ok(())
}

/// Keep a verified copy of the engine that reached readiness with its proven contract.
pub fn retain_known_good(project: &Path, storage_record: &Object) -> Result<Object, String> {
    if storage_record.str_of("state") != "ready" {
        return Ok(Object::new());
    }
    let Some(plan_val) = storage_record.get("plan").filter(|v| v.is_object()) else {
        return Ok(Object::new());
    };
    let digest = plan_val
        .get("binarySha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let binary_str = plan_val.get("binary").and_then(Value::as_str).unwrap_or("");
    if !is_sha256(digest) || binary_str.is_empty() {
        return Ok(Object::new());
    }
    let project = crate::win32::canonical_path(project);
    let deployment = deployment_binary(plan_val);
    // The deployed digest has already been admitted. Bind its rollback copy
    // to the same contract even if the working checkout has since changed.
    let contract = match deployment_contract_binding(&project, Path::new(deployment), digest) {
        Some(contract) => contract,
        None => {
            let contract = storage_contract_sha256(&project)?;
            if certification::record_for_binary(&project, digest, &contract).is_none() {
                return Ok(Object::new());
            }
            contract
        }
    };
    let binary = Path::new(binary_str);
    let binary_name = binary
        .file_name()
        .ok_or_else(|| format!("invalid engine binary path: {binary_str}"))?;
    let root = project.join("data").join(KNOWN_GOOD_ENGINE_DIRECTORY);
    let target = root.join(digest);
    let copy = target.join(binary_name);
    if !copy.is_file() || sha256_file(&copy).ok().as_deref() != Some(digest) {
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let staging = root.join(format!(
            ".staging-{}-{}",
            std::process::id(),
            (now() * 1e6) as u64
        ));
        fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
        let outcome = (|| -> Result<(), String> {
            let staged_bin = staging.join(binary_name);
            copy2(binary, &staged_bin).map_err(|e| e.to_string())?;
            let copied_sha = sha256_file(&staged_bin).map_err(|e| e.to_string())?;
            if copied_sha != digest {
                return Err(format!(
                    "{} changed while it was copied; not retained",
                    binary.display()
                ));
            }
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            fs::rename(&staged_bin, &copy).map_err(|e| e.to_string())
        })();
        let _ = fs::remove_dir_all(&staging);
        outcome?;
    }
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path != target {
                if path.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    let mut out = Object::new();
    out.insert("binarySha256".into(), json!(digest));
    out.insert("binary".into(), json!(deployment));
    out.insert("copy".into(), json!(copy.to_string_lossy()));
    out.insert("storageContractSha256".into(), json!(contract));
    Ok(out)
}

fn utc_iso8601(epoch: f64, with_micros: bool) -> String {
    let seconds = epoch.floor() as i64;
    let micros = (((epoch - epoch.floor()) * 1_000_000.0).floor() as u32).min(999_999);
    let Some(civil) = crate::timing::utc_civil(seconds) else {
        return "1970-01-01T00:00:00+00:00".to_owned();
    };
    if with_micros {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00",
            civil.year, civil.month, civil.day, civil.hour, civil.minute, civil.second, micros
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
            civil.year, civil.month, civil.day, civil.hour, civil.minute, civil.second,
        )
    }
}

fn fsync_dir(directory: &Path) {
    #[cfg(unix)]
    if let Ok(file) = File::open(directory) {
        let _ = file.sync_all();
    }
    #[cfg(not(unix))]
    let _ = directory;
}

fn atomic_write_bytes(path: &Path, content: &[u8], _mode: Option<u32>) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = parent.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        (now() * 1e6) as u64
    ));
    let res = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        if let Some(m) = _mode {
            fs::set_permissions(&temporary, fs::Permissions::from_mode(m))?;
        }
        fs::rename(&temporary, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    res.map_err(|e| e.to_string())?;
    fsync_dir(parent);
    Ok(())
}

fn atomic_install_engine(
    source: &Path,
    dest: &Path,
    expected_sha256: &str,
    today: &str,
) -> Result<(), String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = parent.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        (now() * 1e6) as u64
    ));
    let res = (|| -> std::io::Result<()> {
        let mut reader = File::open(source)?.take(MAX_ENGINE_BYTES + 1);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut writer = options.open(&temporary)?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut sha256 = Sha256::new();
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            sha256.update(&buf[..n]);
        }
        let copied_sha256 = hex::encode(sha256.finalize());
        if reader.limit() == 0 || copied_sha256 != expected_sha256 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Storage engine {} changed before publication \
                     (expected {expected_sha256}, copied {copied_sha256}).",
                    source.display()
                ),
            ));
        }
        writer.flush()?;
        writer.sync_all()?;
        drop(writer);
        #[cfg(unix)]
        fs::set_permissions(
            &temporary,
            fs::Permissions::from_mode(INSTALLED_ARTIFACT_MODE),
        )?;
        if dest.exists() {
            copy2(dest, &backup_path(dest, today))?;
        }
        fs::rename(&temporary, dest)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    res.map_err(|e| e.to_string())?;
    fsync_dir(parent);
    Ok(())
}

fn backup_path(dest: &Path, today: &str) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut candidate = dest.with_file_name(format!("{name}.bak-{today}"));
    let mut counter = 2u32;
    while candidate.exists() {
        candidate = dest.with_file_name(format!("{name}.bak-{today}-{counter}"));
        counter += 1;
    }
    candidate
}

fn read_previous_pin(dest: &Path) -> Option<String> {
    let name = dest.file_name()?.to_string_lossy();
    let sidecar = dest.with_file_name(format!("{name}.sha256"));
    if let Ok(text) = fs::read_to_string(&sidecar) {
        if let Some(first) = text.split_whitespace().next() {
            if first.len() == 64 {
                return Some(first.to_ascii_lowercase());
            }
        }
    }
    let receipt = deployment_receipt(dest);
    let prev = receipt.str_of("binary_sha256");
    (prev.len() == 64).then(|| prev.to_ascii_lowercase())
}

fn run_git(root: &Path, args: &[&str], failure_subject: &str) -> Result<String, String> {
    let mut argv = vec![
        "git".to_owned(),
        "-C".to_owned(),
        root.to_string_lossy().into_owned(),
    ];
    argv.extend(args.iter().map(|a| (*a).to_owned()));
    let env = process_environment();
    child::run(Spec {
        argv,
        cwd: root,
        environment: &env,
        timeout: GIT_TIMEOUT_SECS,
        progress: None,
        termination_grace: 5.0,
        failure_subject,
        stdin: None,
        cancel: None,
    })
    .map(|out| out.stdout)
}

fn source_head(root: &Path) -> Option<String> {
    let head = run_git(root, &["rev-parse", "HEAD"], "git rev-parse")
        .ok()?
        .trim()
        .to_owned();
    if head.is_empty() {
        return None;
    }
    let dirty = run_git(
        root,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--",
            "packages/tofu-db",
        ],
        "git status",
    )
    .ok()
    .unwrap_or_default();
    if dirty.trim().is_empty() {
        Some(head)
    } else {
        Some(format!("{head}-dirty"))
    }
}

/// Smoke-check a candidate engine binary with a no-arg run (any exit code is
/// accepted as long as stdout or stderr identifies it as `tofu-db` within 10s
/// without exceeding `child::MAX_LOG_BYTES`).
fn smoke_check_candidate(candidate: &Path) -> Result<(), String> {
    let output = child::run_captured(CaptureSpec {
        program: candidate.as_os_str(),
        args: Vec::new(),
        cwd: None,
        env_clear: false,
        envs: Vec::new(),
        timeout: SMOKE_TIMEOUT_SECS,
        stdin: None,
        cancel: None,
    })
    .map_err(|err| match err {
        CaptureError::Spawn(io_err) | CaptureError::Wait(io_err) => {
            format!("candidate cannot execute: {io_err}")
        }
        CaptureError::TimedOut { .. } => {
            format!("candidate did not terminate within {SMOKE_TIMEOUT_SECS}s on a no-arg run")
        }
        CaptureError::Setup(_) | CaptureError::OutputLimitExceeded | CaptureError::Cancelled => {
            format!("candidate smoke run {err}")
        }
    })?;
    let identified = [&output.stdout, &output.stderr]
        .into_iter()
        .any(|stream| stream.windows(b"tofu-db".len()).any(|w| w == b"tofu-db"));
    if !identified {
        let code = output.status.code().unwrap_or(-1);
        return Err(format!(
            "candidate smoke run printed nothing identifying it as tofu-db (exit={code}); refusing to deploy an unidentified engine"
        ));
    }
    Ok(())
}

fn declared_store_features() -> (String, BTreeMap<String, String>) {
    let Ok(doc) = serde_json::from_str::<Value>(STORAGE_V2_CONTRACT_JSON) else {
        return ("store_features".into(), BTreeMap::new());
    };
    let Some(section) = doc.get("nativeStoreFeatures").and_then(Value::as_object) else {
        return ("store_features".into(), BTreeMap::new());
    };
    let key = section
        .get("buildInfoKey")
        .and_then(Value::as_str)
        .unwrap_or("store_features")
        .to_owned();
    let mut markers = BTreeMap::new();
    if let Some(map) = section.get("markers").and_then(Value::as_object) {
        for (feature, marker) in map {
            if let Some(m) = marker.as_str() {
                markers.insert(feature.clone(), m.to_owned());
            }
        }
    }
    (key, markers)
}

fn build_identity_json(binary: &Path) -> Result<Object, String> {
    let env = process_environment();
    let output = child::run(Spec {
        argv: vec![binary.to_string_lossy().into_owned(), "--build-info".into()],
        cwd: binary
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("/")),
        environment: &env,
        timeout: SMOKE_TIMEOUT_SECS,
        progress: None,
        termination_grace: 5.0,
        failure_subject: "Storage engine preparation",
        stdin: None,
        cancel: None,
    })?;
    let Value::Object(info) = serde_json::from_str::<Value>(&output.stdout).map_err(|_| {
        "Storage engine has no verifiable source identity; an engine update is required.".to_owned()
    })?
    else {
        return Err(
            "Storage engine has no verifiable source identity; an engine update is required."
                .into(),
        );
    };
    if info.str_of("format") != "tofu-db-build.v1" || !is_sha256(info.str_of("source_sha256")) {
        return Err(
            "Storage engine has no verifiable source identity; an engine update is required."
                .into(),
        );
    }
    Ok(info)
}

fn append_audit_event(project: &Path, event: &str, details: Value) {
    let log_dir = project.join("logs");
    let audit_path = log_dir.join("audit.log");
    let attempt = (|| -> Result<(), String> {
        fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
        let mut map = details.as_object().cloned().unwrap_or_default();
        let ts = utc_iso8601(now(), true).replace("+00:00", "Z");
        map.insert("timestamp".into(), json!(ts));
        map.insert("event".into(), json!(event));
        let mut line = serde_json::to_string(&Value::Object(map)).map_err(|e| e.to_string())?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&audit_path)
            .map_err(|e| e.to_string())?;
        file.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        file.flush().map_err(|e| e.to_string())
    })();
    if let Err(error) = attempt {
        crate::mlog!(
            Warning,
            "audit log append failed path={} event={event}: {error}",
            audit_path.display()
        );
    }
}

/// Check feature markers on the selected authority and report if a probe ran.
pub(crate) fn store_features_require_readable(
    project: &Path,
    data_dir: &Path,
    binary: &Path,
    door: &str,
) -> Result<bool, String> {
    let (build_info_key, declared) = declared_store_features();
    if declared.is_empty() {
        return Ok(false);
    }
    let mut used: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (feature, marker) in &declared {
        for store in BLOCK_STORE_ROOTS {
            let path = crate::win32::join_posix_rel(data_dir, store).join(marker);
            if fs::symlink_metadata(&path).is_ok() {
                used.entry(feature.clone())
                    .or_default()
                    .push(path.to_string_lossy().into_owned());
            }
        }
    }
    if used.is_empty() {
        return Ok(false);
    }
    let info = build_identity_json(binary)?;
    let listed: BTreeSet<String> = match info.get(&build_info_key) {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(items)) => {
            let mut set = BTreeSet::new();
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!(
                        "Storage engine {} reports a malformed store feature list.",
                        binary.display()
                    ));
                };
                set.insert(s.to_owned());
            }
            set
        }
        Some(_) => {
            return Err(format!(
                "Storage engine {} reports a malformed store feature list.",
                binary.display()
            ));
        }
    };
    let missing: Vec<String> = used
        .keys()
        .filter(|feature| !listed.contains(*feature))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(true);
    }
    let markers: Vec<String> = missing
        .iter()
        .flat_map(|f| used[f].iter().cloned())
        .collect();
    let source = info.str_of("source_sha256");
    let short_source: String = source.chars().take(12).collect();
    let consequence = match door {
        "engine publication" => "nothing was published",
        "restart preparation" => "the restart was not started and the running server is unchanged",
        "storage start" => "storage was not started on it",
        _ => "nothing was changed",
    };
    let pronoun = if missing.len() == 1 { "it" } else { "them" };
    let message = format!(
        "Storage engine {} (source {short_source}) cannot read this store, so the {door} refused it: the store uses {} ({}), and the engine's --build-info does not list {pronoun}. That engine would read those blocks as missing data. Use an engine that lists every store feature in use (R3 with e26491c665 or later) and never roll the storage engine back below it; {consequence}.",
        binary.display(),
        missing.join(", "),
        markers.join("; "),
    );
    append_audit_event(
        project,
        "storage_engine.store_features_refused",
        json!({
            "door": door,
            "binary": binary.to_string_lossy(),
            "source_sha256": source,
            "missing": missing,
            "markers": markers,
            "data_dir": data_dir.to_string_lossy(),
        }),
    );
    Err(message)
}

/// Both current and older TofuDB plans record where the worker opens the store.
pub(crate) fn storage_plan_data_root(project: &Path, plan: &Value) -> Option<PathBuf> {
    if let Some(path) = plan["dataRoot"].as_str().filter(|path| !path.is_empty()) {
        return Some(project.join(path));
    }
    let authority = Path::new(plan["dataDirectory"].as_str()?);
    if authority.file_name()? != "tofudb-authority" {
        return None;
    }
    authority.parent().map(|path| project.join(path))
}

/// Publish only the engine bytes approved by preparation or rollback.
fn deploy_engine(
    project: &Path,
    data_dir: &Path,
    copy: &Path,
    dest_input: &Path,
    digest: &str,
    contract: &str,
    note: &str,
) -> Result<(), String> {
    let candidate = realpath_non_strict(&expanduser(&copy.to_string_lossy()));
    let candidate_name = candidate
        .file_name()
        .ok_or_else(|| format!("invalid candidate path: {}", candidate.display()))?;
    let dest_expanded = expanduser(&dest_input.to_string_lossy());
    let dest_raw = if dest_expanded.is_dir() || dest_input.to_string_lossy().ends_with('/') {
        dest_expanded.join(candidate_name)
    } else {
        dest_expanded
    };
    let dest = realpath_non_strict(&dest_raw);

    store_features_require_readable(project, data_dir, &candidate, "engine publication")?;

    if !candidate.is_file() {
        return Err(format!("candidate {} is not a file", candidate.display()));
    }
    #[cfg(unix)]
    {
        let cand_c = CString::new(candidate.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: valid NUL-terminated path.
        if unsafe { libc::access(cand_c.as_ptr(), libc::X_OK) } != 0 {
            return Err(format!(
                "candidate {} is not executable",
                candidate.display()
            ));
        }
    }
    let size = fs::metadata(&candidate).map_err(|e| e.to_string())?.len();
    if size > MAX_ENGINE_BYTES {
        return Err(format!(
            "candidate {} exceeds the {MAX_ENGINE_BYTES}-byte pin verification budget",
            candidate.display()
        ));
    }
    let candidate_snapshot = EngineSnapshot::capture(&candidate)?;
    if candidate_snapshot.digest != digest {
        return Err(format!(
            "Storage engine {} changed before publication (expected {digest}, observed {}).",
            candidate.display(),
            candidate_snapshot.digest
        ));
    }
    smoke_check_candidate(&candidate)?;
    candidate_snapshot.ensure_unchanged(&candidate, "before publication")?;
    let previous = read_previous_pin(&dest);
    let now_iso = utc_iso8601(now(), true);
    let today: String = now_iso[..10].replace('-', "");
    let env_file = project.join(".env");

    let dest_parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dest_parent).map_err(|e| e.to_string())?;

    if candidate == dest {
        if sha256_file(&candidate).map_err(|e| e.to_string())? != digest {
            return Err(format!(
                "Storage engine {} changed before publication (expected {digest}).",
                candidate.display()
            ));
        }
    } else {
        atomic_install_engine(&candidate, &dest, digest, &today)?;
    }

    let dest_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sidecar = dest.with_file_name(format!("{dest_name}.sha256"));
    atomic_write_bytes(
        &sidecar,
        format!("{digest}  {dest_name}\n").as_bytes(),
        Some(INSTALLED_PIN_MODE),
    )?;

    // Update build.json.
    let record_path = dest_parent.join("build.json");
    let mut fields = deployment_receipt(&dest);
    if fields.str_of("binary_sha256") != digest {
        for key in ARTIFACT_PROVENANCE_FIELDS {
            fields.remove(key);
        }
    }
    fields
        .entry("created_utc".to_owned())
        .or_insert_with(|| json!(now_iso));
    fields.insert("binary_sha256".into(), json!(digest));
    if let Some(prev) = &previous {
        if prev != digest || !fields.contains_key("previous_binary_sha256") {
            fields.insert("previous_binary_sha256".into(), json!(prev));
        }
    } else if !fields.contains_key("previous_binary_sha256") {
        fields.insert("previous_binary_sha256".into(), Value::Null);
    }
    fields.insert("deployment_utc".into(), json!(now_iso));
    if let Some(head) = source_head(project) {
        fields.insert("deployment_checkout_head".into(), json!(head));
    }
    fields.remove("source_head");
    fields.remove("source_sha256");
    if let Ok(source_sha) = certification::build_source_identity(&dest) {
        fields.insert("source_sha256".into(), json!(source_sha));
    }
    fields.remove("library_sha256");
    if !note.is_empty() {
        fields.insert("certification".into(), json!(note));
    }
    if !contract.is_empty() {
        fields.insert("storage_contract_sha256".into(), json!(contract));
    }
    let mut rendered = python_pretty(&Value::Object(fields));
    rendered.push('\n');
    atomic_write_bytes(&record_path, rendered.as_bytes(), None)?;

    // Sync TOFUDB_EXPECTED_SHA256 in project .env if already declared.
    let mut env_synced = false;
    if let Ok(values) = envpolicy::read_dotenv(&env_file) {
        if values.contains_key(ENV_PIN_KEY) {
            let mut updates = Env::new();
            updates.insert(ENV_PIN_KEY.to_owned(), digest.to_owned());
            envpolicy::update_dotenv_file(&env_file, &updates, &[])?;
            env_synced = true;
        }
    }

    // Postcondition verification.
    let installed_sha = sha256_file(&dest).map_err(|e| e.to_string())?;
    if installed_sha != digest {
        return Err(format!(
            "postcondition failed: installed {} does not match {digest}",
            dest.display()
        ));
    }
    let sidecar_text = fs::read_to_string(&sidecar).map_err(|e| e.to_string())?;
    if sidecar_text.split_whitespace().next() != Some(digest) {
        return Err(format!(
            "postcondition failed: sidecar {} does not pin {digest}",
            sidecar.display()
        ));
    }
    if env_synced {
        let declared = envpolicy::read_dotenv(&env_file)
            .ok()
            .and_then(|v| v.get(ENV_PIN_KEY).cloned());
        if declared.as_deref() != Some(digest) {
            return Err(format!(
                "postcondition failed: {} declares {}, expected {digest}",
                env_file.display(),
                declared.as_deref().unwrap_or("None")
            ));
        }
    }
    Ok(())
}

/// Exact port of `NativeStorageService.restore_known_good`.
pub fn restore_known_good(
    project: &Path,
    storage_record: &Object,
    known_good: &Object,
    fallback_data_dir: &Path,
) -> Result<String, String> {
    let current = storage_record.obj_of("plan");
    if !matches!(current.str_of("backend"), "" | "tofudb") {
        return Ok(String::new());
    }
    let digest = known_good.str_of("binarySha256");
    let current_sha = current.str_of("binarySha256");
    if digest.is_empty() || current_sha.is_empty() || current_sha == digest {
        return Ok(String::new());
    }
    let copy = Path::new(known_good.str_of("copy"));
    if !copy.is_file() || sha256_file(copy).ok().as_deref() != Some(digest) {
        return Err(format!(
            "the known-good engine copy {} is missing or altered",
            copy.display()
        ));
    }
    let contract = storage_contract_sha256(project)?;
    let known_contract = known_good.str_of("storageContractSha256");
    if known_contract != contract {
        let short_digest: String = digest.chars().take(12).collect();
        let short_known: String = known_contract.chars().take(12).collect();
        let short_contract: String = contract.chars().take(12).collect();
        return Err(format!(
            "the known-good engine {short_digest} serves storage contract {short_known}; this source needs {short_contract}"
        ));
    }
    let dest_str = storage_record
        .get("plan")
        .map(deployment_binary)
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| known_good.str_of("binary"));
    let failed = current_sha;
    let short_failed: String = failed.chars().take(12).collect();
    let short_digest: String = digest.chars().take(12).collect();
    let note = format!("automatic rollback from {short_failed}, whose first start never served");
    let data_dir = storage_record
        .get("plan")
        .and_then(|plan| storage_plan_data_root(project, plan));
    deploy_engine(
        project,
        data_dir.as_deref().unwrap_or(fallback_data_dir),
        copy,
        Path::new(dest_str),
        digest,
        &contract,
        &note,
    )?;
    Ok(format!(
        "storage engine rolled back from {short_failed} to the last known-good {short_digest}"
    ))
}

// ── Source-bound engine preparation ────────────────────────────────────

pub fn managed_engine_root(root: &Path) -> PathBuf {
    root.join(MANAGED_ENGINE_ROOT)
}

/// The source snapshot selected for storage admission, or the deployment checkout.
pub fn engine_source_root(project: &Path, environment: &Env) -> PathBuf {
    let path = environment
        .get(ENGINE_SOURCE_ROOT_ENV)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .unwrap_or(project);
    crate::win32::canonical_path(path)
}

/// Physical state of the selected authority before TofuDB opens it.
pub enum TofuDbAuthorityState {
    Missing,
    Empty,
    Initialized,
}

/// Inspect the existing authority without opening it or interpreting CONTROL.
/// Stores created before the format watermark still have a CONTROL file.
pub fn inspect_tofudb_authority(authority: &Path) -> Result<TofuDbAuthorityState, String> {
    match fs::symlink_metadata(authority) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "native storage authority must be a directory: {}",
                authority.display()
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TofuDbAuthorityState::Missing)
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect native storage authority {}: {error}",
                authority.display()
            ))
        }
    }
    let control = authority.join("CONTROL");
    match fs::metadata(&control) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {
            Ok(TofuDbAuthorityState::Initialized)
        }
        Ok(_) => Err(format!(
            "native storage CONTROL must be a nonempty regular file: {}",
            control.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let entry = fs::read_dir(authority)
                .and_then(|mut entries| entries.next().transpose())
                .map_err(|error| {
                    format!(
                        "cannot inspect native storage authority {}: {error}",
                        authority.display()
                    )
                })?;
            if entry.is_none() {
                Ok(TofuDbAuthorityState::Empty)
            } else {
                Err(format!(
                    "native storage CONTROL file is missing: {}",
                    control.display()
                ))
            }
        }
        Err(error) => Err(format!(
            "cannot inspect native storage CONTROL {}: {error}",
            control.display()
        )),
    }
}

/// Resolve an explicit relative override against its deployment checkout.
pub fn managed_engine_destination(root: &Path, environment: &Env) -> PathBuf {
    let raw = environment
        .get("TOFUDB_BIN")
        .filter(|v| !v.is_empty())
        .map(String::as_str);
    let path = match raw {
        Some(custom) => root.join(expanduser(custom)),
        None => {
            let bin = crate::win32::exe_name("tofu-db");
            let slotted = root.join("current").join("bin").join(&bin);
            let flat_bin = root.join("bin").join(&bin);
            if slotted.is_file() {
                slotted
            } else if flat_bin.is_file() {
                flat_bin
            } else {
                root.join("target").join("release").join(&bin)
            }
        }
    };
    realpath_non_strict(&path)
}

/// Acquire the certification gate lock, waiting while another holder owns it.
///
/// Waiting uses non-blocking lock attempts so a cancellation request is
/// observed without a signal interrupting a blocked syscall: Unix polls
/// `flock(LOCK_EX | LOCK_NB)`, Windows polls `LockFileEx` with
/// `LOCKFILE_FAIL_IMMEDIATELY`. Contention without cancellation keeps waiting
/// because the kernel releases the lock when its holder exits.
fn acquire_gate_lock(root: &Path, cancel: Option<&AtomicBool>) -> Result<FlockLease, String> {
    let lock_path = root.join(CERTIFICATION_GATE_LOCK);
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| e.to_string())?;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(
                "Storage engine preparation was cancelled while waiting for the engine certification gate lock."
                    .into(),
            );
        }
        #[cfg(unix)]
        {
            // SAFETY: file descriptor is open.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(FlockLease::from_owned(OwnedFd::from(file)));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK)
                && err.raw_os_error() != Some(libc::EAGAIN)
            {
                return Err(err.to_string());
            }
        }
        #[cfg(windows)]
        {
            match crate::win32::lock_file(&file, true, true) {
                Ok(()) => return Ok(FlockLease::from_file(file)),
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.raw_os_error() == Some(33) => {}
                Err(err) => return Err(err.to_string()),
            }
        }
        crate::timing::sleep(GATE_LOCK_POLL_SECONDS);
    }
}

fn uncertified_engine_override(
    environment: &Env,
    source: &str,
    explicit: Option<&Value>,
) -> Result<Option<Value>, String> {
    if let Some(explicit) = explicit {
        return certification::parse_engine_override(explicit).map(Some);
    }
    let disabled = environment
        .get("TOFUDB_ENGINE_CERTIFICATION")
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "off" | "0" | "false" | "disabled" | "none"));
    if !disabled {
        return Ok(None);
    }
    let decision = Sha256::digest(format!("tofu-owner-engine-rebuild:{source}").as_bytes());
    let decision_id: String = hex::encode(&decision[..16]);
    Ok(Some(json!({
        "decisionId": decision_id,
        "operator": "owner-policy",
        "reason": "engine certification disabled; rebuild changed engine source",
    })))
}

/// Measure the selected engine and verify the configured or installed pin.
pub fn pinned_engine_digest(binary: &Path, environment: &Env) -> Result<String, String> {
    let digest = sha256_file(binary).map_err(|error| error.to_string())?;
    verify_engine_pin(binary, environment, &digest)?;
    Ok(digest)
}

pub(crate) fn verify_engine_pin(
    binary: &Path,
    environment: &Env,
    digest: &str,
) -> Result<(), String> {
    let pin = environment
        .get(ENV_PIN_KEY)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .or_else(|| read_previous_pin(binary));
    if pin.as_ref().is_some_and(|pin| pin != digest) {
        return Err(format!(
            "Storage engine {} does not match its SHA-256 pin.",
            binary.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn open_engine_snapshot(binary: &Path) -> Result<(File, (u64, u64), String), String> {
    use std::os::unix::fs::MetadataExt;

    let file = File::open(binary).map_err(|error| error.to_string())?;
    let meta = file.metadata().map_err(|error| error.to_string())?;
    let digest = certification::sha256_descriptor(&file).map_err(|error| error.to_string())?;
    Ok((file, (meta.dev(), meta.ino()), digest))
}

/// A verified image pinned by an open descriptor plus its device/inode and
/// content digest. Holding the descriptor open prevents the filesystem from
/// recycling the inode, and re-checking the path against this identity before
/// every use (and after any probe that executed it) detects replacement.
#[derive(Debug)]
struct EngineSnapshot {
    #[cfg(unix)]
    file: File,
    #[cfg(unix)]
    id: (u64, u64),
    digest: String,
}

impl EngineSnapshot {
    fn capture(binary: &Path) -> Result<Self, String> {
        #[cfg(unix)]
        {
            let (file, id, digest) = open_engine_snapshot(binary)?;
            Ok(Self { file, id, digest })
        }
        #[cfg(not(unix))]
        {
            let digest = sha256_file(binary).map_err(|error| error.to_string())?;
            Ok(Self { digest })
        }
    }

    /// Re-verify that `binary` still names this exact image: same device and
    /// inode for both the path and the pinned descriptor, same size and mtime,
    /// and the same bytes when hashed from the pinned descriptor.
    fn ensure_unchanged(&self, binary: &Path, context: &str) -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path_meta = fs::metadata(binary).map_err(|error| {
                format!(
                    "Storage engine {} changed {context}: {error}",
                    binary.display()
                )
            })?;
            let pinned_meta = self.file.metadata().map_err(|error| {
                format!(
                    "Storage engine {} changed {context}: {error}",
                    binary.display()
                )
            })?;
            let path_id = (path_meta.dev(), path_meta.ino());
            let pinned_id = (pinned_meta.dev(), pinned_meta.ino());
            let path_shape = (path_meta.len(), path_meta.mtime(), path_meta.mtime_nsec());
            let pinned_shape = (
                pinned_meta.len(),
                pinned_meta.mtime(),
                pinned_meta.mtime_nsec(),
            );
            let pinned_digest = certification::sha256_descriptor(&self.file).map_err(|error| {
                format!(
                    "Storage engine {} changed {context}: {error}",
                    binary.display()
                )
            })?;
            if path_id != self.id
                || pinned_id != self.id
                || path_shape != pinned_shape
                || pinned_digest != self.digest
            {
                return Err(format!(
                    "Storage engine {} changed {context} (verified inode {}:{}, observed inode {}:{}); refusing to reuse it.",
                    binary.display(),
                    self.id.0,
                    self.id.1,
                    path_id.0,
                    path_id.1
                ));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let digest = sha256_file(binary).map_err(|error| {
                format!(
                    "Storage engine {} changed {context}: {error}",
                    binary.display()
                )
            })?;
            if digest != self.digest {
                return Err(format!(
                    "Storage engine {} changed {context}; refusing to reuse it.",
                    binary.display()
                ));
            }
            Ok(())
        }
    }
}

#[derive(Debug)]
struct VerifiedEngine {
    source: String,
    digest: String,
    snapshot: EngineSnapshot,
}

impl VerifiedEngine {
    fn ensure_unchanged(&self, binary: &Path, context: &str) -> Result<(), String> {
        self.snapshot.ensure_unchanged(binary, context)
    }
}

fn installed_engine_identity(binary: &Path, environment: &Env) -> Result<VerifiedEngine, String> {
    // Bind the bytes before executing --build-info and re-verify afterward.
    // Keeping the pre-probe descriptor open on Unix prevents inode reuse, so a
    // replacement (including an A -> B -> A swap) cannot pair another image's
    // source identity with the original digest. The post-probe descriptor and
    // identity are returned so callers carry the same pinned image through
    // receipt validation to the point of reuse/installation.
    let before = EngineSnapshot::capture(binary)?;
    verify_engine_pin(binary, environment, &before.digest)?;

    let source = certification::build_source_identity(binary)?;

    let after = EngineSnapshot::capture(binary)?;

    #[cfg(unix)]
    let changed = after.digest != before.digest || after.id != before.id;
    #[cfg(not(unix))]
    let changed = after.digest != before.digest;
    if changed {
        return Err(format!(
            "Storage engine {} changed while probing its source identity.",
            binary.display()
        ));
    }
    verify_engine_pin(binary, environment, &after.digest)?;
    Ok(VerifiedEngine {
        source,
        digest: after.digest.clone(),
        snapshot: after,
    })
}

/// Verify the receipt of a staged engine against its `--build-info` source
/// identity and actual bytes before reusing it. `installed_engine_identity`
/// computed `actual_binary_sha256` from the staged bytes, so the receipt is
/// never trusted on its own.
fn require_staged_engine_receipt(
    binary: &Path,
    receipt: &Object,
    build_info_source: &str,
    actual_binary_sha256: &str,
    contract: &str,
) -> Result<(), String> {
    let receipt_source = receipt.str_of("source_sha256");
    let receipt_binary = receipt.str_of("binary_sha256");
    let receipt_contract = receipt.str_of("storage_contract_sha256");
    if !is_sha256(receipt_source) || !is_sha256(receipt_binary) || !is_sha256(receipt_contract) {
        return Err(format!(
            "Storage engine {} has an incomplete build.json receipt (source_sha256, binary_sha256 and storage_contract_sha256 are required); refusing to reuse it.",
            binary.display()
        ));
    }
    if receipt_binary != actual_binary_sha256 {
        return Err(format!(
            "Storage engine {} bytes do not match its build.json binary_sha256 (receipt {receipt_binary}, observed {actual_binary_sha256}); refusing to reuse it.",
            binary.display()
        ));
    }
    if receipt_source != build_info_source {
        return Err(format!(
            "Storage engine {} --build-info source_sha256 {build_info_source} does not match its build.json receipt {receipt_source}; refusing to reuse it.",
            binary.display()
        ));
    }
    if receipt_contract != contract {
        return Err(format!(
            "Storage engine {} build.json storage_contract_sha256 {receipt_contract} does not match the selected storage contract {contract}; refusing to reuse it.",
            binary.display()
        ));
    }
    Ok(())
}

/// Prepare the selected TofuDB artifact before the lifecycle manager drains the
/// serving worker. Only an existing verified record can certify a deployment.
pub fn prepare_managed_engine(
    project: &Path,
    source_root: &Path,
    environment: &Env,
    explicit_override: Option<&Value>,
    cancel: Option<&AtomicBool>,
    build: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<Value, String> {
    let project = &crate::win32::canonical_path(project);
    let source_root = &crate::win32::canonical_path(source_root);
    let binary = managed_engine_destination(project, environment);
    let data_dir = datapaths::runtime_base(project, environment).join("data");
    let Some(source) = source_fingerprint(source_root)? else {
        // Without a checkout-owned engine source there is no source identity to
        // compare; a configured external engine stays under its owner's path,
        // but its configured pin still has to match its bytes.
        let mut verified = None;
        let digest = if binary.starts_with(project.join(MANAGED_ENGINE_ROOT)) {
            let identity = installed_engine_identity(&binary, environment)?;
            let digest = identity.digest.clone();
            verified = Some(identity);
            digest
        } else {
            pinned_engine_digest(&binary, environment)?
        };
        if let Some(identity) = &verified {
            identity.ensure_unchanged(
                &binary,
                "after its bytes were verified; refusing to reuse it",
            )?;
        }
        store_features_require_readable(project, &data_dir, &binary, "restart preparation")?;
        if let Some(identity) = &verified {
            identity.ensure_unchanged(
                &binary,
                "after its store features were probed; refusing to reuse it",
            )?;
        }
        return Ok(json!({"decision": "current", "deployedBinarySha256": digest}));
    };
    let contract = storage_contract_sha256(source_root)?;
    let previous_config = envpolicy::read_dotenv(&project.join(".env"))?;
    let _gate = acquire_gate_lock(project, cancel)?;
    let require_unchanged_inputs = || -> Result<(), String> {
        if source_fingerprint(source_root)?.as_deref() != Some(&source)
            || storage_contract_sha256(source_root)? != contract
        {
            return Err("Storage source or contracts changed during engine preparation.".into());
        }
        let current = envpolicy::read_dotenv(&project.join(".env"))?;
        for key in [
            "TOFUDB_BIN",
            ENV_PIN_KEY,
            "TOFUDB_TRANSPORT",
            "TOFU_PERSONAL_STORAGE_BACKEND",
            "TOFU_DEPLOYMENT_MODE",
            "TOFUDB_ENGINE_CERTIFICATION",
            "TOFU_DATA_DIR",
            "TOFU_DATA_LAYOUT",
        ] {
            if previous_config.get(key) != current.get(key) {
                return Err("Storage configuration changed during engine preparation.".into());
            }
        }
        Ok(())
    };
    // Waiting for the gate lock can overlap another preparation that changes
    // the source, the storage contract, or the configuration. Re-verify every
    // input captured before the lock before any reuse or deployment decision
    // (current, kept, certified, uncertified) is taken from that snapshot.
    require_unchanged_inputs()?;
    let installed = installed_engine_identity(&binary, environment);
    if let Ok(identity) = &installed {
        let actual = &identity.source;
        let digest = &identity.digest;
        let receipt = deployment_receipt(&binary);
        let receipt_source = receipt.str_of("source_sha256");
        if !receipt_source.is_empty() && receipt_source != *actual {
            return Err(format!(
                "Storage engine {} --build-info source_sha256 {actual} does not match its build.json receipt {receipt_source}; refusing to reuse it.",
                binary.display()
            ));
        }
        if actual == &source {
            require_staged_engine_receipt(&binary, &receipt, actual, digest, &contract)?;
            identity.ensure_unchanged(
                &binary,
                "after its receipt was verified; refusing to reuse it",
            )?;
            store_features_require_readable(project, &data_dir, &binary, "restart preparation")?;
            identity.ensure_unchanged(
                &binary,
                "after its store features were probed; refusing to reuse it",
            )?;
            let certified = certification::passing_record(project, &source, &contract)
                .is_ok_and(|record| &record.binary_sha256 == digest);
            return Ok(json!({
                "decision": "current", "headSourceSha256": source, "certified": certified,
                "deployedBinarySha256": digest,
                "message": "The installed storage engine matches the checkout source.",
            }));
        }
    }

    let record = certification::passing_record(project, &source, &contract);
    let manages_destination = binary.starts_with(managed_engine_root(project))
        && !binary.starts_with(crate::runtime_binaries::storage_slots(project))
        && !binary.starts_with(realpath_non_strict(&certification::certifications_root(
            project,
        )))
        && !binary.starts_with(realpath_non_strict(
            &project.join(ENGINE_PREPARATION_TARGET),
        ));
    if manages_destination {
        if let Ok(record) = &record {
            require_unchanged_inputs()?;
            deploy_engine(
                project,
                &data_dir,
                &record.binary,
                &binary,
                &record.binary_sha256,
                &contract,
                &record.summary(),
            )?;
            return Ok(json!({
                "decision": "deployed-certified", "headSourceSha256": source,
                "headStorageContractSha256": contract, "deployedBinarySha256": record.binary_sha256,
                "certificationRecord": record.directory, "message": record.summary(),
            }));
        }
        if let Some(approval) =
            uncertified_engine_override(environment, &source, explicit_override)?
        {
            let candidate = build()?;
            require_unchanged_inputs()?;
            let candidate_source = certification::build_source_identity(&candidate)?;
            if candidate_source != source {
                return Err(
                    "The candidate storage engine reports a different source identity.".into(),
                );
            }
            let digest = sha256_file(&candidate).map_err(|error| error.to_string())?;
            crate::resident::ResidentService::new(crate::resident::Kind::Storage, project)
                .probe_generation(
                    Some(&json!({"binary": candidate, "binarySha256": digest})),
                    environment,
                )?;
            require_unchanged_inputs()?;
            if sha256_file(&candidate).map_err(|error| error.to_string())? != digest {
                return Err(
                    "The candidate storage engine changed during the readiness probe.".into(),
                );
            }
            let decision = approval["decisionId"].as_str().unwrap_or_default();
            let operator = approval["operator"].as_str().unwrap_or_default();
            let note = format!("uncertified engine authorized by {operator} ({decision})");
            deploy_engine(
                project, &data_dir, &candidate, &binary, &digest, &contract, &note,
            )?;
            append_audit_event(
                project,
                "storage_engine.uncertified_deployed",
                json!({
                    "decision_id": decision, "operator": operator, "reason": approval["reason"],
                    "source_sha256": source, "binary_sha256": digest, "storage_contract_sha256": contract,
                }),
            );
            return Ok(json!({
                "decision": "deployed-uncertified", "headSourceSha256": source,
                "headStorageContractSha256": contract, "deployedBinarySha256": digest,
                "overrideDecisionId": decision, "message": note,
            }));
        }
    }

    let compatible = match &installed {
        Ok(identity) => {
            let digest = &identity.digest;
            identity.ensure_unchanged(
                &binary,
                "after its bytes were verified; refusing to reuse it",
            )?;
            let refusal = storage_contract_refusal(project, &binary, digest, &contract);
            if refusal.is_empty() {
                store_features_require_readable(
                    project,
                    &data_dir,
                    &binary,
                    "restart preparation",
                )?;
                identity.ensure_unchanged(
                    &binary,
                    "after its store features were probed; refusing to reuse it",
                )?;
                return Ok(json!({
                    "decision": "kept", "headSourceSha256": source, "headStorageContractSha256": contract,
                    "deployedBinarySha256": digest,
                    "message": "The installed storage engine is bound to this storage contract.",
                }));
            }
            refusal
        }
        Err(error) => error.clone(),
    };
    let condition = if manages_destination {
        "There is no passing certification for this engine source and storage contract."
    } else {
        "The configured external storage engine must be updated by its owner."
    };
    Ok(json!({
        "decision": "refused", "headSourceSha256": source, "headStorageContractSha256": contract,
        "message": format!("{condition} {compatible}"),
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tofu-ne-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_mini_project(root: &Path) -> PathBuf {
        fs::create_dir_all(root.join("packages/tofu-db/src")).unwrap();
        fs::create_dir_all(root.join("contracts")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data/.keep"), "").unwrap();
        fs::write(
            root.join("packages/tofu-db/Cargo.toml"),
            "[package]\nname = \"tofu-db\"\nversion = \"0.1.0\"\n\n[package.metadata.tofu]\nexternal-inputs = [\"contracts/storage_v2.json\"]\n",
        )
        .unwrap();
        fs::write(root.join("packages/tofu-db/src/lib.rs"), "pub fn x() {}\n").unwrap();
        for name in [
            "storage_v2.json",
            "native_storage_connection_v2.json",
            "tofudb_ir_v1.json",
        ] {
            fs::write(root.join("contracts").join(name), "{}\n").unwrap();
        }
        let engine = root.join("target/release/tofu-db");
        fs::create_dir_all(engine.parent().unwrap()).unwrap();
        fs::write(&engine, "#!/bin/sh\necho tofu-db good\n").unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        let digest = sha256_file(&engine).unwrap();
        let contract = storage_contract_sha256(root).unwrap();
        fs::write(
            engine.parent().unwrap().join("build.json"),
            json!({"binary_sha256": digest, "storage_contract_sha256": contract}).to_string(),
        )
        .unwrap();
        engine
    }

    #[test]
    fn an_owner_policy_rebuild_is_probed_and_recorded_as_uncertified() {
        let root = temp("owner-engine-rebuild");
        let installed = make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let candidate = root.join("candidate/tofu-db");
        fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        fs::write(
            &candidate,
            format!(
                r#"#!/bin/sh
case "$1" in
    --build-info) echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}"}}' ;;
    init) ;;
    serve)
        echo '{{"type":"storage.ready","protocol":2,"backend":"tofudb","port":41234}}'
        while read -r line; do :; done
        ;;
    *) echo tofu-db ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755)).unwrap();
        let digest = sha256_file(&candidate).unwrap();
        let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
        let decision =
            prepare_managed_engine(&root, &root, &env, None, None, || Ok(candidate)).unwrap();
        assert_eq!(decision["decision"], "deployed-uncertified");
        assert_eq!(sha256_file(&installed).unwrap(), digest);
        assert_eq!(
            deployment_receipt(&installed).str_of("storage_contract_sha256"),
            contract
        );
        assert!(certification::passing_record(&root, &source, &contract).is_err());
        let audit = fs::read_to_string(root.join("logs/audit.log")).unwrap();
        assert!(
            audit.contains("storage_engine.uncertified_deployed") && audit.contains("owner-policy")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn preparation_refuses_replacement_during_publication_without_changing_the_deployment() {
        let root = temp("publication-digest");
        let installed = make_mini_project(&root);
        let original_digest = sha256_file(&installed).unwrap();
        let receipt_path = installed.with_file_name("build.json");
        let original_receipt = fs::read(&receipt_path).unwrap();
        let pin_path = installed.with_file_name("tofu-db.sha256");
        let pin = format!("{original_digest}  tofu-db\n");
        fs::write(&pin_path, &pin).unwrap();
        let dotenv = format!("TOFUDB_EXPECTED_SHA256={original_digest}\n");
        fs::write(root.join(".env"), &dotenv).unwrap();

        let source = source_fingerprint(&root).unwrap().unwrap();
        let candidate = root.join("candidate");
        let replacement = root.join("candidate.replacement");
        fs::write(
            &candidate,
            format!(
                r#"#!/bin/sh
case "$1" in
    --build-info) echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}"}}' ;;
    init) ;;
    serve)
        echo '{{"type":"storage.ready","protocol":2,"backend":"tofudb","port":41234}}'
        while read -r line; do :; done
        ;;
    "") mv -- "$0.replacement" "$0"; echo tofu-db ;;
esac
"#
            ),
        )
        .unwrap();
        fs::write(&replacement, "#!/bin/sh\necho tofu-db replacement\n").unwrap();
        for path in [&candidate, &replacement] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let replacement_digest = sha256_file(&replacement).unwrap();
        let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
        let prepared =
            prepare_managed_engine(&root, &root, &env, None, None, || Ok(candidate.clone()));
        assert_eq!(sha256_file(&candidate).unwrap(), replacement_digest);
        assert_eq!(sha256_file(&installed).unwrap(), original_digest);
        assert_eq!(fs::read(&receipt_path).unwrap(), original_receipt);
        assert_eq!(fs::read_to_string(&pin_path).unwrap(), pin);
        assert_eq!(fs::read_to_string(root.join(".env")).unwrap(), dotenv);
        let error = prepared.unwrap_err();
        assert!(error.contains("changed before publication"), "{error}");
        assert!(!root.join("logs/audit.log").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_committed_snapshot_is_the_engine_identity_when_the_checkout_is_dirty() {
        let root = temp("engine-source-root");
        let installed = make_mini_project(&root);
        let clean = temp("engine-source-root-clean");
        make_mini_project(&clean);
        let clean_source = source_fingerprint(&clean).unwrap().unwrap();
        fs::write(
            &installed,
            format!(
                r#"#!/bin/sh
case "$1" in
    --build-info) echo '{{"format":"tofu-db-build.v1","source_sha256":"{clean_source}"}}' ;;
    *) echo tofu-db ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
        // The fixture rewrote the executable, so pin its new bytes and
        // reported source identity in the receipt.
        let rewritten = sha256_file(&installed).unwrap();
        let clean_contract = storage_contract_sha256(&clean).unwrap();
        fs::write(
            installed.parent().unwrap().join("build.json"),
            json!({
                "source_sha256": clean_source,
                "binary_sha256": rewritten,
                "storage_contract_sha256": clean_contract,
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("packages/tofu-db/src/lib.rs"),
            "pub fn dirty_checkout() {}\n",
        )
        .unwrap();
        let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
        assert_eq!(
            certification::build_source_identity(&installed).unwrap(),
            clean_source
        );

        // The committed snapshot still matches the installed engine; the dirty
        // working tree does not get to trigger a rebuild during restart.
        let decision = prepare_managed_engine(&root, &clean, &env, None, None, || {
            Err("the working tree must not be built".into())
        })
        .unwrap();
        assert_eq!(decision["decision"], "current");
        assert_eq!(
            decision["deployedBinarySha256"],
            sha256_file(&installed).unwrap()
        );

        let error = prepare_managed_engine(&root, &root, &env, None, None, || {
            Err("dirty checkout build".into())
        })
        .unwrap_err();
        assert!(error.contains("dirty checkout build"), "{error}");
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(clean);
    }

    fn source_reporting_engine(root: &Path, source: &str) -> PathBuf {
        let engine = root.join("target/release/tofu-db");
        fs::create_dir_all(engine.parent().unwrap()).unwrap();
        fs::write(
            &engine,
            format!(
                "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        engine
    }

    fn write_engine_receipt(engine: &Path, source: Option<&str>, digest: &str, contract: &str) {
        let mut receipt = serde_json::Map::new();
        if let Some(source) = source {
            receipt.insert("source_sha256".into(), json!(source));
        }
        receipt.insert("binary_sha256".into(), json!(digest));
        receipt.insert("storage_contract_sha256".into(), json!(contract));
        fs::write(
            engine.with_file_name("build.json"),
            Value::Object(receipt).to_string(),
        )
        .unwrap();
    }

    fn staged_engine_prepare(root: &Path) -> Result<Value, String> {
        let env = Env::new();
        prepare_managed_engine(root, root, &env, None, None, || {
            Err("a staged engine with an unverified receipt must not be rebuilt".into())
        })
    }

    #[test]
    fn staged_engine_reuse_rejects_forged_build_info_or_receipt_mismatch() {
        let root = temp("staged-receipt-forged");
        make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let engine = source_reporting_engine(&root, &source);
        let digest = sha256_file(&engine).unwrap();
        write_engine_receipt(&engine, Some(&source), &digest, &contract);
        assert_eq!(staged_engine_prepare(&root).unwrap()["decision"], "current");

        // A receipt claiming another source than the binary's --build-info fails closed.
        let forged_source = "f".repeat(64);
        write_engine_receipt(&engine, Some(&forged_source), &digest, &contract);
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(
            error.contains("does not match its build.json receipt"),
            "{error}"
        );

        // A binary whose --build-info no longer matches the receipt fails closed.
        let forged_binary_source = "e".repeat(64);
        let engine = source_reporting_engine(&root, &forged_binary_source);
        let forged_digest = sha256_file(&engine).unwrap();
        write_engine_receipt(&engine, Some(&source), &forged_digest, &contract);
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(
            error.contains("does not match its build.json receipt"),
            "{error}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_engine_reuse_rejects_incomplete_receipt_or_replaced_staged_bytes() {
        let root = temp("staged-receipt-incomplete");
        make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let engine = source_reporting_engine(&root, &source);
        let digest = sha256_file(&engine).unwrap();
        write_engine_receipt(&engine, Some(&source), &digest, &contract);
        assert_eq!(staged_engine_prepare(&root).unwrap()["decision"], "current");

        // Missing source_sha256 is an incomplete receipt.
        write_engine_receipt(&engine, None, &digest, &contract);
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(error.contains("incomplete build.json receipt"), "{error}");

        // A missing storage_contract_sha256 is also an incomplete receipt.
        write_engine_receipt(&engine, Some(&source), &digest, &contract);
        let receipt_path = engine.with_file_name("build.json");
        let mut receipt: Value =
            serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
        receipt
            .as_object_mut()
            .unwrap()
            .remove("storage_contract_sha256");
        fs::write(&receipt_path, receipt.to_string()).unwrap();
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(error.contains("incomplete build.json receipt"), "{error}");

        // A missing binary_sha256 is an incomplete receipt.
        write_engine_receipt(&engine, Some(&source), "", &contract);
        let receipt_path = engine.with_file_name("build.json");
        let mut receipt: Value =
            serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
        receipt.as_object_mut().unwrap().remove("binary_sha256");
        fs::write(&receipt_path, receipt.to_string()).unwrap();
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(error.contains("incomplete build.json receipt"), "{error}");

        // The deployed sidecar pins the real bytes, so the pin alone passes;
        // the mismatched receipt digest must still refuse reuse.
        let sidecar = engine.with_file_name("tofu-db.sha256");
        fs::write(&sidecar, format!("{digest}  tofu-db\n")).unwrap();
        write_engine_receipt(&engine, Some(&source), &"0".repeat(64), &contract);
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(
            error.contains("bytes do not match its build.json binary_sha256"),
            "{error}"
        );

        // Replacing the staged bytes (and pinning the replacement in the
        // sidecar) while keeping the old receipt digest must refuse reuse.
        write_engine_receipt(&engine, Some(&source), &digest, &contract);
        fs::write(
            &engine,
            format!(
                "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n# replaced bytes\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        let replaced_digest = sha256_file(&engine).unwrap();
        assert_ne!(replaced_digest, digest);
        fs::write(&sidecar, format!("{replaced_digest}  tofu-db\n")).unwrap();
        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(
            error.contains("bytes do not match its build.json binary_sha256"),
            "{error}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_change_during_the_build_preserves_the_installed_engine() {
        let root = temp("engine-build-drift");
        let installed = make_mini_project(&root);
        let previous_digest = sha256_file(&installed).unwrap();
        let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
        let error = prepare_managed_engine(&root, &root, &env, None, None, || {
            fs::write(
                root.join("packages/tofu-db/src/lib.rs"),
                "pub fn newer() {}\n",
            )
            .unwrap();
            Ok(root.join("candidate"))
        })
        .unwrap_err();
        assert!(
            error.contains("changed during engine preparation"),
            "{error}"
        );
        assert_eq!(sha256_file(&installed).unwrap(), previous_digest);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn managed_preparation_never_overwrites_an_existing_certification_artifact() {
        let root = temp("immutable-engine-certification");
        let installed = make_mini_project(&root);
        let target = certification::record_directory(&root, &"a".repeat(64), &"b".repeat(64))
            .unwrap()
            .join(certification::BINARY_NAME);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(installed, &target).unwrap();
        let env = Env::from([
            ("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into()),
            ("TOFUDB_BIN".into(), target.to_string_lossy().into_owned()),
        ]);
        let result = prepare_managed_engine(&root, &root, &env, None, None, || {
            panic!("certification artifacts are not managed build destinations");
        })
        .unwrap();
        assert_eq!(result["decision"], "refused");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn preparation_checks_the_selected_snapshot_contract_for_an_installed_engine() {
        let project = temp("installed-engine-contract");
        let source_root = project.join("snapshot");
        make_mini_project(&source_root);
        let engine = project.join("target/release/tofu-db");
        fs::create_dir_all(engine.parent().unwrap()).unwrap();
        fs::write(
            &engine,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{}\"}}'\n",
                "a".repeat(64)
            ),
        )
        .unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();

        let environment = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "on".into())]);
        let prepare = || {
            prepare_managed_engine(&project, &source_root, &environment, None, None, || {
                panic!("an unauthorized rebuild must not run");
            })
            .unwrap()
        };
        let missing = prepare();
        assert_eq!(missing["decision"], "refused", "{missing}");

        let contract = storage_contract_sha256(&source_root).unwrap();
        fs::write(
            engine.with_file_name("build.json"),
            json!({
                "binary_sha256": sha256_file(&engine).unwrap(),
                "storage_contract_sha256": contract,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(prepare()["decision"], "kept");

        fs::write(
            source_root.join("contracts/tofudb_ir_v1.json"),
            "{\"v\":2}\n",
        )
        .unwrap();
        assert_eq!(prepare()["decision"], "refused");
        let _ = fs::remove_dir_all(project);
    }

    #[test]
    fn retention_refusal_accepts_matching_receipt_and_refuses_mismatch_or_unrecorded() {
        let root = temp("retention");
        let engine = make_mini_project(&root);
        let digest = sha256_file(&engine).unwrap();

        let plan = json!({"binary": engine.to_string_lossy(), "binarySha256": digest});
        assert_eq!(retention_refusal(&root, &plan), "");

        // Contract drift causes refusal naming both contracts.
        fs::write(root.join("contracts/tofudb_ir_v1.json"), "{\"v\": 2}\n").unwrap();
        let refusal = retention_refusal(&root, &plan);
        assert!(refusal.contains("with storage contract"), "{refusal}");
        assert!(
            refusal.contains("this source needs storage contract"),
            "{refusal}"
        );

        // Unrecorded receipt refuses cleanly.
        fs::remove_file(engine.parent().unwrap().join("build.json")).unwrap();
        let missing = retention_refusal(&root, &plan);
        assert!(
            missing.contains("whose storage contract is not recorded"),
            "{missing}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn known_good_copy_uses_the_serving_digest_contract_and_repairs_corruption() {
        let root = temp("known-good-proof");
        let engine = make_mini_project(&root);
        let serving_contract = storage_contract_sha256(&root).unwrap();
        let digest = sha256_file(&engine).unwrap();
        let staged =
            crate::runtime_binaries::stage_storage_binary(&root, &engine, &digest).unwrap();
        let record = serde_json::from_value::<Object>(json!({
            "state": "ready",
            "plan": {"binary": staged, "deploymentBinary": engine, "binarySha256": digest},
        }))
        .unwrap();
        let copy = retain_known_good(&root, &record).unwrap();
        let copy_path = Path::new(copy.str_of("copy"));
        fs::set_permissions(copy_path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(copy_path, "corrupted cache").unwrap();
        fs::write(
            root.join("contracts/tofudb_ir_v1.json"),
            "{\"uncommitted\":true}",
        )
        .unwrap();
        assert_ne!(storage_contract_sha256(&root).unwrap(), serving_contract);

        let retained = retain_known_good(&root, &record).unwrap();
        assert_eq!(retained.str_of("storageContractSha256"), serving_contract);
        assert_eq!(retained.str_of("copy"), copy.str_of("copy"));
        assert_eq!(sha256_file(copy_path).unwrap(), digest);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retain_and_restore_known_good_round_trip_and_sync_env_pin() {
        let root = temp("known-good");
        let engine = make_mini_project(&root);
        let good = sha256_file(&engine).unwrap();
        fs::write(
            root.join(".env"),
            format!("TOFUDB_EXPECTED_SHA256={good}\n"),
        )
        .unwrap();

        let staged = crate::runtime_binaries::stage_storage_binary(&root, &engine, &good).unwrap();
        let ready_record = serde_json::from_value::<Object>(json!({
            "state": "ready",
            "plan": {"binary": staged, "deploymentBinary": engine, "binarySha256": good},
        }))
        .unwrap();

        // The deployment may already have changed when worker readiness is observed.
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&engine, "#!/bin/sh\necho tofu-db bad\n").unwrap();
        let bad = sha256_file(&engine).unwrap();
        assert_ne!(bad, good);
        let retained = retain_known_good(&root, &ready_record).unwrap();
        assert_eq!(retained.str_of("binarySha256"), good);
        assert_eq!(retained["binary"], json!(engine));
        assert_eq!(
            sha256_file(Path::new(retained.str_of("copy"))).unwrap(),
            good
        );

        let failed = crate::runtime_binaries::stage_storage_binary(&root, &engine, &bad).unwrap();
        let failed_record = serde_json::from_value::<Object>(json!({
            "state": "failed",
            "plan": {
                "binary": failed,
                "deploymentBinary": engine,
                "binarySha256": bad,
                "dataRoot": root.join("data"),
            },
        }))
        .unwrap();
        let action =
            restore_known_good(&root, &failed_record, &retained, &root.join("data")).unwrap();
        assert!(
            action.contains(&format!("rolled back from {}", &bad[..12])),
            "{action}"
        );
        assert!(action.contains(&good[..12]), "{action}");
        assert_eq!(sha256_file(&engine).unwrap(), good);
        assert_eq!(sha256_file(&failed).unwrap(), bad);
        crate::runtime_binaries::retire_storage_slots(&root, &good);
        assert!(!failed.exists());
        assert_eq!(sha256_file(&staged).unwrap(), good);
        assert_eq!(
            sha256_file(Path::new(retained.str_of("copy"))).unwrap(),
            good
        );
        assert_eq!(
            envpolicy::read_dotenv(&root.join(".env"))
                .unwrap()
                .get("TOFUDB_EXPECTED_SHA256")
                .map(String::as_str),
            Some(good.as_str())
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn configured_relative_engine_path_is_resolved_from_the_project() {
        let root = temp("relative-engine-path");
        let engine = make_mini_project(&root);
        let env = Env::from([("TOFUDB_BIN".into(), "target/release/tofu-db".into())]);
        assert_eq!(managed_engine_destination(&root, &env), engine);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn engine_preflight_checks_the_selected_authority_even_when_checkout_data_exists() {
        let root = temp("feature-data-root");
        let engine = make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        fs::write(
            &engine,
            format!(
                "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
            ),
        )
        .unwrap();
        let digest = sha256_file(&engine).unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        fs::write(
            engine.with_file_name("build.json"),
            json!({
                "source_sha256": source,
                "binary_sha256": digest,
                "storage_contract_sha256": contract,
            })
            .to_string(),
        )
        .unwrap();
        let data_dir = root.join("selected-runtime/data");
        let marker = data_dir.join("tofudb-authority/blocks-overflow");
        fs::create_dir_all(&marker).unwrap();
        let env = Env::from([(
            "TOFU_DATA_DIR".into(),
            data_dir.to_string_lossy().into_owned(),
        )]);
        let prepare = || {
            prepare_managed_engine(&root, &root, &env, None, None, || {
                Err("the installed engine must be checked before attempting a build".into())
            })
        };
        let error = prepare().unwrap_err();
        assert!(error.contains("loose-overflow-v1"), "{error}");
        assert!(error.contains(marker.to_str().unwrap()), "{error}");

        fs::remove_dir(&marker).unwrap();
        fs::create_dir_all(root.join("data/tofudb-authority/blocks-overflow")).unwrap();
        assert_eq!(prepare().unwrap()["decision"], "current");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_checks_features_at_the_failed_resident_plan_data_root() {
        let root = temp("rollback-data-root");
        let deployed = make_mini_project(&root);
        let deployed_digest = sha256_file(&deployed).unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let cached = root.join("known-good");
        let source = "a".repeat(64);
        fs::write(
            &cached,
            format!(
                "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&cached, fs::Permissions::from_mode(0o755)).unwrap();
        let data_dir = root.join("failed-runtime/data");
        let marker = data_dir.join("tofudb-authority/blocks-overflow");
        fs::create_dir_all(&marker).unwrap();
        let mut record = json!({
            "plan": {
                "binary": deployed,
                "binarySha256": deployed_digest,
                "dataRoot": data_dir,
                "dataDirectory": data_dir.join("tofudb-authority"),
            }
        });
        let known_good = json!({
            "copy": cached,
            "binarySha256": sha256_file(&cached).unwrap(),
            "storageContractSha256": contract,
        });
        let outcome = restore_known_good(
            &root,
            record.as_object().unwrap(),
            known_good.as_object().unwrap(),
            &root.join("data"),
        );
        assert_eq!(sha256_file(&deployed).unwrap(), deployed_digest);
        let error = outcome.unwrap_err();
        assert!(error.contains(marker.to_str().unwrap()), "{error}");
        record["plan"].as_object_mut().unwrap().remove("dataRoot");
        let older_record = restore_known_good(
            &root,
            record.as_object().unwrap(),
            known_good.as_object().unwrap(),
            &root.join("data"),
        )
        .unwrap_err();
        assert!(
            older_record.contains(marker.to_str().unwrap()),
            "{older_record}"
        );

        fs::remove_dir(marker).unwrap();
        record["plan"]["backend"] = json!("sqlite");
        let sqlite_record = restore_known_good(
            &root,
            record.as_object().unwrap(),
            known_good.as_object().unwrap(),
            &root.join("data"),
        )
        .unwrap();
        assert!(sqlite_record.is_empty());
        assert_eq!(sha256_file(&deployed).unwrap(), deployed_digest);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn store_features_refuses_engine_missing_marker_feature() {
        let root = temp("store-features");
        let engine = make_mini_project(&root);
        let data_dir = root.join("data");
        fs::create_dir_all(data_dir.join("tofudb-authority/blocks-overflow")).unwrap();
        let source = "a".repeat(64);
        fs::write(
            &engine,
            format!("#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"),
        )
        .unwrap();
        let err = store_features_require_readable(&root, &data_dir, &engine, "engine publication")
            .err()
            .unwrap();
        assert!(err.contains("loose-overflow-v1"), "{err}");
        assert!(root.join("logs/audit.log").is_file());

        // Listing the feature admits the engine.
        fs::write(
            &engine,
            format!("#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\",\"store_features\":[\"loose-overflow-v1\"]}}'\n"),
        )
        .unwrap();
        assert!(
            store_features_require_readable(&root, &data_dir, &engine, "engine publication")
                .is_ok()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installed_engine_identity_rejects_binary_replaced_during_build_info() {
        let root = temp("identity-swap");
        let source = "b".repeat(64);
        let env = Env::new();

        // 1. Unchanged binary succeeds and returns (source, digest).
        let stable = root.join("stable-tofu-db");
        crate::write_executable(
            &stable,
            &format!(
                "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
            ),
        );
        let expected_digest = sha256_file(&stable).unwrap();
        let stable_identity = installed_engine_identity(&stable, &env).unwrap();
        assert_eq!(
            (stable_identity.source, stable_identity.digest),
            (source.clone(), expected_digest)
        );

        // 2. Digest changes during --build-info (A -> B).
        let swapped = root.join("swapped-tofu-db");
        let replacement = root.join("replacement-tofu-db");
        crate::write_executable(&replacement, "#!/bin/sh\necho different\n");
        crate::write_executable(
            &swapped,
            &format!(
                "#!/bin/sh\nmv '{}' '{}'\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n",
                replacement.display(),
                swapped.display()
            ),
        );
        let err = installed_engine_identity(&swapped, &env).unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("changed"),
            "expected replacement error, got: {err}"
        );

        // 3. Same bytes renamed to a fresh inode during --build-info (A -> B -> A).
        let replaced_same = root.join("same-bytes-tofu-db");
        let copy_tmp = root.join("same-bytes-tofu-db.tmp");
        crate::write_executable(
            &replaced_same,
            &format!(
                "#!/bin/sh\ncp '{}' '{}' && mv '{}' '{}'\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n",
                replaced_same.display(),
                copy_tmp.display(),
                copy_tmp.display(),
                replaced_same.display()
            ),
        );
        let inode_err = installed_engine_identity(&replaced_same, &env).unwrap_err();
        assert!(
            inode_err.to_ascii_lowercase().contains("changed"),
            "expected inode-replacement error, got: {inode_err}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fingerprints_the_real_repository_checkout() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = source_fingerprint(&repo).unwrap().unwrap();
        let contract = storage_contract_sha256(&repo).unwrap();
        assert!(is_sha256(&source));
        assert!(is_sha256(&contract));
    }

    #[test]
    fn smoke_check_candidate_accepts_large_stdout_and_stderr_without_deadlock() {
        let root = temp("smoke-large");
        let stdout_script = root.join("large-stdout");
        let stderr_script = root.join("large-stderr");
        // Exceed both the 64 KiB Linux pipe buffer and the 128 KiB threshold.
        let bytes = 192 * 1024;
        crate::write_executable(
            &stdout_script,
            &format!("#!/bin/sh\nhead -c {bytes} /dev/zero\nprintf 'tofu-db\\n'\n"),
        );
        crate::write_executable(
            &stderr_script,
            &format!("#!/bin/sh\nhead -c {bytes} /dev/zero >&2\nprintf 'tofu-db\\n' >&2\nexit 2\n"),
        );
        let started = std::time::Instant::now();
        smoke_check_candidate(&stdout_script).expect("large stdout should not deadlock");
        smoke_check_candidate(&stderr_script).expect("large stderr should not deadlock");
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "smoke check took too long: {:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smoke_check_candidate_rejects_runaway_output_at_budget() {
        let root = temp("smoke-runaway");
        let script = root.join("runaway");
        let over = child::MAX_LOG_BYTES + 1024 * 1024;
        crate::write_executable(
            &script,
            &format!("#!/bin/sh\nprintf 'tofu-db\\n'\nhead -c {over} /dev/zero\n"),
        );
        let started = std::time::Instant::now();
        let err = smoke_check_candidate(&script).unwrap_err();
        assert!(
            err.contains("exceeded output budget")
                && err.contains(&child::MAX_LOG_BYTES.to_string()),
            "expected output budget error, got: {err}"
        );
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "runaway smoke check took too long: {:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smoke_check_candidate_accepts_marker_and_rejects_missing_marker() {
        let root = temp("smoke-marker");
        let good = root.join("good");
        let good_stderr = root.join("good-stderr");
        let missing = root.join("missing");
        crate::write_executable(&good, "#!/bin/sh\necho tofu-db 1.0\n");
        crate::write_executable(&good_stderr, "#!/bin/sh\necho usage: tofu-db >&2\nexit 2\n");
        crate::write_executable(&missing, "#!/bin/sh\necho other-binary\nexit 7\n");
        smoke_check_candidate(&good).expect("normal tofu-db marker on stdout should pass");
        smoke_check_candidate(&good_stderr).expect("tofu-db marker on stderr should pass");
        let err = smoke_check_candidate(&missing).unwrap_err();
        assert!(
            err.contains("printed nothing identifying it as tofu-db (exit=7)"),
            "unexpected error: {err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn hold_gate_lock(root: &Path) -> File {
        let lock_path = root.join(CERTIFICATION_GATE_LOCK);
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        file
    }

    #[test]
    fn waiter_aborts_promptly_when_cancelled_while_gate_lock_is_held() {
        let root = temp("gate-lock-cancel");
        make_mini_project(&root);
        let held = hold_gate_lock(&root);
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let worker_cancel = std::sync::Arc::clone(&cancel);
        let worker_root = root.clone();
        let started = std::time::Instant::now();
        let handle = std::thread::spawn(move || {
            let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
            prepare_managed_engine(
                &worker_root,
                &worker_root,
                &env,
                None,
                Some(worker_cancel.as_ref()),
                || Err("cancelled before an authorized build".into()),
            )
        });
        crate::timing::sleep(0.2);
        assert!(
            !handle.is_finished(),
            "a contending preparation must keep waiting while not cancelled"
        );
        cancel.store(true, Ordering::SeqCst);
        let error = handle.join().unwrap().unwrap_err();
        assert!(
            error.to_lowercase().contains("cancel"),
            "expected cancellation, got: {error}"
        );
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "cancellation took too long: {:?}",
            started.elapsed()
        );
        drop(held);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn waiter_acquires_gate_lock_after_contending_holder_releases() {
        let root = temp("gate-lock-release");
        make_mini_project(&root);
        let held = hold_gate_lock(&root);
        let worker_root = root.clone();
        let started = std::time::Instant::now();
        let handle = std::thread::spawn(move || {
            let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
            prepare_managed_engine(&worker_root, &worker_root, &env, None, None, || {
                Err("gate released; preparation entered the authorized build".into())
            })
        });
        crate::timing::sleep(0.2);
        assert!(
            !handle.is_finished(),
            "a contending preparation must keep waiting while not cancelled"
        );
        unsafe {
            libc::flock(held.as_raw_fd(), libc::LOCK_UN);
        }
        drop(held);
        let error = handle.join().unwrap().unwrap_err();
        assert!(
            error.contains("gate released; preparation entered the authorized build"),
            "expected preparation to proceed after release, got: {error}"
        );
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "waiting preparation took too long: {:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A preparation that waited for the gate lock must not act on the inputs
    /// it measured before the wait: changing any of them while the holder owns
    /// the lock makes the post-lock re-verification fail closed instead of
    /// returning the stale `current`/`kept` decision or starting a stale build.
    fn assert_waiting_preparation_rejects_inputs_changed_during_wait(
        name: &str,
        expected_error: &str,
        change: fn(&Path),
    ) {
        let root = temp(name);
        make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let engine = source_reporting_engine(&root, &source);
        let digest = sha256_file(&engine).unwrap();
        write_engine_receipt(&engine, Some(&source), &digest, &contract);
        let held = hold_gate_lock(&root);
        let worker_root = root.clone();
        let handle = std::thread::spawn(move || {
            let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
            prepare_managed_engine(&worker_root, &worker_root, &env, None, None, || {
                Err("changed inputs must not reach the authorized build".into())
            })
        });
        crate::timing::sleep(0.2);
        assert!(
            !handle.is_finished(),
            "a contending preparation must keep waiting while not cancelled"
        );
        change(&root);
        unsafe {
            libc::flock(held.as_raw_fd(), libc::LOCK_UN);
        }
        drop(held);
        let error = handle.join().unwrap().unwrap_err();
        assert!(
            error.contains(expected_error),
            "expected post-lock re-verification to reject the stale decision, got: {error}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn waiter_revalidates_source_after_gate_lock_acquisition() {
        assert_waiting_preparation_rejects_inputs_changed_during_wait(
            "gate-lock-source-changed",
            "Storage source or contracts changed during engine preparation.",
            |root| {
                fs::write(
                    root.join("packages/tofu-db/src/lib.rs"),
                    "pub fn changed_while_waiting() {}\n",
                )
                .unwrap();
            },
        );
    }

    #[test]
    fn waiter_revalidates_storage_contract_after_gate_lock_acquisition() {
        assert_waiting_preparation_rejects_inputs_changed_during_wait(
            "gate-lock-contract-changed",
            "Storage source or contracts changed during engine preparation.",
            |root| {
                fs::write(
                    root.join("contracts/tofudb_ir_v1.json"),
                    "{\"changed\":true}\n",
                )
                .unwrap();
            },
        );
    }

    #[test]
    fn waiter_revalidates_configuration_after_gate_lock_acquisition() {
        assert_waiting_preparation_rejects_inputs_changed_during_wait(
            "gate-lock-config-changed",
            "Storage configuration changed during engine preparation.",
            |root| {
                fs::write(root.join(".env"), "TOFUDB_ENGINE_CERTIFICATION=off\n").unwrap();
            },
        );
    }

    #[test]
    fn staged_engine_reuse_rejects_receipt_for_another_storage_contract() {
        let root = temp("staged-receipt-contract");
        make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let engine = source_reporting_engine(&root, &source);
        let digest = sha256_file(&engine).unwrap();
        let other_contract = "c".repeat(64);
        assert_ne!(other_contract, contract);
        write_engine_receipt(&engine, Some(&source), &digest, &other_contract);

        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(
            error.contains("does not match the selected storage contract"),
            "{error}"
        );
        assert!(error.contains(&other_contract), "{error}");
        assert!(error.contains(&contract), "{error}");
        assert_eq!(sha256_file(&engine).unwrap(), digest);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_engine_reuse_rejects_staged_binary_replaced_after_verification() {
        let root = temp("staged-receipt-toctou");
        make_mini_project(&root);
        let source = source_fingerprint(&root).unwrap().unwrap();
        let contract = storage_contract_sha256(&root).unwrap();
        let engine = root.join("target/release/tofu-db");
        let replacement = root.join("target/release/tofu-db.replacement");
        let probed = root.join("probe-marker");
        let replacement_body = format!(
            "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\",\"store_features\":[\"loose-overflow-v1\"]}}'\n"
        );
        fs::write(&replacement, &replacement_body).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
        let engine_body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--build-info\" ]; then\n  if [ -e '{}' ]; then\n    mv '{}' '{}'\n  else\n    : > '{}'\n  fi\n  echo '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\",\"store_features\":[\"loose-overflow-v1\"]}}'\n  exit 0\nfi\necho tofu-db\n",
            probed.display(),
            replacement.display(),
            engine.display(),
            probed.display(),
        );
        fs::write(&engine, &engine_body).unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        let verified_digest = sha256_file(&engine).unwrap();
        let replacement_digest = sha256_file(&replacement).unwrap();
        assert_ne!(verified_digest, replacement_digest);
        write_engine_receipt(&engine, Some(&source), &verified_digest, &contract);
        // Keep the feature marker so restart preparation probes the staged
        // engine's --build-info once more after receipt verification; that
        // probe is the point where the path is replaced.
        fs::create_dir_all(root.join("data/tofudb-authority/blocks-overflow")).unwrap();

        let error = staged_engine_prepare(&root).unwrap_err();
        assert!(
            error.contains("changed after its store features were probed")
                && error.contains("refusing to reuse it"),
            "{error}"
        );
        // The staged path now names different bytes than the verified image;
        // reuse must fail closed instead of reporting `current`.
        assert_eq!(sha256_file(&engine).unwrap(), replacement_digest);
        let _ = fs::remove_dir_all(&root);
    }
}
