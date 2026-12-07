//! Native storage engine identity, contract binding, known-good retention,
//! rollback deployment, and source-bound engine preparation.
//!
//! Ports the manager-owned surface of these historical Python owners; the
//! Python tree and its engine-certification writer were retired on 2026-12-05:
//! - `serverctl_pkg/native_engine.py` (`source_fingerprint`,
//!   `storage_contract_sha256`, `retention_refusal`, `engine_input_paths`,
//!   `managed_engine_destination`)
//! - `serverctl_pkg/native_storage_service.py` (`retain_known_good`,
//!   `restore_known_good`)
//! - `scripts/deploy_tofudb_engine.py` (`deploy`)
//! - `serverctl_pkg/store_features.py` (`require_readable`)

use crate::certification::{self, is_sha256, sha256_file};
use crate::child::{self, Spec};
use crate::datapaths;
use crate::envpolicy::{self, process_environment, Env};
use crate::json::{python_pretty, Object, ObjectExt};
use crate::local_placement::{expanduser, realpath_non_strict};
use crate::runtime::FlockLease;
use crate::timing::{now, sleep, Deadline};
use crate::toml_lite;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

pub const STORAGE_CONTRACT_DIGEST_DOMAIN: &[u8] = b"tofu-storage-contract-v1\0";
pub const APPLICATION_STORAGE_CONTRACTS: [&str; 3] = [
    "contracts/storage_v2.json",
    "contracts/native_storage_connection_v2.json",
    "contracts/tofudb_ir_v1.json",
];
pub const ENGINE_GENERATED_SOURCE_ROOT: &str = "packages/tofu-db/src";
/// The unified workspace target; `tofu-db` is built here by `make build-native`.
pub const MANAGED_ENGINE_ROOT: &str = "target";
const LEGACY_MANAGED_ENGINE_ROOT: &str = "packages/tofu-db/target";
pub const ENGINE_PREPARATION_TARGET: &str = "target/engine-preparation";
pub const CERTIFICATION_GATE_LOCK: &str = "target/engine-certifications/.gate.lock";

const MAX_ENGINE_BYTES: u64 = 512 * 1024 * 1024;
const SMOKE_TIMEOUT_SECS: f64 = 10.0;
const GIT_TIMEOUT_SECS: f64 = 30.0;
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
        let dependency = fs::canonicalize(&joined).unwrap_or_else(|_| realpath_non_strict(&joined));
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
    let root_real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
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
        let path = root.join(value);
        if !path.is_file() || fs::canonicalize(&path).ok() != Some(root_real.join(value)) {
            return Err("External native input is missing or uses a symlink.".into());
        }
        if !keys.insert(value.to_owned()) {
            return Err("External native input paths collide.".into());
        }
        entries.push((value.to_owned(), path));
    }
    Ok(entries)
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
    let mut remaining = before.size();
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
    if extra_read > 0
        || (
            before.size(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (
            after.size(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec(),
        )
    {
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
    Ok(Some(
        digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    ))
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
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// `native_engine.engine_input_paths`.
pub fn engine_input_paths(root: &Path) -> Result<Vec<String>, String> {
    let root_real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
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

/// Exact port of `native_engine.retention_refusal`.
pub fn retention_refusal(root: &Path, plan: &Value) -> String {
    let binary_sha256 = plan
        .get("binarySha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if binary_sha256.is_empty() || !root.join("packages/tofu-db/Cargo.toml").is_file() {
        return String::new();
    }
    let contract = match storage_contract_sha256(&root) {
        Ok(c) => c,
        Err(exc) => {
            return format!("the storage contract of this source could not be read: {exc}");
        }
    };
    let mut bound: Option<String> = None;
    let binary_raw = plan.get("binary").and_then(Value::as_str).unwrap_or("");
    let binary_path = Path::new(binary_raw);
    if binary_path.file_name().is_some() {
        let resolved_binary = realpath_non_strict(binary_path);
        if resolved_binary.starts_with(managed_engine_root(&root)) {
            let receipt = deployment_receipt(&resolved_binary);
            let receipt_contract = receipt.str_of("storage_contract_sha256");
            if receipt.str_of("binary_sha256") == binary_sha256 && is_sha256(receipt_contract) {
                bound = Some(receipt_contract.to_owned());
            }
        }
    }
    if bound.is_none()
        && certification::record_for_binary(&root, binary_sha256, &contract).is_some()
    {
        bound = Some(contract.clone());
    }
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

/// Exact port of `NativeStorageService.retain_known_good`.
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
    if digest.is_empty() || binary_str.is_empty() {
        return Ok(Object::new());
    }
    if !retention_refusal(project, plan_val).is_empty() {
        return Ok(Object::new());
    }
    let contract = storage_contract_sha256(project)?;
    if contract.is_empty() {
        return Ok(Object::new());
    }
    let binary = Path::new(binary_str);
    let binary_name = binary
        .file_name()
        .ok_or_else(|| format!("invalid engine binary path: {binary_str}"))?;
    let root = project.join("data").join("native-storage-known-good");
    let target = root.join(digest);
    let copy = target.join(binary_name);
    if !copy.is_file() {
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
            if let Some(parent) = binary.parent() {
                let lib = parent.join("libtofu_db.so");
                if lib.is_file() {
                    copy2(&lib, &staging.join("libtofu_db.so")).map_err(|e| e.to_string())?;
                }
            }
            let copied_sha = sha256_file(&staged_bin).map_err(|e| e.to_string())?;
            if copied_sha != digest {
                return Err(format!(
                    "{} changed while it was copied; not retained",
                    binary.display()
                ));
            }
            let _ = fs::remove_dir_all(&target);
            fs::rename(&staging, &target).map_err(|e| e.to_string())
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
    out.insert("binary".into(), json!(binary_str));
    out.insert("copy".into(), json!(copy.to_string_lossy()));
    out.insert("storageContractSha256".into(), json!(contract));
    Ok(out)
}

fn utc_iso8601(epoch: f64, with_micros: bool) -> String {
    let seconds = epoch.floor() as libc::time_t;
    let micros = (((epoch - epoch.floor()) * 1_000_000.0).floor() as u32).min(999_999);
    // SAFETY: zeroed tm is valid out-parameter for gmtime_r.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers.
    unsafe {
        libc::gmtime_r(&seconds, &mut tm);
    }
    if with_micros {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            micros
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    }
}

fn fsync_dir(directory: &Path) {
    if let Ok(file) = File::open(directory) {
        let _ = file.sync_all();
    }
}

fn atomic_write_bytes(path: &Path, content: &[u8], mode: Option<u32>) -> Result<(), String> {
    let parent = path.parent().unwrap_or(Path::new("."));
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
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        if let Some(m) = mode {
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

fn atomic_install_file(source: &Path, dest: &Path, mode: u32) -> Result<(), String> {
    let parent = dest.parent().unwrap_or(Path::new("."));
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
        let mut reader = File::open(source)?;
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        writer.flush()?;
        writer.sync_all()?;
        drop(writer);
        fs::set_permissions(&temporary, fs::Permissions::from_mode(mode))?;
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

/// Attest a sibling `libtofu_db.so` inside the current process (called by
/// `tofu-manager probe-library <path>` so the parent manager never loads a
/// candidate `.so` into its own address space).
pub fn probe_library_attestation(library: &Path) -> Result<String, String> {
    let raw = CString::new(library.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: dlopen loads a dynamic library; called only from an isolated probe child.
    let handle = unsafe { libc::dlopen(raw.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: dlerror returns a static/thread-local C string or null.
        let msg = unsafe {
            let ptr = libc::dlerror();
            if ptr.is_null() {
                "dlopen failed".to_owned()
            } else {
                std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };
        return Err(msg);
    }
    let sym_id = CString::new("tofudb_embed_source_sha256").unwrap();
    let sym_alloc = CString::new("tofudb_embed_allocator_kind").unwrap();
    // SAFETY: handle is valid non-null dlopen handle.
    let id_ptr = unsafe { libc::dlsym(handle, sym_id.as_ptr()) };
    let alloc_ptr = unsafe { libc::dlsym(handle, sym_alloc.as_ptr()) };
    if id_ptr.is_null() || alloc_ptr.is_null() {
        unsafe { libc::dlclose(handle) };
        return Err("missing embedded library identity symbols".into());
    }
    type IdentityFn = unsafe extern "C" fn(*mut u8, libc::size_t) -> libc::ssize_t;
    type AllocatorFn = unsafe extern "C" fn() -> u32;
    // SAFETY: symbols match packages/tofu-db/src/embed_ffi.rs C ABI.
    let identity_fn: IdentityFn = unsafe { std::mem::transmute(id_ptr) };
    let allocator_fn: AllocatorFn = unsafe { std::mem::transmute(alloc_ptr) };
    let mut buf = [0u8; 65];
    let size = unsafe { identity_fn(buf.as_mut_ptr(), buf.len()) };
    let allocator = unsafe { allocator_fn() };
    unsafe { libc::dlclose(handle) };
    if size != 64 {
        return Ok("invalid".into());
    }
    let sha = std::str::from_utf8(&buf[..64]).map_err(|e| e.to_string())?;
    Ok(format!("{sha}:{allocator}"))
}

/// Private subprocess entry used by the manager and the unified CLI.
pub fn run_library_probe(args: &[String]) -> i32 {
    let [path] = args else {
        eprintln!("usage: probe-library PATH");
        return 2;
    };
    match probe_library_attestation(Path::new(path)) {
        Ok(identity) => {
            println!("{identity}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn verify_library_source(binary: &Path, expected: &str) -> Result<(), String> {
    let library = binary
        .parent()
        .unwrap_or(Path::new("."))
        .join("libtofu_db.so");
    if !library.is_file() {
        return Err("The candidate embedded library is missing; publication was cancelled.".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let env = process_environment();
    let reported = child::run(Spec {
        argv: vec![
            exe.to_string_lossy().into_owned(),
            "probe-library".into(),
            library.to_string_lossy().into_owned(),
        ],
        cwd: library.parent().unwrap_or(Path::new("/")),
        environment: &env,
        timeout: SMOKE_TIMEOUT_SECS,
        progress: None,
        termination_grace: 2.0,
        failure_subject: "Embedded library attestation",
        stdin: None,
    })
    .map_err(|err| {
        format!("The candidate embedded library could not be attested; publication was cancelled. {err}")
    })?
    .stdout;

    let Some((actual_source, allocator)) = reported.trim().split_once(':') else {
        return Err(
            "The candidate embedded library returned invalid build metadata; publication was cancelled."
                .into(),
        );
    };
    if !is_sha256(actual_source) || !allocator.chars().all(|c| c.is_ascii_digit()) {
        return Err(
            "The candidate embedded library returned invalid build metadata; publication was cancelled."
                .into(),
        );
    }
    if actual_source != expected {
        return Err(format!(
            "The candidate embedded library source identity differs from the binary (expected {expected}, got {actual_source}); publication was cancelled."
        ));
    }
    let selected_allocator = if cfg!(target_os = "linux") { "1" } else { "0" };
    if allocator != selected_allocator {
        return Err(format!(
            "The candidate embedded library allocator is incompatible (expected {selected_allocator}, got {allocator}); publication was cancelled."
        ));
    }
    Ok(())
}

/// Smoke-check a candidate engine binary with a no-arg run (any exit code is
/// accepted as long as stdout+stderr identifies it as `tofu-db` within 10s).
fn smoke_check_candidate(candidate: &Path) -> Result<(), String> {
    let mut command = Command::new(candidate);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe in pre_exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("candidate cannot execute: {err}"))?;
    let deadline = Deadline::after(SMOKE_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if deadline.expired() {
                    let pid = child.id() as libc::pid_t;
                    unsafe {
                        libc::killpg(pid, libc::SIGKILL);
                    }
                    let _ = child.wait();
                    return Err(format!(
                        "candidate did not terminate within {SMOKE_TIMEOUT_SECS}s on a no-arg run"
                    ));
                }
                sleep(0.02);
            }
            Err(err) => return Err(format!("candidate cannot execute: {err}")),
        }
    };
    let mut combined = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut combined);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut combined);
    }
    if !combined.windows(b"tofu-db".len()).any(|w| w == b"tofu-db") {
        let code = status.code().unwrap_or(-1);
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

fn store_features_data_dir(project: &Path) -> PathBuf {
    let in_tree = project.join("data");
    if in_tree.is_dir() {
        return in_tree;
    }
    datapaths::runtime_base(project, &process_environment()).join("data")
}

fn build_identity_json(binary: &Path) -> Result<Object, String> {
    let env = process_environment();
    let output = child::run(Spec {
        argv: vec![binary.to_string_lossy().into_owned(), "--build-info".into()],
        cwd: binary.parent().unwrap_or(Path::new("/")),
        environment: &env,
        timeout: SMOKE_TIMEOUT_SECS,
        progress: None,
        termination_grace: 5.0,
        failure_subject: "Storage engine preparation",
        stdin: None,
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
    let _ = fs::create_dir_all(&log_dir);
    let audit_path = log_dir.join("audit.log");
    let mut map = details.as_object().cloned().unwrap_or_default();
    let ts = utc_iso8601(now(), true).replace("+00:00", "Z");
    map.insert("timestamp".into(), json!(ts));
    map.insert("event".into(), json!(event));
    if let Ok(mut line) = serde_json::to_string(&Value::Object(map)) {
        line.push('\n');
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(audit_path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Exact port of `serverctl_pkg/store_features.py::require_readable`.
pub fn store_features_require_readable(
    project: &Path,
    binary: &Path,
    door: &str,
) -> Result<(), String> {
    let (build_info_key, declared) = declared_store_features();
    if declared.is_empty() {
        return Ok(());
    }
    let data_dir = store_features_data_dir(project);
    let mut used: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (feature, marker) in &declared {
        for store in BLOCK_STORE_ROOTS {
            let path = data_dir.join(store).join(marker);
            if fs::symlink_metadata(&path).is_ok() {
                used.entry(feature.clone())
                    .or_default()
                    .push(path.to_string_lossy().into_owned());
            }
        }
    }
    if used.is_empty() {
        return Ok(());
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
        return Ok(());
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

/// Exact port of `scripts/deploy_tofudb_engine.py::deploy` as invoked by
/// `NativeStorageService.deploy_engine`.
pub fn deploy_engine(
    project: &Path,
    copy: &Path,
    dest_input: &Path,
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

    store_features_require_readable(project, &candidate, "engine publication")?;

    if !candidate.is_file() {
        return Err(format!("candidate {} is not a file", candidate.display()));
    }
    let cand_c = CString::new(candidate.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: valid NUL-terminated path.
    if unsafe { libc::access(cand_c.as_ptr(), libc::X_OK) } != 0 {
        return Err(format!(
            "candidate {} is not executable",
            candidate.display()
        ));
    }
    let size = fs::metadata(&candidate).map_err(|e| e.to_string())?.len();
    if size > MAX_ENGINE_BYTES {
        return Err(format!(
            "candidate {} exceeds the {MAX_ENGINE_BYTES}-byte pin verification budget",
            candidate.display()
        ));
    }
    smoke_check_candidate(&candidate)?;
    if candidate.with_file_name("libtofu_db.so").is_file() {
        let source_sha = certification::build_source_identity(&candidate)
            .map_err(|e| format!("candidate embedded engine pair is invalid: {e}"))?;
        verify_library_source(&candidate, &source_sha)
            .map_err(|e| format!("candidate embedded engine pair is invalid: {e}"))?;
    }
    let digest = sha256_file(&candidate).map_err(|e| e.to_string())?;
    let same_file = candidate == dest;
    let previous = read_previous_pin(&dest);
    let now_iso = utc_iso8601(now(), true);
    let today: String = now_iso[..10].replace('-', "");
    let env_file = project.join(".env");

    let dest_parent = dest.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dest_parent).map_err(|e| e.to_string())?;

    if !same_file {
        if dest.exists() {
            let bak = backup_path(&dest, &today);
            copy2(&dest, &bak).map_err(|e| e.to_string())?;
        }
        atomic_install_file(&candidate, &dest, INSTALLED_ARTIFACT_MODE)?;
        let cdylib = candidate.with_file_name("libtofu_db.so");
        let lib_dest = dest_parent.join("libtofu_db.so");
        if cdylib.is_file() {
            atomic_install_file(&cdylib, &lib_dest, INSTALLED_ARTIFACT_MODE)?;
        } else if lib_dest.exists() {
            let bak = backup_path(&lib_dest, &today);
            fs::rename(&lib_dest, &bak).map_err(|e| e.to_string())?;
        }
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
        if prev != &digest || !fields.contains_key("previous_binary_sha256") {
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
    let lib_dest = dest_parent.join("libtofu_db.so");
    if lib_dest.is_file() {
        if let Ok(lib_sha) = sha256_file(&lib_dest) {
            fields.insert("library_sha256".into(), json!(lib_sha));
        }
    }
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
            updates.insert(ENV_PIN_KEY.to_owned(), digest.clone());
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
    if sidecar_text.split_whitespace().next() != Some(digest.as_str()) {
        return Err(format!(
            "postcondition failed: sidecar {} does not pin {digest}",
            sidecar.display()
        ));
    }
    if env_synced {
        let declared = envpolicy::read_dotenv(&env_file)
            .ok()
            .and_then(|v| v.get(ENV_PIN_KEY).cloned());
        if declared.as_deref() != Some(digest.as_str()) {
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
) -> Result<String, String> {
    let current = storage_record.obj_of("plan");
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
    let dest_str = if !current.str_of("binary").is_empty() {
        current.str_of("binary")
    } else {
        known_good.str_of("binary")
    };
    let failed = current_sha;
    let short_failed: String = failed.chars().take(12).collect();
    let short_digest: String = digest.chars().take(12).collect();
    let note = format!("automatic rollback from {short_failed}, whose first start never served");
    deploy_engine(project, copy, Path::new(dest_str), &contract, &note)?;
    Ok(format!(
        "storage engine rolled back from {short_failed} to the last known-good {short_digest}"
    ))
}

// ── Source-bound engine preparation ────────────────────────────────────

pub fn managed_engine_root(root: &Path) -> PathBuf {
    let unified = root.join(MANAGED_ENGINE_ROOT);
    let legacy = root.join(LEGACY_MANAGED_ENGINE_ROOT);
    if unified.join("release/tofu-db").is_file() || !legacy.join("release/tofu-db").is_file() {
        unified
    } else {
        legacy
    }
}

pub fn managed_engine_destination(root: &Path, environment: &Env) -> PathBuf {
    let raw = environment
        .get("TOFUDB_BIN")
        .filter(|v| !v.is_empty())
        .map(String::as_str);
    let path = match raw {
        Some(custom) => expanduser(custom),
        None => managed_engine_root(root).join("release/tofu-db"),
    };
    realpath_non_strict(&path)
}

fn try_gate_lock_nonblocking(root: &Path) -> Result<Option<FlockLease>, String> {
    let lock_path = root.join(CERTIFICATION_GATE_LOCK);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| e.to_string())?;
    // SAFETY: file descriptor is open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            return Ok(None);
        }
        return Err(err.to_string());
    }
    Ok(Some(FlockLease::from_owned(OwnedFd::from(file))))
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
    let decision_id: String = decision[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Some(json!({
        "decisionId": decision_id,
        "operator": "owner-policy",
        "reason": "engine certification disabled; rebuild changed engine source",
    })))
}

fn pinned_engine_digest(binary: &Path, environment: &Env) -> Result<String, String> {
    let digest = sha256_file(binary).map_err(|error| error.to_string())?;
    let pin = environment
        .get(ENV_PIN_KEY)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .or_else(|| read_previous_pin(binary));
    if pin.as_ref().is_some_and(|pin| pin != &digest) {
        return Err(format!(
            "Storage engine {} does not match its SHA-256 pin.",
            binary.display()
        ));
    }
    Ok(digest)
}

fn installed_engine_identity(
    binary: &Path,
    environment: &Env,
    embedded: bool,
) -> Result<(String, String), String> {
    let source = certification::build_source_identity(binary)?;
    let digest = pinned_engine_digest(binary, environment)?;
    if embedded {
        verify_library_source(binary, &source)?;
    }
    Ok((source, digest))
}

/// Prepare the selected TofuDB artifact before the lifecycle manager drains the
/// serving worker. Only an existing verified record can certify a deployment.
pub fn prepare_managed_engine(
    project: &Path,
    environment: &Env,
    explicit_override: Option<&Value>,
    build: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<Value, String> {
    let project = &fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let binary = managed_engine_destination(project, environment);
    let embedded = environment
        .get("TOFUDB_TRANSPORT")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("embedded"));
    let Some(source) = source_fingerprint(project)? else {
        // Without a checkout-owned engine source there is no source identity to
        // compare; a configured external engine stays under its owner's path,
        // but its configured pin still has to match its bytes.
        if binary.starts_with(managed_engine_root(project)) {
            installed_engine_identity(&binary, environment, embedded)?;
            store_features_require_readable(project, &binary, "restart preparation")?;
        } else {
            pinned_engine_digest(&binary, environment)?;
        }
        return Ok(json!({"decision": "current"}));
    };
    let contract = storage_contract_sha256(project)?;
    let _gate = try_gate_lock_nonblocking(project)?
        .ok_or("another storage engine preparation is in progress")?;
    let installed = installed_engine_identity(&binary, environment, embedded);
    let previous_config = envpolicy::read_dotenv(&project.join(".env"))?;
    let require_unchanged_inputs = || -> Result<(), String> {
        if source_fingerprint(project)?.as_deref() != Some(&source)
            || storage_contract_sha256(project)? != contract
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
    if let Ok((actual, digest)) = &installed {
        let receipt = deployment_receipt(&binary);
        let binding = receipt.str_of("storage_contract_sha256");
        if actual == &source && (binding.is_empty() || binding == contract) {
            store_features_require_readable(project, &binary, "restart preparation")?;
            let certified = certification::passing_record(project, &source, &contract)
                .is_ok_and(|record| &record.binary_sha256 == digest);
            return Ok(json!({
                "decision": "current", "headSourceSha256": source, "certified": certified,
                "message": "The installed storage engine matches the checkout source.",
            }));
        }
    }

    let record = certification::passing_record(project, &source, &contract);
    let manages_destination = binary.starts_with(managed_engine_root(project))
        && !binary.starts_with(realpath_non_strict(&certification::certifications_root(
            project,
        )))
        && !binary.starts_with(realpath_non_strict(
            &project.join(ENGINE_PREPARATION_TARGET),
        ));
    if manages_destination {
        if let Ok(record) = &record {
            if embedded && record.library_sha256.is_none() {
                return Err(
                    "The selected embedded storage transport requires a certified engine library."
                        .into(),
                );
            }
            require_unchanged_inputs()?;
            deploy_engine(
                project,
                &record.binary,
                &binary,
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
            if embedded {
                verify_library_source(&candidate, &source)?;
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
            deploy_engine(project, &candidate, &binary, &contract, &note)?;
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
        Ok((_, digest)) => {
            retention_refusal(project, &json!({"binary": binary, "binarySha256": digest}))
        }
        Err(error) => error.clone(),
    };
    if compatible.is_empty() {
        store_features_require_readable(project, &binary, "restart preparation")?;
        return Ok(json!({
            "decision": "kept", "headSourceSha256": source, "headStorageContractSha256": contract,
            "message": "The installed storage engine is bound to this storage contract.",
        }));
    }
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

#[cfg(test)]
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
        let decision = prepare_managed_engine(&root, &env, None, || Ok(candidate)).unwrap();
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
    fn a_source_change_during_the_build_preserves_the_installed_engine() {
        let root = temp("engine-build-drift");
        let installed = make_mini_project(&root);
        let previous_digest = sha256_file(&installed).unwrap();
        let env = Env::from([("TOFUDB_ENGINE_CERTIFICATION".into(), "off".into())]);
        let error = prepare_managed_engine(&root, &env, None, || {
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
        let result = prepare_managed_engine(&root, &env, None, || {
            panic!("certification artifacts are not managed build destinations");
        })
        .unwrap();
        assert_eq!(result["decision"], "refused");
        let _ = fs::remove_dir_all(root);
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
    fn retain_and_restore_known_good_round_trip_and_sync_env_pin() {
        let root = temp("known-good");
        let engine = make_mini_project(&root);
        let good = sha256_file(&engine).unwrap();
        fs::write(
            root.join(".env"),
            format!("TOFUDB_EXPECTED_SHA256={good}\n"),
        )
        .unwrap();

        let ready_record = serde_json::from_value::<Object>(json!({
            "state": "ready",
            "plan": {"binary": engine.to_string_lossy(), "binarySha256": good},
        }))
        .unwrap();
        let retained = retain_known_good(&root, &ready_record).unwrap();
        assert_eq!(retained.str_of("binarySha256"), good);
        assert!(Path::new(retained.str_of("copy")).is_file());

        // Replace deployed engine with a "bad" engine.
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&engine, "#!/bin/sh\necho tofu-db bad\n").unwrap();
        let bad = sha256_file(&engine).unwrap();
        assert_ne!(bad, good);

        let failed_record = serde_json::from_value::<Object>(json!({
            "state": "failed",
            "plan": {"binary": engine.to_string_lossy(), "binarySha256": bad},
        }))
        .unwrap();
        let action = restore_known_good(&root, &failed_record, &retained).unwrap();
        assert!(
            action.contains(&format!("rolled back from {}", &bad[..12])),
            "{action}"
        );
        assert!(action.contains(&good[..12]), "{action}");
        assert_eq!(sha256_file(&engine).unwrap(), good);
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
    fn store_features_refuses_engine_missing_marker_feature() {
        let root = temp("store-features");
        let engine = make_mini_project(&root);
        fs::create_dir_all(root.join("data/tofudb-authority/blocks-overflow")).unwrap();
        let source = "a".repeat(64);
        fs::write(
            &engine,
            format!("#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"),
        )
        .unwrap();
        let err = store_features_require_readable(&root, &engine, "engine publication")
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
        assert!(store_features_require_readable(&root, &engine, "engine publication").is_ok());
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
}
