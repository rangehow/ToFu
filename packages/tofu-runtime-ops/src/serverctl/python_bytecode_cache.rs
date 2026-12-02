//! Pure-Rust implementation of `serverctl_pkg/python_bytecode_cache.py`.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    atomic_write_bytes, ensure_private_dir_chmod, f64_field, is_private_dir, map_io_err,
    nearest_existing, opt_str_field, payload_uid, relpath, resolve_non_strict, sha256_bytes,
    str_field, str_map_field, str_vec_field, to_sorted_json_string, unix_now_secs,
};
use crate::serverctl::local_placement::describe_volume;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

pub const OP_NAMES: &[&str] = &[
    "serverctl_bc_mode",
    "serverctl_bc_resolve_cache_root",
    "serverctl_bc_ensure_private_directory",
    "serverctl_bc_is_private_directory",
    "serverctl_bc_touch_private_marker",
    "serverctl_bc_write_private_json",
    "serverctl_bc_namespace_name",
    "serverctl_bc_record_namespace_identity",
    "serverctl_bc_scan_reclaim",
    "serverctl_bc_sweep_dead_bytecode",
    "serverctl_bc_source_state",
    "serverctl_bc_prepare_plan",
    "serverctl_bc_reacquire_validate",
    "serverctl_bc_sweep_check",
    "serverctl_bc_finalize_namespace",
];

const OFF_VALUES: &[&str] = &["0", "false", "no", "off", "disabled"];
const ON_VALUES: &[&str] = &["1", "true", "yes", "on", "enabled", "force"];

fn ns_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ns-[0-9a-f]{16}-[0-9a-f]{16}$").expect("ns_re"))
}

fn run_ns_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^ns-[0-9a-f]{12}-[0-9a-f]{16}-[0-9a-f]{16}$").expect("run_ns_re")
    })
}

fn mode_from_env(environment: &std::collections::BTreeMap<String, String>) -> &'static str {
    let val = environment
        .get("TOFU_SERVER_PYTHON_CACHE")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_owned());
    if OFF_VALUES.contains(&val.as_str()) {
        "off"
    } else if ON_VALUES.contains(&val.as_str()) {
        "on"
    } else {
        "auto"
    }
}

fn resolve_cache_root(
    project_path: &str,
    environment: &std::collections::BTreeMap<String, String>,
    tempdir: &str,
    home: &str,
    uid: u32,
) -> Option<PathBuf> {
    let configured = environment
        .get("TOFU_SERVER_PYTHON_CACHE_DIR")
        .map(|s| s.trim())
        .unwrap_or("");
    let candidate = if configured.is_empty() {
        Path::new(tempdir).join(format!("tofu-server-pycache-{uid}"))
    } else {
        PathBuf::from(configured)
    };
    if !candidate.is_absolute() {
        return None;
    }
    if let Ok(meta) = fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() {
            return None;
        }
    }
    let resolved = resolve_non_strict(&candidate);
    let anchor = PathBuf::from("/");
    let broad: BTreeSet<PathBuf> = [
        anchor,
        resolve_non_strict(Path::new(tempdir)),
        resolve_non_strict(Path::new(home)),
        resolve_non_strict(Path::new(project_path)),
    ]
    .into_iter()
    .collect();
    if broad.contains(&resolved)
        || resolved.parent().is_none()
        || resolved.parent() == Some(resolved.as_path())
    {
        return None;
    }
    Some(resolved)
}

fn short_hash(value: &str) -> String {
    sha256_bytes(value.as_bytes())[..16].to_owned()
}

#[cfg(unix)]
fn namespace_name(project_path: &str, python_executable: &str, cache_tag: &str) -> Option<String> {
    let project = fs::canonicalize(project_path).ok()?;
    let interp = fs::canonicalize(python_executable).ok()?;
    let p_stat = fs::metadata(&project).ok()?;
    let i_stat = fs::metadata(&interp).ok()?;
    let project_key = short_hash(&format!(
        "{}\0{}\0{}",
        project.to_string_lossy(),
        p_stat.dev(),
        p_stat.ino()
    ));
    let mtime_ns = (i_stat.mtime() as i128) * 1_000_000_000 + (i_stat.mtime_nsec() as i128);
    let interp_key = short_hash(&format!(
        "{}\0{}\0{}\0{}\0{}\0{}",
        interp.to_string_lossy(),
        i_stat.dev(),
        i_stat.ino(),
        i_stat.size(),
        mtime_ns,
        cache_tag
    ));
    Some(format!("ns-{project_key}-{interp_key}"))
}

#[cfg(not(unix))]
fn namespace_name(
    _project_path: &str,
    _python_executable: &str,
    _cache_tag: &str,
) -> Option<String> {
    None
}

fn touch_private_marker(path: &Path, uid: u32) -> OpsResult<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(0x20000); // O_NOFOLLOW on Linux x86_64/aarch64? Avoid hardcoded arch flags!
    }
    // Check symlink before opening to avoid arch-specific O_NOFOLLOW constants.
    let _ = opts;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(OpsError::os_error("unsafe bytecode cache marker"));
        }
    }
    let mut open = OpenOptions::new();
    open.write(true).create(true);
    #[cfg(unix)]
    open.mode(0o600);
    let file = open.open(path).map_err(|e| map_io_err(&e))?;
    let meta = file.metadata().map_err(|e| map_io_err(&e))?;
    #[cfg(unix)]
    {
        if !meta.file_type().is_file() || meta.uid() != uid || (meta.mode() & 0o077) != 0 {
            return Err(OpsError::os_error("unsafe bytecode cache marker"));
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, uid);
    file.set_modified(SystemTime::now())
        .map_err(|e| map_io_err(&e))?;
    Ok(())
}

fn write_private_json(path: &Path, value: &Value) -> OpsResult<()> {
    let encoded = to_sorted_json_string(value, None)?;
    atomic_write_bytes(path, encoded.as_bytes(), Some(0o600), false)
}

fn parent_visible(path: &Path) -> bool {
    let norm = crate::serverctl::common::lexical_normalize(path);
    let parent = norm.parent().unwrap_or_else(|| Path::new("/"));
    match fs::read_dir(parent) {
        Ok(mut iter) => iter.next().is_some(),
        Err(_) => false,
    }
}

fn source_state(path: &Path, directory: bool) -> &'static str {
    match fs::metadata(path) {
        Ok(meta) => {
            if directory && !meta.is_dir() {
                "removed"
            } else {
                "present"
            }
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            if parent_visible(path) {
                "removed"
            } else {
                "unknown"
            }
        }
        Err(_) => "unknown",
    }
}

fn identity_removed(namespace: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(namespace.join(".identity.json")) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let Some(paths) = val.get("paths").and_then(Value::as_array) else {
        return false;
    };
    paths.iter().any(|p| {
        p.as_str().is_some_and(|s| {
            Path::new(s).is_absolute() && source_state(Path::new(s), false) == "removed"
        })
    })
}

fn last_used_secs(namespace: &Path) -> f64 {
    for cand in [namespace.join(".last-used"), namespace.to_path_buf()] {
        if let Ok(meta) = fs::symlink_metadata(&cand) {
            if let Ok(modified) = meta.modified() {
                if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                    return dur.as_secs_f64();
                }
            }
        }
    }
    0.0
}

fn scan_reclaim(payload: &Value) -> OpsResult<Value> {
    let root_str = str_field(payload, "root")?;
    let pattern_str = str_field(payload, "pattern")?;
    let ttl = f64_field(payload, "ttl_seconds", 7.0 * 24.0 * 3600.0);
    let keep: BTreeSet<String> = str_vec_field(payload, "keep").into_iter().collect();
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_now_secs);
    let pat = Regex::new(&format!("^(?:{pattern_str})$"))
        .map_err(|e| OpsError::value_error(format!("invalid namespace pattern: {e}")))?;

    let root = Path::new(root_str);
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(json!({"expired": [], "remaining": []}));
    };

    let mut expired: Vec<String> = Vec::new();
    let mut remaining: Vec<(f64, String, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) || !pat.is_match(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let last = last_used_secs(&path);
        let path_str = path.to_string_lossy().into_owned();
        if now - last > ttl || identity_removed(&path) {
            expired.push(path_str);
        } else {
            remaining.push((last, name, path_str));
        }
    }
    remaining.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let rem_paths: Vec<String> = remaining.into_iter().map(|(_, _, p)| p).collect();
    Ok(json!({
        "expired": expired,
        "remaining": rem_paths,
    }))
}

fn sweep_dead_bytecode(prefix: &Path) -> Value {
    let mut checked: usize = 0;
    let mut removed: usize = 0;
    let mut pending: Vec<PathBuf> = vec![prefix.to_path_buf()];
    while let Some(mirror) = pending.pop() {
        let Ok(entries) = fs::read_dir(&mirror) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            let child = entry.path();
            checked += 1;
            let rel = relpath(&child, prefix);
            let source = PathBuf::from(format!("/{rel}"));
            match source_state(&source, true) {
                "removed" => {
                    let _ = fs::remove_dir_all(&child);
                    if fs::symlink_metadata(&child).is_err() {
                        removed += 1;
                    }
                }
                "present" => pending.push(child),
                _ => {}
            }
        }
    }
    json!({
        "directoriesChecked": checked,
        "subtreesRemoved": removed,
    })
}

fn is_local_cache_class(cls: &str) -> bool {
    matches!(
        cls,
        "local-block" | "container-overlay" | "memory-filesystem"
    )
}

fn is_remote_source_class(cls: &str) -> bool {
    matches!(cls, "network-filesystem" | "userspace-filesystem")
}

fn prepare_plan(payload: &Value) -> OpsResult<Value> {
    let project_path = str_field(payload, "project_path")?;
    let python_executable = str_field(payload, "python_executable")?;
    let environment = str_map_field(payload, "environment");
    let tempdir = str_field(payload, "tempdir")?;
    let home = str_field(payload, "home")?;
    let uid = payload_uid(payload);
    let cache_tag = opt_str_field(payload, "cache_tag").unwrap_or("");
    let mountinfo = opt_str_field(payload, "mountinfo_text");
    let ephemeral = str_vec_field(payload, "ephemeral_roots");

    let mode = mode_from_env(&environment);
    let disabled = |reason: &str, src_fs: &str, cache_fs: &str, selected: bool| {
        json!({
            "ready": false,
            "selected": selected,
            "managed": false,
            "reason": reason,
            "mode": mode,
            "source_filesystem": src_fs,
            "cache_filesystem": cache_fs,
        })
    };

    if environment
        .get("PYTHONDONTWRITEBYTECODE")
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(disabled(
            "python-bytecode-writes-disabled",
            "unknown",
            "unknown",
            false,
        ));
    }
    if environment
        .get("PYTHONPYCACHEPREFIX")
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(disabled(
            "operator-python-prefix",
            "unknown",
            "unknown",
            true,
        ));
    }
    if mode == "off" {
        return Ok(disabled("disabled", "unknown", "unknown", false));
    }

    let Some(cache_root) = resolve_cache_root(project_path, &environment, tempdir, home, uid)
    else {
        return Ok(disabled("unsafe-cache-root", "unknown", "unknown", false));
    };
    let source_mount = describe_volume(project_path, mountinfo, &ephemeral);
    let cache_existing = nearest_existing(&cache_root).to_string_lossy().into_owned();
    let cache_mount = describe_volume(&cache_existing, mountinfo, &ephemeral);
    if !is_local_cache_class(&cache_mount.storage_class) {
        return Ok(disabled(
            "cache-not-local",
            &source_mount.filesystem_type,
            &cache_mount.filesystem_type,
            false,
        ));
    }
    if mode == "auto" && !is_remote_source_class(&source_mount.storage_class) {
        return Ok(disabled(
            "source-not-remote",
            &source_mount.filesystem_type,
            &cache_mount.filesystem_type,
            false,
        ));
    }
    let Some(ns_name) = namespace_name(project_path, python_executable, cache_tag) else {
        return Ok(disabled(
            "identity-unavailable",
            &source_mount.filesystem_type,
            &cache_mount.filesystem_type,
            false,
        ));
    };

    Ok(json!({
        "ready": true,
        "mode": mode,
        "source_filesystem": source_mount.filesystem_type,
        "cache_filesystem": cache_mount.filesystem_type,
        "cache_root": cache_root.to_string_lossy().into_owned(),
        "namespace": ns_name,
    }))
}

fn reacquire_validate(payload: &Value) -> OpsResult<Value> {
    let project_path = str_field(payload, "project_path")?;
    let python_executable = str_field(payload, "python_executable")?;
    let cache_root_str = str_field(payload, "cache_root")?;
    let namespace = str_field(payload, "namespace")?;
    let uid = payload_uid(payload);
    let cache_tag = opt_str_field(payload, "cache_tag").unwrap_or("");
    let mountinfo = opt_str_field(payload, "mountinfo_text");
    let ephemeral = str_vec_field(payload, "ephemeral_roots");

    let expected = namespace_name(project_path, python_executable, cache_tag);
    if expected.as_deref() != Some(namespace) {
        return Ok(json!({"ok": false}));
    }
    let raw_root = Path::new(cache_root_str);
    if !raw_root.is_absolute() {
        return Ok(json!({"ok": false}));
    }
    if let Ok(meta) = fs::symlink_metadata(raw_root) {
        if meta.file_type().is_symlink() {
            return Ok(json!({"ok": false}));
        }
    } else {
        return Ok(json!({"ok": false}));
    }
    let Ok(root) = fs::canonicalize(raw_root) else {
        return Ok(json!({"ok": false}));
    };
    if root.parent().is_none() || root.parent() == Some(root.as_path()) {
        return Ok(json!({"ok": false}));
    }
    let candidate = root.join(namespace);
    if !is_private_dir(&root, uid) || !is_private_dir(&candidate, uid) {
        return Ok(json!({"ok": false}));
    }
    let vol = describe_volume(&root.to_string_lossy(), mountinfo, &ephemeral);
    if !is_local_cache_class(&vol.storage_class) {
        return Ok(json!({"ok": false}));
    }
    Ok(json!({
        "ok": true,
        "lock_path": candidate.join(".active.lock").to_string_lossy().into_owned(),
    }))
}

fn sweepable(root: &Path, namespace: &str, uid: u32) -> bool {
    (ns_re().is_match(namespace) || run_ns_re().is_match(namespace))
        && is_private_dir(root, uid)
        && is_private_dir(&root.join(namespace), uid)
}

fn sweep_check(payload: &Value) -> OpsResult<Value> {
    let root_str = str_field(payload, "cache_root")?;
    let namespace = str_field(payload, "namespace")?;
    let uid = payload_uid(payload);
    let interval = payload.get("interval_seconds").and_then(Value::as_f64);
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_now_secs);

    let root = Path::new(root_str);
    if !sweepable(root, namespace, uid) {
        return Ok(json!({"eligible": false}));
    }
    let directory = root.join(namespace);
    let marker = directory.join(".last-swept");
    if let Some(iv) = interval {
        match fs::symlink_metadata(&marker) {
            Ok(meta) => {
                if let Ok(mtime) = meta.modified().and_then(|t| {
                    t.duration_since(UNIX_EPOCH)
                        .map_err(|_| std::io::Error::other("epoch"))
                }) {
                    if now - mtime.as_secs_f64() < iv {
                        return Ok(json!({"eligible": false}));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(json!({"eligible": false})),
        }
    }
    Ok(json!({
        "eligible": true,
        "directory": directory.to_string_lossy().into_owned(),
        "lock_path": directory.join(".sweep.lock").to_string_lossy().into_owned(),
        "marker_path": marker.to_string_lossy().into_owned(),
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_bc_mode" => {
            let env = str_map_field(payload, "environment");
            Ok(Value::String(mode_from_env(&env).to_owned()))
        }
        "serverctl_bc_resolve_cache_root" => {
            let project = str_field(payload, "project_path")?;
            let env = str_map_field(payload, "environment");
            let tempdir = str_field(payload, "tempdir")?;
            let home = str_field(payload, "home")?;
            let uid = payload_uid(payload);
            Ok(
                match resolve_cache_root(project, &env, tempdir, home, uid) {
                    Some(p) => Value::String(p.to_string_lossy().into_owned()),
                    None => Value::Null,
                },
            )
        }
        "serverctl_bc_ensure_private_directory" => {
            let path = str_field(payload, "path")?;
            let uid = payload_uid(payload);
            ensure_private_dir_chmod(
                Path::new(path),
                uid,
                "ValueError",
                "server bytecode cache directory is not privately owned",
            )?;
            Ok(Value::Null)
        }
        "serverctl_bc_is_private_directory" => {
            let path = str_field(payload, "path")?;
            let uid = payload_uid(payload);
            Ok(Value::Bool(is_private_dir(Path::new(path), uid)))
        }
        "serverctl_bc_touch_private_marker" => {
            let path = str_field(payload, "path")?;
            let uid = payload_uid(payload);
            touch_private_marker(Path::new(path), uid)?;
            Ok(Value::Null)
        }
        "serverctl_bc_write_private_json" => {
            let path = str_field(payload, "path")?;
            let val = payload.get("value").unwrap_or(&Value::Null);
            write_private_json(Path::new(path), val)?;
            Ok(Value::Null)
        }
        "serverctl_bc_namespace_name" => {
            let project = str_field(payload, "project_path")?;
            let interp = str_field(payload, "python_executable")?;
            let tag = opt_str_field(payload, "cache_tag").unwrap_or("");
            Ok(match namespace_name(project, interp, tag) {
                Some(name) => Value::String(name),
                None => Value::Null,
            })
        }
        "serverctl_bc_record_namespace_identity" => {
            let ns = str_field(payload, "namespace")?;
            let paths = str_vec_field(payload, "paths");
            let real_paths: Vec<String> = paths
                .iter()
                .map(|p| {
                    resolve_non_strict(Path::new(p))
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            write_private_json(
                &Path::new(ns).join(".identity.json"),
                &json!({"paths": real_paths}),
            )?;
            Ok(Value::Null)
        }
        "serverctl_bc_scan_reclaim" => scan_reclaim(payload),
        "serverctl_bc_sweep_dead_bytecode" => {
            let prefix = str_field(payload, "prefix")?;
            Ok(sweep_dead_bytecode(Path::new(prefix)))
        }
        "serverctl_bc_source_state" => {
            let path = str_field(payload, "path")?;
            let directory = crate::serverctl::common::bool_field(payload, "directory", false);
            Ok(Value::String(
                source_state(Path::new(path), directory).to_owned(),
            ))
        }
        "serverctl_bc_prepare_plan" => prepare_plan(payload),
        "serverctl_bc_reacquire_validate" => reacquire_validate(payload),
        "serverctl_bc_sweep_check" => sweep_check(payload),
        "serverctl_bc_finalize_namespace" => {
            let ns = Path::new(str_field(payload, "namespace")?);
            let uid = payload_uid(payload);
            let paths = str_vec_field(payload, "paths");
            let prefix = ns.join("pycache");
            ensure_private_dir_chmod(&prefix, uid, "OSError", "unsafe bytecode cache directory")?;
            touch_private_marker(&ns.join(".last-used"), uid)?;
            let real_paths: Vec<String> = paths
                .iter()
                .map(|p| {
                    resolve_non_strict(Path::new(p))
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            write_private_json(&ns.join(".identity.json"), &json!({"paths": real_paths}))?;
            Ok(Value::String(prefix.to_string_lossy().into_owned()))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown python_bytecode_cache op: {op}"
        ))),
    }
}
