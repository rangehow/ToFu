//! Pure-Rust native Linux desktop builder helpers (`lib/desktop_dist/builder.py`).

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde_json::{json, Map, Value};
use walkdir::WalkDir;

use crate::desktop_dist::mirror::file_sha256;
use crate::desktop_dist::store::now_unix_f64;
use crate::error::{OpsError, OpsResult};

const SMOKE_BLOCKED_KEYS: &[&str] = &[
    "TOFU_DEPLOYMENT_MODE",
    "TOFU_DISTRIBUTED_PREVIEW_MODE",
    "TOFU_POSTGRES_DSN_FILE",
    "TOFU_PROCESS_ROLE",
    "TOFU_REDIS_URL_FILE",
    "TOFU_REPLICA_ID",
];

const SMOKE_RESIDUES: &[&str] = &["data", "logs", "uploads", "project_sessions"];

pub fn artifact_name(version: &str) -> String {
    format!("Tofu-{version}-linux-x86_64.tar.gz")
}

pub fn node_artifact_name(version: &str, arch: &str) -> String {
    format!("tofu-node-{version}-linux-{arch}")
}

/// Recursively copy `src` directory to `dst` preserving symlinks (matches `shutil.copytree`).
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> OpsResult<()> {
    fs::create_dir_all(dst)
        .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", dst.display())))?;
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry.map_err(|e| OpsError::os_error(format!("walkdir error: {e}")))?;
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| OpsError::os_error(format!("strip_prefix error: {e}")))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dst.join(rel);
        let ft = entry.file_type();
        if ft.is_symlink() {
            #[cfg(unix)]
            {
                let link_target = fs::read_link(entry.path()).map_err(|e| {
                    OpsError::os_error(format!("read_link {}: {e}", entry.path().display()))
                })?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        OpsError::os_error(format!("mkdir {}: {e}", parent.display()))
                    })?;
                }
                std::os::unix::fs::symlink(&link_target, &target).map_err(|e| {
                    OpsError::os_error(format!("symlink {}: {e}", target.display()))
                })?;
            }
            #[cfg(not(unix))]
            {
                if entry.path().is_file() {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            OpsError::os_error(format!("mkdir {}: {e}", parent.display()))
                        })?;
                    }
                    fs::copy(entry.path(), &target).map_err(|e| {
                        OpsError::os_error(format!("copy {}: {e}", target.display()))
                    })?;
                }
            }
        } else if ft.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", target.display())))?;
        } else if ft.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", parent.display())))?;
            }
            fs::copy(entry.path(), &target)
                .map_err(|e| OpsError::os_error(format!("copy {}: {e}", target.display())))?;
        }
    }
    Ok(())
}

/// Find sorted `vendor/tofu_search-*.whl` files under `repo_root`.
pub fn find_vendor_tofu_search_wheels(repo_root: &Path) -> Vec<PathBuf> {
    let vendor = repo_root.join("vendor");
    let Ok(rd) = fs::read_dir(&vendor) else {
        return Vec::new();
    };
    let mut wheels: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tofu_search-") && n.ends_with(".whl"))
        })
        .collect();
    wheels.sort();
    wheels
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

pub fn op_artifact_name(payload: &Value) -> OpsResult<Value> {
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(artifact_name(version)))
}

pub fn op_node_artifact_name(payload: &Value) -> OpsResult<Value> {
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    let arch = payload
        .get("arch")
        .and_then(Value::as_str)
        .unwrap_or("x86_64");
    Ok(Value::String(node_artifact_name(version, arch)))
}

pub fn op_tofu_search_source(payload: &Value) -> OpsResult<Value> {
    let repo_root = payload
        .get("repo_root")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing repo_root"))?;
    let root = Path::new(repo_root);
    let member = root.join("packages").join("tofu-search");
    if member.join("pyproject.toml").is_file() {
        return Ok(Value::String(member.to_string_lossy().into_owned()));
    }
    let wheels = find_vendor_tofu_search_wheels(root);
    if let Some(last) = wheels.last() {
        return Ok(Value::String(last.to_string_lossy().into_owned()));
    }
    Ok(Value::String("tofu-search".to_owned()))
}

pub fn op_filter_requirements(payload: &Value) -> OpsResult<Value> {
    let req_path = payload
        .get("req_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing req_path"))?;
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;

    let raw = fs::read_to_string(req_path)
        .map_err(|e| OpsError::os_error(format!("failed to read {req_path}: {e}")))?;
    let line_re = Regex::new(r"(?i)^\s*tofu-search(?:\s|\[|<|>|=|!|~|;|$)")
        .map_err(|e| OpsError::runtime_error(format!("regex error: {e}")))?;

    let mut kept = String::with_capacity(raw.len());
    let mut dropped = Vec::new();
    for line in raw.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            kept.push_str(line);
        } else if line_re.is_match(line.trim_end_matches(['\r', '\n'])) {
            dropped.push(Value::String(line.trim_end().to_owned()));
        } else {
            kept.push_str(line);
        }
    }
    if dropped.is_empty() {
        return Err(OpsError::runtime_error(format!(
            "no tofu-search line found in {req_path} — the exemption list is out of sync with requirements.txt"
        )));
    }
    let out_path = Path::new(workdir).join("requirements.build.txt");
    fs::write(&out_path, kept)
        .map_err(|e| OpsError::os_error(format!("failed to write {}: {e}", out_path.display())))?;
    Ok(json!({
        "out_path": out_path.to_string_lossy(),
        "dropped": dropped,
    }))
}

pub fn op_read_version(payload: &Value) -> OpsResult<Value> {
    let repo_root = payload
        .get("repo_root")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing repo_root"))?;
    let path = Path::new(repo_root).join("VERSION");
    let raw = fs::read_to_string(&path)
        .map_err(|e| OpsError::os_error(format!("failed to read {}: {e}", path.display())))?;
    let v = raw.trim();
    if v.is_empty() {
        return Err(OpsError::runtime_error("VERSION file is empty"));
    }
    Ok(Value::String(v.to_owned()))
}

pub fn op_sha256_file(payload: &Value) -> OpsResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing path"))?;
    Ok(Value::String(file_sha256(Path::new(path))?))
}

pub fn op_smoke_env(payload: &Value) -> OpsResult<Value> {
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;
    let mut env = Map::new();
    if let Some(inherited) = payload.get("inherited_env").and_then(Value::as_object) {
        for (k, v) in inherited {
            if k.starts_with("PG") || SMOKE_BLOCKED_KEYS.contains(&k.as_str()) {
                continue;
            }
            if let Some(s) = v.as_str() {
                env.insert(k.clone(), Value::String(s.to_owned()));
            }
        }
    }
    env.insert("TOFU_SMOKE".into(), json!("1"));
    env.insert("TOFU_DEPLOYMENT_MODE".into(), json!("personal"));
    env.insert("TOFU_PROCESS_ROLE".into(), json!("all"));
    env.insert("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE".into(), json!("1"));
    let root = Path::new(workdir).join("smoke-authority");
    env.insert(
        "TOFU_STORAGE_PROJECT_ROOT".into(),
        Value::String(root.to_string_lossy().into_owned()),
    );
    Ok(Value::Object(env))
}

pub fn op_smoke_finalize(payload: &Value) -> OpsResult<Value> {
    let dist = payload
        .get("dist")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing dist"))?;
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;
    let returncode = payload
        .get("returncode")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");

    let err_re = Regex::new(r"Traceback|ModuleNotFoundError|ImportError")
        .map_err(|e| OpsError::runtime_error(format!("regex error: {e}")))?;
    if returncode != 0 || !stdout.contains("TOFU_SMOKE_OK") || err_re.is_match(stderr) {
        return Err(OpsError::runtime_error(format!(
            "boot smoke failed (rc={returncode}) — see build.log"
        )));
    }

    let tofu_dir = Path::new(dist).join("Tofu");
    for residue in SMOKE_RESIDUES {
        let p = tofu_dir.join(residue);
        if p.exists() {
            let _ = fs::remove_dir_all(&p);
        }
    }

    let staging = Path::new(workdir).join("staging");
    copy_dir_recursive(&tofu_dir, &staging.join("Tofu"))?;
    Ok(Value::String(staging.to_string_lossy().into_owned()))
}

pub fn op_pack_artifact(payload: &Value) -> OpsResult<Value> {
    let dist = payload
        .get("dist")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing dist"))?;
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing store_dir"))?;
    let version = payload
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing version"))?;
    let sha = payload.get("sha").and_then(Value::as_str).unwrap_or("");

    let name = artifact_name(version);
    let dest = Path::new(store_dir).join(&name);
    let dest_part = Path::new(store_dir).join(format!("{name}.part"));
    let src_tofu = Path::new(dist).join("Tofu");

    let pack_res: OpsResult<()> = (|| {
        let fh = File::create(&dest_part).map_err(|e| {
            OpsError::os_error(format!("failed to create {}: {e}", dest_part.display()))
        })?;
        let encoder = GzEncoder::new(fh, Compression::default());
        let mut tar_builder = tar::Builder::new(encoder);
        tar_builder.follow_symlinks(false);
        tar_builder
            .append_dir_all("Tofu", &src_tofu)
            .map_err(|e| OpsError::os_error(format!("tar pack failed: {e}")))?;
        let encoder = tar_builder
            .into_inner()
            .map_err(|e| OpsError::os_error(format!("tar finish failed: {e}")))?;
        let fh = encoder
            .finish()
            .map_err(|e| OpsError::os_error(format!("gzip finish failed: {e}")))?;
        fh.sync_all()
            .map_err(|e| OpsError::os_error(format!("fsync failed: {e}")))?;
        drop(fh);
        fs::rename(&dest_part, &dest)
            .map_err(|e| OpsError::os_error(format!("replace failed: {e}")))?;
        Ok(())
    })();

    if let Err(e) = pack_res {
        let _ = fs::remove_file(&dest_part);
        return Err(e);
    }

    let size = fs::metadata(&dest)
        .map_err(|e| OpsError::os_error(format!("stat failed: {e}")))?
        .len();
    let sha256 = file_sha256(&dest)?;

    let mut bundled_node = Value::Null;
    for rel in [
        Path::new("Tofu").join("_internal").join("tofu-node"),
        Path::new("Tofu").join("tofu-node"),
    ] {
        let cand = Path::new(dist).join(rel);
        if is_executable_file(&cand) {
            bundled_node = Value::String(cand.to_string_lossy().into_owned());
            break;
        }
    }

    Ok(json!({
        "entry": {
            "os": "linux",
            "arch": "x86_64",
            "label": "Linux archive",
            "filename": name,
            "size": size,
            "sha256": sha256,
            "source": "built",
            "version": version,
            "fetched_at": now_unix_f64(),
            "git_sha": sha,
        },
        "bundled_node": bundled_node,
    }))
}

pub fn op_rust_node_prep(payload: &Value) -> OpsResult<Value> {
    let src = payload
        .get("src")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing src"))?;
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;
    let manifest = Path::new(src)
        .join("packages")
        .join("tofu-node")
        .join("Cargo.toml");
    let target_dir = Path::new(workdir).join("cargo-node-target");
    let mut env = match payload.get("inherited_env").and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => Map::new(),
    };
    env.insert(
        "CARGO_TARGET_DIR".into(),
        Value::String(target_dir.to_string_lossy().into_owned()),
    );
    Ok(json!({
        "manifest": manifest.to_string_lossy(),
        "manifest_exists": manifest.is_file(),
        "target_dir": target_dir.to_string_lossy(),
        "env": Value::Object(env),
    }))
}

pub fn op_rust_node_stage(payload: &Value) -> OpsResult<Value> {
    let src = payload
        .get("src")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing src"))?;
    let target_dir = payload
        .get("target_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing target_dir"))?;
    let built = Path::new(target_dir).join("release").join("tofu-node");
    if !built.is_file() {
        return Err(OpsError::runtime_error(
            "cargo build produced no tofu-node binary",
        ));
    }
    let expected = Path::new(src)
        .join("packages")
        .join("tofu-node")
        .join("target")
        .join("release")
        .join("tofu-node");
    if let Some(parent) = expected.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", parent.display())))?;
    }
    fs::copy(&built, &expected).map_err(|e| OpsError::os_error(format!("copy tofu-node: {e}")))?;
    Ok(Value::String(expected.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_naming_and_smoke_env() {
        assert_eq!(artifact_name("0.16.0"), "Tofu-0.16.0-linux-x86_64.tar.gz");
        assert_eq!(
            node_artifact_name("0.16.0", "x86_64"),
            "tofu-node-0.16.0-linux-x86_64"
        );

        let env = op_smoke_env(&json!({
            "workdir": "/tmp/w",
            "inherited_env": {
                "PGHOST": "db",
                "TOFU_POSTGRES_DSN_FILE": "/secret",
                "PATH": "/usr/bin"
            }
        }))
        .unwrap();
        let obj = env.as_object().unwrap();
        assert!(!obj.contains_key("PGHOST"));
        assert!(!obj.contains_key("TOFU_POSTGRES_DSN_FILE"));
        assert_eq!(obj["PATH"], "/usr/bin");
        assert_eq!(obj["TOFU_SMOKE"], "1");
        assert_eq!(obj["TOFU_DEPLOYMENT_MODE"], "personal");
    }
}
