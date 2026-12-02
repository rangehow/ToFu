//! Pure-Rust implementation of `serverctl_pkg/runtime_replica.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    atomic_write_bytes, bool_field, is_executable_file, is_within, lexical_normalize, map_io_err,
    opt_str_field, relpath, resolve_non_strict, sha256_bytes, str_field, str_map_field,
    str_vec_field, to_sorted_json_string, unix_now_ns, unix_now_secs,
};

#[cfg(unix)]
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt, PermissionsExt};

pub const OP_NAMES: &[&str] = &[
    "serverctl_rr_manifest",
    "serverctl_rr_replica_origin",
    "serverctl_rr_serves_environment",
    "serverctl_rr_authoritative_interpreter",
    "serverctl_rr_source_package_directories",
    "serverctl_rr_parse_describe_report",
    "serverctl_rr_fingerprint",
    "serverctl_rr_registry_path",
    "serverctl_rr_write_json",
    "serverctl_rr_live_generation",
    "serverctl_rr_reject_generation",
    "serverctl_rr_fresh_generation",
    "serverctl_rr_build_admissible",
    "serverctl_rr_mapped_generations",
    "serverctl_rr_remove_tree",
    "serverctl_rr_scan_gc",
    "serverctl_rr_remove_generation_files",
    "serverctl_rr_scan_idle_registries",
    "serverctl_rr_inventory",
    "serverctl_rr_copy_tree",
    "serverctl_rr_freeze",
    "serverctl_rr_verify_check",
    "serverctl_rr_publish_generation",
    "serverctl_rr_select_status_build",
    "serverctl_rr_clean_env",
    "serverctl_rr_probe_describe",
    "serverctl_rr_probe_verify",
    "serverctl_rr_request_build_prep",
];

pub const SCHEMA: i64 = 1;
pub const MANIFEST_NAME: &str = ".tofu-replica.json";
pub const LEASE_NAME: &str = ".tofu-replica.lease";
pub const REJECTED_NAME: &str = ".tofu-replica.rejected";
pub const LIVE_NAME: &str = "live";
pub const STATUS_NAME: &str = "build-status.json";
pub const BUILDING_STATE: &str = "building";
pub const UNSUPPORTED_STATE: &str = "unsupported";
pub const REJECTIONS_BEFORE_UNSUPPORTED: i64 = 3;
pub const FAILURE_BACKOFF_SECONDS: f64 = 1800.0;
pub const MAX_FAILURE_BACKOFF_SECONDS: f64 = 24.0 * 3600.0;
pub const IDLE_REGISTRY_SECONDS: f64 = 30.0 * 24.0 * 3600.0;
pub const COPY_THREADS: usize = 16;

const SYSTEM_PREFIXES: &[&str] = &["/", "/usr", "/usr/local", "/opt", "/bin", "/sbin"];
const DETERMINISTIC_ERRORS: &[&str] = &[
    "replica-prefix-mismatch",
    "replica-base-mismatch",
    "replica-modules-missing",
    "replica-maps-source-files",
    "package-listing-mismatch",
];

#[derive(Debug, Clone)]
pub struct EnvDesc {
    pub prefix: String,
    pub base_prefix: String,
    pub python: String,
    pub purelib: String,
    pub platlib: String,
    pub stdlib: String,
    pub cache_tag: String,
    pub base_python: String,
}

impl EnvDesc {
    pub fn kind(&self) -> &'static str {
        if self.prefix != self.base_prefix {
            "venv"
        } else {
            "prefix"
        }
    }

    pub fn from_json(v: &Value) -> OpsResult<Self> {
        Ok(Self {
            prefix: str_field(v, "prefix")?.to_owned(),
            base_prefix: str_field(v, "base_prefix")?.to_owned(),
            python: str_field(v, "python")?.to_owned(),
            purelib: str_field(v, "purelib")?.to_owned(),
            platlib: str_field(v, "platlib")?.to_owned(),
            stdlib: str_field(v, "stdlib")?.to_owned(),
            cache_tag: opt_str_field(v, "cache_tag").unwrap_or("").to_owned(),
            base_python: opt_str_field(v, "base_python").unwrap_or("").to_owned(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "prefix": self.prefix,
            "base_prefix": self.base_prefix,
            "python": self.python,
            "purelib": self.purelib,
            "platlib": self.platlib,
            "stdlib": self.stdlib,
            "cache_tag": self.cache_tag,
            "base_python": self.base_python,
        })
    }
}

fn read_json_obj(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    if val.is_object() {
        Some(val)
    } else {
        None
    }
}

fn read_manifest(generation: &Path) -> Option<Value> {
    let manifest = read_json_obj(&generation.join(MANIFEST_NAME))?;
    if manifest.get("schema").and_then(Value::as_i64) == Some(SCHEMA) {
        Some(manifest)
    } else {
        None
    }
}

fn write_json_fsync(path: &Path, value: &Value) -> OpsResult<()> {
    let encoded = to_sorted_json_string(value, None)?;
    atomic_write_bytes(path, encoded.as_bytes(), None, true)
}

fn replica_origin(prefix: &str) -> Option<String> {
    let real = resolve_non_strict(Path::new(prefix));
    let manifest = read_manifest(&real)?;
    let origin = manifest.get("sourcePrefix").and_then(Value::as_str)?;
    if origin.is_empty() {
        None
    } else {
        Some(origin.to_owned())
    }
}

fn serves_environment(prefix: &str, environment_prefix: &str) -> bool {
    if prefix.is_empty() || environment_prefix.is_empty() {
        return false;
    }
    let target = resolve_non_strict(Path::new(environment_prefix))
        .to_string_lossy()
        .into_owned();
    let real_prefix = resolve_non_strict(Path::new(prefix))
        .to_string_lossy()
        .into_owned();
    real_prefix == target || replica_origin(prefix).as_deref() == Some(target.as_str())
}

fn authoritative_interpreter(candidate: &str) -> String {
    if candidate.is_empty() {
        return String::new();
    }
    let abs = if Path::new(candidate).is_absolute() {
        PathBuf::from(candidate)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(candidate)
    };
    let dir_raw = abs.parent().unwrap_or_else(|| Path::new("/"));
    let directory = resolve_non_strict(dir_raw);
    let parent_dir = directory
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| directory.clone());
    for gen_dir in [directory, parent_dir] {
        let Some(manifest) = read_manifest(&gen_dir) else {
            continue;
        };
        if let Some(source) = manifest.get("sourcePython").and_then(Value::as_str) {
            if Path::new(source).is_absolute() && is_executable_file(Path::new(source)) {
                return source.to_owned();
            }
        }
        break;
    }
    candidate.to_owned()
}

fn source_package_directories(prefix: &str) -> Vec<String> {
    let real = resolve_non_strict(Path::new(prefix));
    let Some(manifest) = read_manifest(&real) else {
        return Vec::new();
    };
    let source = manifest
        .get("sourcePrefix")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for key in ["purelib", "platlib"] {
        if let Some(rel) = manifest.get(key).and_then(Value::as_str) {
            let joined = Path::new(source).join(rel).to_string_lossy().into_owned();
            if seen.insert(joined.clone()) {
                out.push(joined);
            }
        }
    }
    out
}

fn parse_describe_report(python: &str, report: &Value) -> Option<EnvDesc> {
    let prefix_raw = report.get("prefix")?.as_str()?;
    let base_prefix_raw = report.get("base_prefix")?.as_str()?;
    let exec_raw = report
        .get("executable")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(python);
    let base_exec = report
        .get("base_executable")
        .and_then(Value::as_str)
        .unwrap_or("");
    let purelib_raw = report.get("purelib")?.as_str()?;
    let platlib_raw = report.get("platlib")?.as_str()?;
    let stdlib_raw = report.get("stdlib")?.as_str()?;
    let cache_tag = report
        .get("cache_tag")
        .and_then(Value::as_str)
        .unwrap_or("");

    let prefix = resolve_non_strict(Path::new(prefix_raw))
        .to_string_lossy()
        .into_owned();
    let base_prefix = resolve_non_strict(Path::new(base_prefix_raw))
        .to_string_lossy()
        .into_owned();
    let executable = lexical_normalize(&if Path::new(exec_raw).is_absolute() {
        PathBuf::from(exec_raw)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(exec_raw)
    });
    let purelib = resolve_non_strict(Path::new(purelib_raw))
        .to_string_lossy()
        .into_owned();
    let platlib = resolve_non_strict(Path::new(platlib_raw))
        .to_string_lossy()
        .into_owned();
    let stdlib = resolve_non_strict(Path::new(stdlib_raw))
        .to_string_lossy()
        .into_owned();

    let invoked_parent = resolve_non_strict(executable.parent()?)
        .to_string_lossy()
        .into_owned();
    if SYSTEM_PREFIXES.contains(&prefix.as_str())
        || !is_within(&invoked_parent, &prefix)
        || !is_within(&purelib, &prefix)
        || !is_within(&platlib, &prefix)
        || !is_within(&stdlib, &base_prefix)
    {
        return None;
    }
    let rel_parent = relpath(Path::new(&invoked_parent), Path::new(&prefix));
    let exe_name = executable.file_name()?.to_string_lossy();
    let rel_python = if rel_parent == "." {
        exe_name.into_owned()
    } else {
        format!("{rel_parent}/{exe_name}")
    };
    let base_python = if prefix != base_prefix && !base_exec.is_empty() {
        lexical_normalize(&if Path::new(base_exec).is_absolute() {
            PathBuf::from(base_exec)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("/"))
                .join(base_exec)
        })
        .to_string_lossy()
        .into_owned()
    } else {
        String::new()
    };

    Some(EnvDesc {
        prefix: prefix.clone(),
        base_prefix: base_prefix.clone(),
        python: rel_python,
        purelib: relpath(Path::new(&purelib), Path::new(&prefix)),
        platlib: relpath(Path::new(&platlib), Path::new(&prefix)),
        stdlib: relpath(Path::new(&stdlib), Path::new(&base_prefix)),
        cache_tag: cache_tag.to_owned(),
        base_python,
    })
}

fn excluded_top_level(prefix: &Path) -> BTreeSet<&'static str> {
    if prefix.join("condabin").is_dir() {
        ["envs", "pkgs"].into_iter().collect()
    } else {
        BTreeSet::new()
    }
}

fn fingerprint_directories(env: &EnvDesc) -> Vec<PathBuf> {
    let prefix = Path::new(&env.prefix);
    let mut dirs = vec![
        prefix.to_path_buf(),
        prefix.join("bin"),
        prefix.join("lib"),
        prefix.join(&env.purelib),
        prefix.join(&env.platlib),
    ];
    if env.kind() == "prefix" {
        let stdlib = prefix.join(&env.stdlib);
        dirs.push(stdlib.clone());
        dirs.push(stdlib.join("lib-dynload"));
        dirs.push(prefix.join("conda-meta"));
    }
    let mut unique: BTreeSet<String> = BTreeSet::new();
    for d in dirs {
        if d.is_dir() {
            unique.insert(d.to_string_lossy().into_owned());
        }
    }
    unique.into_iter().map(PathBuf::from).collect()
}

#[cfg(unix)]
fn mtime_ns(meta: &fs::Metadata) -> i128 {
    (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)
}

#[cfg(not(unix))]
fn mtime_ns(meta: &fs::Metadata) -> i128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn py_json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned())
}

pub fn fingerprint(env: &EnvDesc) -> Option<String> {
    let mut hasher = Sha256::new();
    // Match Python's `json.dumps([...])` default ", " separator byte-for-byte.
    let header_json = format!(
        "[{}, {}, {}, {}, {}, {}, {}]",
        SCHEMA,
        py_json_str(env.kind()),
        py_json_str(&env.python),
        py_json_str(&env.cache_tag),
        py_json_str(&env.purelib),
        py_json_str(&env.platlib),
        py_json_str(&env.stdlib),
    );
    hasher.update(header_json.as_bytes());

    let prefix = Path::new(&env.prefix);
    let pure_dir = prefix.join(&env.purelib).to_string_lossy().into_owned();
    let plat_dir = prefix.join(&env.platlib).to_string_lossy().into_owned();

    if env.kind() == "venv" {
        let cfg = fs::read(prefix.join("pyvenv.cfg")).ok()?;
        hasher.update(&cfg);
    }
    let excluded = excluded_top_level(prefix);
    for dir in fingerprint_directories(env) {
        let dir_str = dir.to_string_lossy().into_owned();
        let packages = dir_str == pure_dir || dir_str == plat_dir;
        let mut header = relpath(&dir, prefix);
        if !packages {
            let meta = fs::metadata(&dir).ok()?;
            header.push(':');
            header.push_str(&mtime_ns(&meta).to_string());
        }
        hasher.update(b"\0D");
        hasher.update(header.as_bytes());
        let mut rows: Vec<String> = Vec::new();
        let entries = fs::read_dir(&dir).ok()?;
        for entry_res in entries {
            let entry = entry_res.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "__pycache__" || (dir == prefix && excluded.contains(name.as_str())) {
                continue;
            }
            let ft = entry.file_type().ok()?;
            let mut row = if ft.is_symlink() {
                format!("{name}\0l")
            } else if ft.is_dir() {
                format!("{name}\0d")
            } else {
                format!("{name}\0f")
            };
            if packages
                && (name.ends_with(".dist-info")
                    || name.ends_with(".egg-info")
                    || name.ends_with(".pth"))
            {
                let meta = fs::symlink_metadata(entry.path()).ok()?;
                row.push_str(&format!("\0{}:{}", meta.len(), mtime_ns(&meta)));
            }
            rows.push(row);
        }
        rows.sort();
        for row in rows {
            hasher.update(b"\0");
            hasher.update(row.as_bytes());
        }
    }
    Some(hex::encode(hasher.finalize()))
}

pub fn registry_path(root: &str, source_prefix: &str) -> PathBuf {
    let real = resolve_non_strict(Path::new(source_prefix))
        .to_string_lossy()
        .into_owned();
    let key = &sha256_bytes(real.as_bytes())[..16];
    let base = Path::new(&real)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let label = if cleaned.is_empty() {
        "env".to_owned()
    } else {
        cleaned
    };
    Path::new(root).join(format!("{label}-{key}"))
}

fn live_generation(registry: &Path) -> Option<PathBuf> {
    let target = fs::read_link(registry.join(LIVE_NAME)).ok()?;
    let target_str = target.to_string_lossy();
    if target_str.contains('/') || !target_str.starts_with("g-") {
        return None;
    }
    Some(registry.join(target))
}

fn as_i64(val: Option<&Value>, default: i64) -> i64 {
    val.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    })
    .unwrap_or(default)
}

fn carried_rejections(previous: &Value, digest: &str) -> i64 {
    if previous.get("fingerprint").and_then(Value::as_str) == Some(digest) {
        as_i64(previous.get("rejections"), 0)
    } else {
        0
    }
}

fn reject_generation(generation: &Path, reason: &str, now: f64) {
    let manifest = read_manifest(generation);
    let clipped: String = reason.chars().take(500).collect();
    let _ = write_json_fsync(
        &generation.join(REJECTED_NAME),
        &json!({"reason": clipped, "rejectedAt": now}),
    );
    if let Some(m) = manifest {
        let digest = m.get("fingerprint").and_then(Value::as_str).unwrap_or("");
        if let Some(parent) = generation.parent() {
            let previous = read_json_obj(&parent.join(STATUS_NAME)).unwrap_or_else(|| json!({}));
            let rejections = 1 + carried_rejections(&previous, digest);
            let state = if rejections < REJECTIONS_BEFORE_UNSUPPORTED {
                "rejected"
            } else {
                UNSUPPORTED_STATE
            };
            let _ = write_json_fsync(
                &parent.join(STATUS_NAME),
                &json!({
                    "state": state,
                    "fingerprint": digest,
                    "sourcePrefix": m.get("sourcePrefix").cloned().unwrap_or(Value::Null),
                    "error": clipped,
                    "finishedAt": now,
                    "rejections": rejections,
                }),
            );
        }
    }
}

fn fresh_generation(
    root: &str,
    env: &EnvDesc,
    digest: &str,
    base: Option<(&EnvDesc, &str)>,
) -> Option<PathBuf> {
    let reg = registry_path(root, &env.prefix);
    let generation = live_generation(&reg)?;
    let manifest = read_manifest(&generation)?;
    if manifest.get("fingerprint").and_then(Value::as_str) != Some(digest)
        || manifest.get("sourcePrefix").and_then(Value::as_str) != Some(env.prefix.as_str())
        || generation.join(REJECTED_NAME).exists()
        || !is_executable_file(&generation.join(&env.python))
    {
        return None;
    }
    if env.kind() == "venv" {
        let base_gen = base.and_then(|(b_env, b_dig)| fresh_generation(root, b_env, b_dig, None));
        let expected_base = base_gen
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let actual_base = manifest
            .get("baseGeneration")
            .and_then(Value::as_str)
            .unwrap_or("");
        if actual_base != expected_base {
            return None;
        }
    }
    Some(generation)
}

fn build_admissible(root: &str, env: &EnvDesc, digest: &str, now: f64) -> Value {
    let reg = registry_path(root, &env.prefix);
    let status = read_json_obj(&reg.join(STATUS_NAME)).unwrap_or_else(|| json!({}));
    if status.get("fingerprint").and_then(Value::as_str) != Some(digest) {
        return json!({"admissible": true});
    }
    let state = status.get("state").and_then(Value::as_str).unwrap_or("");
    if state == UNSUPPORTED_STATE {
        return json!({"admissible": false});
    }
    if state == "insufficient-space" {
        return json!({
            "need_space_check": true,
            "registry": reg.to_string_lossy().into_owned(),
            "copied_bytes": as_i64(status.get("copiedBytes"), 0),
            "copied_inodes": as_i64(status.get("copiedInodes"), 0),
        });
    }
    let (attempts, since_val) = match state {
        BUILDING_STATE => (
            as_i64(status.get("failures"), 0) + 1,
            status.get("startedAt"),
        ),
        "failed" => (as_i64(status.get("failures"), 1), status.get("finishedAt")),
        "rejected" => (
            as_i64(status.get("rejections"), 1),
            status.get("finishedAt"),
        ),
        _ => return json!({"admissible": true}),
    };
    let shift = (attempts.max(1) - 1).min(16) as u32;
    let backoff = MAX_FAILURE_BACKOFF_SECONDS.min(FAILURE_BACKOFF_SECONDS * (1u64 << shift) as f64);
    let since = since_val.and_then(Value::as_f64).unwrap_or(0.0);
    json!({"admissible": now - since >= backoff})
}

fn mapped_generations(root: &str) -> Vec<String> {
    let real = resolve_non_strict(Path::new(root))
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{}/", real.trim_end_matches('/'));
    let mut used: BTreeSet<String> = BTreeSet::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(bytes) = fs::read(format!("/proc/{name}/maps")) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let Some(pos) = line.find(&prefix) else {
                continue;
            };
            let rest = &line[pos + prefix.len()..];
            let mut parts = rest.splitn(3, '/');
            let (Some(reg_part), Some(gen_part)) = (parts.next(), parts.next()) else {
                continue;
            };
            if gen_part.starts_with("g-") {
                let gen_name = gen_part.split_whitespace().next().unwrap_or(gen_part);
                used.insert(format!("{prefix}{reg_part}/{gen_name}"));
            }
        }
    }
    used.into_iter().collect()
}

pub fn remove_tree_force(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fn make_writable_recursive(p: &Path) {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return;
            }
            if meta.file_type().is_dir() {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
                if let Ok(entries) = fs::read_dir(p) {
                    for entry in entries.flatten() {
                        make_writable_recursive(&entry.path());
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    make_writable_recursive(path);
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    } else {
        Ok(())
    }
}

fn list_generations(registry: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(registry) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ft = e.file_type().ok()?;
            if name.starts_with("g-") && ft.is_dir() && !ft.is_symlink() {
                Some(e.path())
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out
}

fn list_registries(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_dir() && !ft.is_symlink() {
                Some(e.path())
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out
}

fn scan_idle_registries(payload: &Value) -> OpsResult<Value> {
    let root_str = str_field(payload, "root")?;
    let everything = bool_field(payload, "everything", false);
    let crowded = bool_field(payload, "crowded", false);
    let kept: BTreeSet<PathBuf> = str_vec_field(payload, "keep")
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_now_secs);

    let root = Path::new(root_str);
    let mut actions: Vec<Value> = Vec::new();
    for reg in list_registries(root) {
        let mut retire = false;
        if !kept.contains(&reg) {
            let live = live_generation(&reg);
            let manifest = live.as_ref().and_then(|g| read_manifest(g));
            let source_prefix = manifest
                .as_ref()
                .and_then(|m| m.get("sourcePrefix"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let source_python = manifest
                .as_ref()
                .and_then(|m| m.get("sourcePython"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let lease_base = live.as_deref().unwrap_or(&reg);
            let last_used = fs::metadata(lease_base.join(LEASE_NAME))
                .or_else(|_| fs::metadata(&reg))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let orphaned = !source_prefix.is_empty()
                && Path::new(source_prefix).parent().is_some_and(Path::is_dir)
                && !Path::new(source_python).exists();
            let idle = now - last_used >= IDLE_REGISTRY_SECONDS;
            retire = everything || crowded || idle || orphaned;
        }
        let gens: Vec<String> = list_generations(&reg)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let live_str = live_generation(&reg).map(|p| p.to_string_lossy().into_owned());
        actions.push(json!({
            "registry": reg.to_string_lossy().into_owned(),
            "retire": retire,
            "live": live_str,
            "generations": gens,
        }));
    }
    Ok(json!({"registries": actions}))
}

#[derive(Debug, Default)]
struct InventoryData {
    directories: Vec<(PathBuf, u32)>,
    files: Vec<(PathBuf, u64, i128)>,
    links: Vec<PathBuf>,
    total_bytes: u64,
}

fn scan_inventory(prefix: &Path) -> OpsResult<InventoryData> {
    let root_meta = fs::metadata(prefix).map_err(|e| map_io_err(&e))?;
    #[cfg(unix)]
    let root_mode = root_meta.mode() & 0o7777;
    #[cfg(not(unix))]
    let root_mode = 0o755;

    let mut inv = InventoryData {
        directories: vec![(prefix.to_path_buf(), root_mode)],
        files: Vec::new(),
        links: Vec::new(),
        total_bytes: 0,
    };
    let top_excluded = excluded_top_level(prefix);
    let mut pending: Vec<(PathBuf, bool)> = vec![(prefix.to_path_buf(), true)];

    type DirScanBatch = (Vec<(PathBuf, u32)>, Vec<(PathBuf, u64, i128)>, Vec<PathBuf>);
    while !pending.is_empty() {
        let batch = std::mem::take(&mut pending);
        let workers = COPY_THREADS.min(batch.len()).max(1);
        let chunk_size = batch.len().div_ceil(workers);
        let results: Mutex<Vec<OpsResult<DirScanBatch>>> =
            Mutex::new(Vec::with_capacity(batch.len()));

        std::thread::scope(|s| {
            for chunk in batch.chunks(chunk_size) {
                let results_ref = &results;
                let excl_ref = &top_excluded;
                s.spawn(move || {
                    for (dir, is_top) in chunk {
                        let res = (|| -> OpsResult<_> {
                            let mut dirs = Vec::new();
                            let mut files = Vec::new();
                            let mut links = Vec::new();
                            for entry_res in fs::read_dir(dir).map_err(|e| map_io_err(&e))? {
                                let entry = entry_res.map_err(|e| map_io_err(&e))?;
                                let name = entry.file_name().to_string_lossy().into_owned();
                                if *is_top && excl_ref.contains(name.as_str()) {
                                    continue;
                                }
                                let p = entry.path();
                                let meta = fs::symlink_metadata(&p).map_err(|e| map_io_err(&e))?;
                                let ft = meta.file_type();
                                if ft.is_symlink() {
                                    links.push(p);
                                } else if ft.is_dir() {
                                    #[cfg(unix)]
                                    let mode = meta.mode() & 0o7777;
                                    #[cfg(not(unix))]
                                    let mode = 0o755;
                                    dirs.push((p, mode));
                                } else if ft.is_file() {
                                    files.push((p, meta.len(), mtime_ns(&meta)));
                                }
                            }
                            Ok((dirs, files, links))
                        })();
                        results_ref.lock().expect("lock").push(res);
                    }
                });
            }
        });

        for res in results.into_inner().expect("lock") {
            let (dirs, files, links) = res?;
            for (d, mode) in dirs {
                pending.push((d.clone(), false));
                inv.directories.push((d, mode));
            }
            inv.files.extend(files);
            inv.links.extend(links);
        }
    }
    inv.total_bytes = inv.files.iter().map(|(_, sz, _)| *sz).sum();
    Ok(inv)
}

fn find_reusable(prefix: &Path, inv: &InventoryData, previous: Option<&Path>) -> BTreeSet<PathBuf> {
    let Some(prev) = previous else {
        return BTreeSet::new();
    };
    let mut reusable = BTreeSet::new();
    for (path, size, mt) in &inv.files {
        let rel = relpath(path, prefix);
        let Ok(meta) = fs::symlink_metadata(prev.join(rel)) else {
            continue;
        };
        if meta.file_type().is_file() && meta.len() == *size && mtime_ns(&meta) == *mt {
            reusable.insert(path.clone());
        }
    }
    reusable
}

fn replace_text_inode(path: &Path, text: &str) -> OpsResult<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| map_io_err(&e))?;
    #[cfg(unix)]
    let mode = meta.mode() & 0o7777;
    #[cfg(not(unix))]
    let mode = 0o644;
    let _ = meta;
    atomic_write_bytes(path, text.as_bytes(), Some(mode), false)
}

fn rewrite_pth_prefix(path: &Path, old: &str, new_prefix: &str) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let old_slash = format!("{old}/");
    let mut changed = false;
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let stripped = line.strip_suffix('\n').unwrap_or(line);
        if stripped == old || line.starts_with(&old_slash) {
            out.push_str(new_prefix);
            out.push_str(&line[old.len()..]);
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    if changed {
        let _ = replace_text_inode(path, &out);
    }
}

fn rebase_venv(generation: &Path, env: &EnvDesc, base_generation: &Path) -> OpsResult<()> {
    let cfg_path = generation.join("pyvenv.cfg");
    let text = fs::read_to_string(&cfg_path).map_err(|e| map_io_err(&e))?;
    let mut rewritten: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some((key, val)) = line.split_once('=') {
            let k_trim = key.trim();
            let k_low = k_trim.to_ascii_lowercase();
            let resolved_val = resolve_non_strict(Path::new(val.trim()))
                .to_string_lossy()
                .into_owned();
            if matches!(k_low.as_str(), "home" | "executable" | "base-executable")
                && is_within(&resolved_val, &env.base_prefix)
            {
                let rel = relpath(Path::new(&resolved_val), Path::new(&env.base_prefix));
                let target = base_generation.join(rel);
                rewritten.push(format!("{k_trim} = {}", target.to_string_lossy()));
                continue;
            }
        }
        rewritten.push(line.to_owned());
    }
    let mut joined = rewritten.join("\n");
    joined.push('\n');
    replace_text_inode(&cfg_path, &joined)
}

fn copy_file_preserve(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::copy(src, dst)?;
    if let Ok(meta) = fs::symlink_metadata(src) {
        #[cfg(unix)]
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(meta.mode() & 0o7777));
        if let Ok(mtime) = meta.modified() {
            if let Ok(f) = OpenOptions::new().write(true).open(dst) {
                let _ = f.set_modified(mtime);
            }
        }
    }
    Ok(())
}

fn copy_tree_op(payload: &Value) -> OpsResult<Value> {
    let env = EnvDesc::from_json(
        payload
            .get("environment")
            .ok_or_else(|| OpsError::value_error("missing environment"))?,
    )?;
    let generation = PathBuf::from(str_field(payload, "generation")?);
    let base_generation = opt_str_field(payload, "base_generation")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let previous = opt_str_field(payload, "previous")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let prefix = PathBuf::from(&env.prefix);
    let inv = scan_inventory(&prefix)?;
    let reusable = find_reusable(&prefix, &inv, previous.as_deref());
    let base_prefix = if base_generation.is_some() {
        env.base_prefix.as_str()
    } else {
        ""
    };

    let dest_for = |p: &Path| -> PathBuf {
        let r = relpath(p, &prefix);
        if r == "." {
            generation.clone()
        } else {
            generation.join(r)
        }
    };

    let inside = |p: &str| -> &'static str {
        if is_within(p, &env.prefix) {
            "prefix"
        } else if !base_prefix.is_empty() && is_within(p, base_prefix) {
            "base"
        } else {
            ""
        }
    };

    for (dir, _mode) in &inv.directories {
        let d = dest_for(dir);
        fs::create_dir_all(&d).map_err(|e| map_io_err(&e))?;
        #[cfg(unix)]
        let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
    }

    #[cfg(unix)]
    for link in &inv.links {
        let raw_target = fs::read_link(link).map_err(|e| map_io_err(&e))?;
        let raw_target_str = raw_target.to_string_lossy().into_owned();
        let link_parent = link.parent().unwrap_or_else(|| Path::new("/"));
        let joined = if raw_target.is_absolute() {
            raw_target.clone()
        } else {
            link_parent.join(&raw_target)
        };
        let norm_joined = lexical_normalize(&joined).to_string_lossy().into_owned();
        let mut resolved = norm_joined.clone();
        let mut place = inside(&resolved);
        if place.is_empty() {
            let real = resolve_non_strict(Path::new(&resolved))
                .to_string_lossy()
                .into_owned();
            let real_place = inside(&real);
            if !real_place.is_empty() {
                resolved = real;
                place = real_place;
            }
        }
        let dst_link = dest_for(link);
        let final_target = if place == "prefix" {
            if raw_target.is_absolute() || resolved != norm_joined {
                let dst_res = dest_for(Path::new(&resolved));
                let dst_parent = dst_link.parent().unwrap_or(&generation);
                relpath(&dst_res, dst_parent)
            } else {
                raw_target_str
            }
        } else if place == "base" {
            let bg = base_generation.as_ref().expect("base_generation");
            let r = relpath(Path::new(&resolved), Path::new(base_prefix));
            bg.join(r).to_string_lossy().into_owned()
        } else {
            resolved
        };
        symlink(&final_target, &dst_link).map_err(|e| map_io_err(&e))?;
    }

    let mut ordered_files = inv.files.clone();
    ordered_files.sort_by_key(|a| std::cmp::Reverse(a.1));

    let error_slot: Mutex<Option<OpsError>> = Mutex::new(None);
    let workers = COPY_THREADS.min(ordered_files.len()).max(1);
    let chunk_size = ordered_files.len().div_ceil(workers);
    if !ordered_files.is_empty() {
        std::thread::scope(|s| {
            for chunk in ordered_files.chunks(chunk_size) {
                let prefix_ref = &prefix;
                let gen_ref = &generation;
                let prev_ref = &previous;
                let reuse_ref = &reusable;
                let err_ref = &error_slot;
                s.spawn(move || {
                    for (src, _sz, _mt) in chunk {
                        if err_ref.lock().expect("lock").is_some() {
                            return;
                        }
                        let r = relpath(src, prefix_ref);
                        let dst = gen_ref.join(&r);
                        if reuse_ref.contains(src) {
                            if let Some(prev) = prev_ref {
                                if fs::hard_link(prev.join(&r), &dst).is_ok() {
                                    continue;
                                }
                            }
                        }
                        if let Err(e) = copy_file_preserve(src, &dst) {
                            let mut guard = err_ref.lock().expect("lock");
                            if guard.is_none() {
                                *guard = Some(map_io_err(&e));
                            }
                            return;
                        }
                    }
                });
            }
        });
    }
    if let Some(err) = error_slot.into_inner().expect("lock") {
        return Err(err);
    }

    if let Some(bg) = base_generation.as_deref() {
        rebase_venv(&generation, &env, bg)?;
    }

    let mut pkg_dirs = Vec::new();
    pkg_dirs.push(env.purelib.as_str());
    if env.platlib != env.purelib {
        pkg_dirs.push(env.platlib.as_str());
    }
    let gen_str = generation.to_string_lossy().into_owned();
    for dir in pkg_dirs {
        let pkg_root = generation.join(dir);
        if pkg_root.is_dir() {
            if let Ok(entries) = fs::read_dir(&pkg_root) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.ends_with(".pth") {
                        rewrite_pth_prefix(&entry.path(), &env.prefix, &gen_str);
                    }
                }
            }
        }
    }

    let dirs_json: Vec<Value> = inv
        .directories
        .iter()
        .map(|(p, m)| json!([p.to_string_lossy().into_owned(), *m]))
        .collect();
    let files_json: Vec<Value> = inv
        .files
        .iter()
        .map(|(p, _, _)| Value::String(p.to_string_lossy().into_owned()))
        .collect();
    Ok(json!({
        "directories": dirs_json,
        "files": files_json,
    }))
}

fn freeze_op(payload: &Value) -> OpsResult<Value> {
    let prefix = PathBuf::from(str_field(payload, "prefix")?);
    let generation = PathBuf::from(str_field(payload, "generation")?);
    #[cfg(unix)]
    {
        if let Some(files) = payload.get("files").and_then(Value::as_array) {
            for f in files {
                if let Some(p) = f.as_str() {
                    let rel = relpath(Path::new(p), &prefix);
                    let target = generation.join(rel);
                    if let Ok(meta) = fs::symlink_metadata(&target) {
                        if !meta.file_type().is_symlink() {
                            let mode = (meta.mode() & 0o7777) & !0o222;
                            fs::set_permissions(&target, fs::Permissions::from_mode(mode))
                                .map_err(|e| map_io_err(&e))?;
                        }
                    }
                }
            }
        }
        if let Some(dirs) = payload.get("directories").and_then(Value::as_array) {
            for item in dirs.iter().rev() {
                if let Some(pair) = item.as_array() {
                    if let (Some(p), Some(mode)) = (
                        pair.first().and_then(Value::as_str),
                        pair.get(1).and_then(Value::as_u64),
                    ) {
                        let rel = relpath(Path::new(p), &prefix);
                        let target = if rel == "." {
                            generation.clone()
                        } else {
                            generation.join(rel)
                        };
                        if target != generation {
                            let new_mode = ((mode as u32) | 0o500) & !0o222;
                            fs::set_permissions(&target, fs::Permissions::from_mode(new_mode))
                                .map_err(|e| map_io_err(&e))?;
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (prefix, generation);
    Ok(Value::Null)
}

fn verify_check_op(payload: &Value) -> OpsResult<Value> {
    let env = EnvDesc::from_json(
        payload
            .get("environment")
            .ok_or_else(|| OpsError::value_error("missing environment"))?,
    )?;
    let generation = PathBuf::from(str_field(payload, "generation")?);
    let base_generation = opt_str_field(payload, "base_generation")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let source = payload.get("source");
    let replica = payload.get("replica");
    let (Some(src), Some(rep)) = (source, replica) else {
        return Ok(Value::String("interpreter-probe-failed".to_owned()));
    };
    if src.is_null() || rep.is_null() {
        return Ok(Value::String("interpreter-probe-failed".to_owned()));
    }
    let real_gen = resolve_non_strict(&generation)
        .to_string_lossy()
        .into_owned();
    if rep.get("prefix").and_then(Value::as_str) != Some(real_gen.as_str()) {
        return Ok(Value::String("replica-prefix-mismatch".to_owned()));
    }
    let expected_base = if env.kind() == "prefix" {
        real_gen.clone()
    } else if let Some(ref bg) = base_generation {
        resolve_non_strict(bg).to_string_lossy().into_owned()
    } else {
        env.base_prefix.clone()
    };
    if rep.get("base_prefix").and_then(Value::as_str) != Some(expected_base.as_str()) {
        return Ok(Value::String("replica-base-mismatch".to_owned()));
    }
    let src_loaded: BTreeSet<String> = src
        .get("loaded")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let rep_loaded: BTreeSet<String> = rep
        .get("loaded")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<String> = src_loaded.difference(&rep_loaded).cloned().collect();
    if !missing.is_empty() {
        return Ok(Value::String(format!(
            "replica-modules-missing:{}",
            missing.join(",")
        )));
    }
    let mut copied_roots = vec![env.prefix.as_str()];
    if base_generation.is_some() {
        copied_roots.push(env.base_prefix.as_str());
    }
    if let Some(mapped) = rep.get("mapped").and_then(Value::as_array) {
        for m in mapped {
            if let Some(p) = m.as_str() {
                if copied_roots.iter().any(|r| is_within(p, r)) {
                    return Ok(Value::String("replica-maps-source-files".to_owned()));
                }
            }
        }
    }
    let list_names = |dir: &Path| -> Option<BTreeSet<String>> {
        let entries = fs::read_dir(dir).ok()?;
        let mut set = BTreeSet::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name != "__pycache__" {
                set.insert(name);
            }
        }
        Some(set)
    };
    let expected_pkgs = list_names(&Path::new(&env.prefix).join(&env.purelib));
    let actual_pkgs = list_names(&generation.join(&env.purelib));
    let (Some(exp), Some(act)) = (expected_pkgs, actual_pkgs) else {
        return Ok(Value::String("package-listing-unavailable".to_owned()));
    };
    if exp == act {
        Ok(Value::String(String::new()))
    } else {
        Ok(Value::String("package-listing-mismatch".to_owned()))
    }
}

fn publish_generation_op(payload: &Value) -> OpsResult<Value> {
    let registry = PathBuf::from(str_field(payload, "registry")?);
    let generation = PathBuf::from(str_field(payload, "generation")?);
    let manifest = payload
        .get("manifest")
        .ok_or_else(|| OpsError::value_error("missing manifest"))?;

    let lease_path = generation.join(LEASE_NAME);
    let mut opts = OpenOptions::new();
    opts.write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(&lease_path).map_err(|e| map_io_err(&e))?;
    let _ = f.flush();
    write_json_fsync(&generation.join(MANIFEST_NAME), manifest)?;

    #[cfg(unix)]
    {
        let gen_name = generation
            .file_name()
            .ok_or_else(|| OpsError::value_error("invalid generation path"))?;
        let alias = registry.join(format!(
            ".{LIVE_NAME}.{}.{}",
            std::process::id(),
            unix_now_ns()
        ));
        let _ = fs::remove_file(&alias);
        symlink(gen_name, &alias).map_err(|e| map_io_err(&e))?;
        fs::rename(&alias, registry.join(LIVE_NAME)).map_err(|e| map_io_err(&e))?;
    }
    Ok(Value::Null)
}

fn clean_proc_env() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in std::env::vars() {
        if !k.starts_with("PYTHON")
            && !k.starts_with("VIRTUAL_ENV")
            && !k.starts_with("CONDA")
            && !matches!(
                k.as_str(),
                "LD_PRELOAD" | "LD_LIBRARY_PATH" | "__PYVENV_LAUNCHER__"
            )
        {
            out.insert(k, v);
        }
    }
    out.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
    out
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_rr_manifest" => {
            let gen_dir = str_field(payload, "generation")?;
            Ok(read_manifest(Path::new(gen_dir)).unwrap_or(Value::Null))
        }
        "serverctl_rr_replica_origin" => {
            let prefix = str_field(payload, "prefix")?;
            Ok(match replica_origin(prefix) {
                Some(v) => Value::String(v),
                None => Value::Null,
            })
        }
        "serverctl_rr_serves_environment" => {
            let prefix = str_field(payload, "prefix")?;
            let env_prefix = str_field(payload, "environment_prefix")?;
            Ok(Value::Bool(serves_environment(prefix, env_prefix)))
        }
        "serverctl_rr_authoritative_interpreter" => {
            let python = str_field(payload, "python")?;
            Ok(Value::String(authoritative_interpreter(python)))
        }
        "serverctl_rr_source_package_directories" => {
            let prefix = str_field(payload, "prefix")?;
            Ok(json!(source_package_directories(prefix)))
        }
        "serverctl_rr_parse_describe_report" => {
            let python = str_field(payload, "python")?;
            let report = payload.get("report").unwrap_or(&Value::Null);
            Ok(match parse_describe_report(python, report) {
                Some(env) => env.to_json(),
                None => Value::Null,
            })
        }
        "serverctl_rr_fingerprint" => {
            let env = EnvDesc::from_json(
                payload
                    .get("environment")
                    .ok_or_else(|| OpsError::value_error("missing environment"))?,
            )?;
            Ok(match fingerprint(&env) {
                Some(d) => Value::String(d),
                None => Value::Null,
            })
        }
        "serverctl_rr_registry_path" => {
            let root = str_field(payload, "root")?;
            let prefix = str_field(payload, "source_prefix")?;
            Ok(Value::String(
                registry_path(root, prefix).to_string_lossy().into_owned(),
            ))
        }
        "serverctl_rr_write_json" => {
            let path = str_field(payload, "path")?;
            let value = payload.get("value").unwrap_or(&Value::Null);
            write_json_fsync(Path::new(path), value)?;
            Ok(Value::Null)
        }
        "serverctl_rr_live_generation" => {
            let reg = str_field(payload, "registry")?;
            Ok(match live_generation(Path::new(reg)) {
                Some(p) => Value::String(p.to_string_lossy().into_owned()),
                None => Value::Null,
            })
        }
        "serverctl_rr_reject_generation" => {
            let gen_dir = str_field(payload, "generation")?;
            let reason = opt_str_field(payload, "reason").unwrap_or("");
            let now = payload
                .get("now")
                .and_then(Value::as_f64)
                .unwrap_or_else(unix_now_secs);
            reject_generation(Path::new(gen_dir), reason, now);
            Ok(Value::Null)
        }
        "serverctl_rr_fresh_generation" => {
            let root = str_field(payload, "root")?;
            let env = EnvDesc::from_json(
                payload
                    .get("environment")
                    .ok_or_else(|| OpsError::value_error("missing environment"))?,
            )?;
            let digest = str_field(payload, "digest")?;
            let base_env = payload
                .get("base_environment")
                .filter(|v| v.is_object())
                .map(EnvDesc::from_json)
                .transpose()?;
            let base_digest = opt_str_field(payload, "base_digest");
            let base_tuple = match (&base_env, base_digest) {
                (Some(be), Some(bd)) => Some((be, bd)),
                _ => None,
            };
            Ok(match fresh_generation(root, &env, digest, base_tuple) {
                Some(p) => Value::String(p.to_string_lossy().into_owned()),
                None => Value::Null,
            })
        }
        "serverctl_rr_build_admissible" => {
            let root = str_field(payload, "root")?;
            let env = EnvDesc::from_json(
                payload
                    .get("environment")
                    .ok_or_else(|| OpsError::value_error("missing environment"))?,
            )?;
            let digest = str_field(payload, "digest")?;
            let now = payload
                .get("now")
                .and_then(Value::as_f64)
                .unwrap_or_else(unix_now_secs);
            Ok(build_admissible(root, &env, digest, now))
        }
        "serverctl_rr_mapped_generations" => {
            let root = str_field(payload, "root")?;
            Ok(json!(mapped_generations(root)))
        }
        "serverctl_rr_remove_tree" => {
            let path = str_field(payload, "path")?;
            remove_tree_force(Path::new(path)).map_err(|e| map_io_err(&e))?;
            Ok(Value::Null)
        }
        "serverctl_rr_scan_gc" => {
            let reg = Path::new(str_field(payload, "registry")?);
            let live = live_generation(reg);
            let candidates: Vec<String> = list_generations(reg)
                .into_iter()
                .filter(|g| live.as_ref() != Some(g))
                .map(|g| g.to_string_lossy().into_owned())
                .collect();
            Ok(json!({
                "live": live.map(|p| p.to_string_lossy().into_owned()),
                "candidates": candidates,
            }))
        }
        "serverctl_rr_remove_generation_files" => {
            let gen_dir = Path::new(str_field(payload, "generation")?);
            let _ = fs::remove_file(gen_dir.join(MANIFEST_NAME));
            remove_tree_force(gen_dir).map_err(|e| map_io_err(&e))?;
            Ok(Value::Null)
        }
        "serverctl_rr_scan_idle_registries" => scan_idle_registries(payload),
        "serverctl_rr_inventory" => {
            let prefix = PathBuf::from(str_field(payload, "prefix")?);
            let previous = opt_str_field(payload, "previous")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let inv = scan_inventory(&prefix)?;
            let reusable = find_reusable(&prefix, &inv, previous.as_deref());
            let mut required_bytes: u64 = 0;
            let mut copied_files: usize = 0;
            for (path, sz, _) in &inv.files {
                if !reusable.contains(path) {
                    required_bytes += *sz;
                    copied_files += 1;
                }
            }
            let inodes = inv.directories.len() + inv.links.len() + copied_files;
            Ok(json!({
                "files": inv.files.len(),
                "bytes": inv.total_bytes,
                "copiedBytes": required_bytes,
                "copiedInodes": inodes,
                "reusableCount": reusable.len(),
            }))
        }
        "serverctl_rr_copy_tree" => copy_tree_op(payload),
        "serverctl_rr_freeze" => freeze_op(payload),
        "serverctl_rr_verify_check" => verify_check_op(payload),
        "serverctl_rr_publish_generation" => publish_generation_op(payload),
        "serverctl_rr_select_status_build" => {
            let reg = Path::new(str_field(payload, "registry")?);
            let digest = str_field(payload, "digest")?;
            let previous = read_json_obj(&reg.join(STATUS_NAME)).unwrap_or_else(|| json!({}));
            let same_source = previous.get("fingerprint").and_then(Value::as_str) == Some(digest);
            let mut failures = if same_source {
                as_i64(previous.get("failures"), 0)
            } else {
                0
            };
            if same_source && previous.get("state").and_then(Value::as_str) == Some(BUILDING_STATE)
            {
                failures += 1;
            }
            let mut carried = BTreeMap::new();
            if same_source {
                carried.insert("rejections", as_i64(previous.get("rejections"), 0));
            }
            let live = live_generation(reg);
            let reusable_prev =
                live.filter(|g| read_manifest(g).is_some() && !g.join(REJECTED_NAME).exists());
            let det_err = opt_str_field(payload, "verify_error")
                .is_some_and(|e| DETERMINISTIC_ERRORS.iter().any(|p| e.starts_with(p)));
            Ok(json!({
                "previous_status": previous,
                "failures": failures,
                "carried": carried,
                "reusable_previous": reusable_prev.map(|p| p.to_string_lossy().into_owned()),
                "deterministic": det_err,
            }))
        }
        "serverctl_rr_clean_env" => {
            let env_in = str_map_field(payload, "environ");
            let mut out = BTreeMap::new();
            for (k, v) in env_in {
                if !k.starts_with("PYTHON")
                    && !k.starts_with("VIRTUAL_ENV")
                    && !k.starts_with("CONDA")
                    && !matches!(
                        k.as_str(),
                        "LD_PRELOAD" | "LD_LIBRARY_PATH" | "__PYVENV_LAUNCHER__"
                    )
                {
                    out.insert(k, v);
                }
            }
            out.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
            Ok(json!(out))
        }
        "serverctl_rr_probe_describe" => {
            let python = str_field(payload, "python")?;
            let py_path = Path::new(python);
            if python.is_empty() || !py_path.is_absolute() || !is_executable_file(py_path) {
                return Ok(Value::Null);
            }
            let src = "import json, sys, sysconfig\npaths = sysconfig.get_paths()\nprint(json.dumps({\"prefix\": sys.prefix, \"base_prefix\": sys.base_prefix, \"executable\": sys.executable, \"base_executable\": getattr(sys, \"_base_executable\", \"\") or \"\", \"purelib\": paths[\"purelib\"], \"platlib\": paths[\"platlib\"], \"stdlib\": paths[\"stdlib\"], \"cache_tag\": sys.implementation.cache_tag}))\n";
            let mut cmd = Command::new(python);
            cmd.args(["-I", "-c", src])
                .current_dir(std::path::MAIN_SEPARATOR_STR)
                .stdin(Stdio::null());
            let clean = clean_proc_env();
            cmd.env_clear().envs(&clean);
            let Ok(out) = cmd.output() else {
                return Ok(Value::Null);
            };
            if !out.status.success() {
                return Ok(Value::Null);
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let Some(last) = stdout.trim().lines().last() else {
                return Ok(Value::Null);
            };
            let Ok(report) = serde_json::from_str::<Value>(last) else {
                return Ok(Value::Null);
            };
            if !report.is_object() {
                return Ok(Value::Null);
            }
            Ok(match parse_describe_report(python, &report) {
                Some(env) => env.to_json(),
                None => Value::Null,
            })
        }
        "serverctl_rr_probe_verify" => {
            let env = EnvDesc::from_json(
                payload
                    .get("environment")
                    .ok_or_else(|| OpsError::value_error("missing environment"))?,
            )?;
            let gen_str = str_field(payload, "generation")?;
            let base_gen = opt_str_field(payload, "base_generation").unwrap_or("");
            let modules = json!([
                "encodings",
                "json",
                "ssl",
                "sqlite3",
                "ctypes",
                "zlib",
                "hashlib",
                "decimal",
                "lzma",
                "bz2",
                "uuid",
                "site"
            ])
            .to_string();
            let verify_src = "import importlib, json, os, sys\nloaded = []\nfor name in json.loads(sys.argv[1]):\n    try:\n        importlib.import_module(name)\n    except Exception:\n        continue\n    loaded.append(name)\nmapped = set()\ntry:\n    with open(\"/proc/self/maps\", encoding=\"utf-8\") as h:\n        for line in h:\n            f = line.split()\n            if len(f) >= 6 and f[5].startswith(\"/\"):\n                mapped.add(f[5])\nexcept OSError:\n    pass\nprint(json.dumps({\"prefix\": os.path.realpath(sys.prefix), \"base_prefix\": os.path.realpath(sys.base_prefix), \"loaded\": loaded, \"mapped\": sorted(mapped)}))\n";
            let run_one = |py: &Path| -> Value {
                let mut cmd = Command::new(py);
                cmd.args(["-I", "-c", verify_src, &modules])
                    .current_dir(std::path::MAIN_SEPARATOR_STR)
                    .stdin(Stdio::null())
                    .env_clear()
                    .envs(clean_proc_env());
                let Ok(out) = cmd.output() else {
                    return Value::Null;
                };
                if !out.status.success() {
                    return Value::Null;
                }
                let s = String::from_utf8_lossy(&out.stdout);
                s.trim()
                    .lines()
                    .last()
                    .and_then(|l| serde_json::from_str::<Value>(l).ok())
                    .filter(Value::is_object)
                    .unwrap_or(Value::Null)
            };
            let source_rep = run_one(&Path::new(&env.prefix).join(&env.python));
            let replica_rep = run_one(&Path::new(gen_str).join(&env.python));
            verify_check_op(&json!({
                "environment": env.to_json(),
                "generation": gen_str,
                "base_generation": base_gen,
                "source": source_rep,
                "replica": replica_rep,
            }))
        }
        "serverctl_rr_request_build_prep" => {
            let root = Path::new(str_field(payload, "root")?);
            let log_path = root.join("build.log");
            if let Ok(meta) = fs::metadata(&log_path) {
                if meta.len() > 1024 * 1024 {
                    let _ = fs::rename(&log_path, root.join("build.log.1"));
                }
            }
            let launcher = str_field(payload, "launcher")?;
            let pythons = str_vec_field(payload, "pythons");
            let mut argv = vec![
                launcher.to_owned(),
                "-s".to_owned(),
                "-m".to_owned(),
                "serverctl_pkg.runtime_replica".to_owned(),
                "build".to_owned(),
                "--root".to_owned(),
                root.to_string_lossy().into_owned(),
            ];
            let mut seen = BTreeSet::new();
            for p in pythons {
                if !p.is_empty() && seen.insert(p.clone()) {
                    argv.push("--python".to_owned());
                    argv.push(p);
                }
            }
            Ok(json!({
                "argv": argv,
                "log_path": log_path.to_string_lossy().into_owned(),
                "clean_env": clean_proc_env(),
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown runtime_replica op: {op}"
        ))),
    }
}
