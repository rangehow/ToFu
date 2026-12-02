#![forbid(unsafe_code)]
//! Payload assembly domain logic: uv.lock TOML parsing, requirement splitting,
//! build constraints, site-packages host metadata scrubbing, distribution
//! inspection, and pure-Python sdist verification.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::error::{RpcError, RpcResult};

use super::req_str;

fn payload_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("PayloadError", msg)
}

fn load_lock_value(payload: &Value) -> RpcResult<Value> {
    if let Some(lock) = payload.get("lock") {
        if !lock.is_null() {
            return Ok(lock.clone());
        }
    }
    let toml_text = if let Some(s) = payload.get("lock_toml").and_then(Value::as_str) {
        s.to_string()
    } else if let Some(path) = payload.get("lock_path").and_then(Value::as_str) {
        fs::read_to_string(path)
            .map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?
    } else {
        return Err(RpcError::value_error(
            "missing lock, lock_toml, or lock_path",
        ));
    };
    let parsed: toml::Value = toml::from_str(&toml_text)
        .map_err(|e| payload_error(format!("invalid uv.lock TOML: {e}")))?;
    serde_json::to_value(parsed)
        .map_err(|e| payload_error(format!("failed converting uv.lock TOML: {e}")))
}

fn split_pkg_name(head: &str) -> String {
    let end = head
        .find(|c: char| matches!(c, '=' | '<' | '>' | '!' | '~' | ';' | '[') || c.is_whitespace())
        .unwrap_or(head.len());
    head[..end].to_lowercase().replace('_', "-")
}

pub fn op_split_requirements(payload: &Value) -> RpcResult<Value> {
    let exported = req_str(payload, "exported")?;
    let lock = load_lock_value(payload)?;
    let packages = lock
        .get("package")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::key_error("package"))?;

    let mut sdist_only: HashSet<String> = HashSet::new();
    for pkg in packages {
        let Some(obj) = pkg.as_object() else {
            continue;
        };
        let has_version = obj.contains_key("version");
        let has_wheels = obj
            .get("wheels")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let has_sdist = obj.contains_key("sdist");
        if has_version && !has_wheels && has_sdist {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                sdist_only.insert(name.to_string());
            }
        }
    }

    let mut wheels: Vec<String> = Vec::new();
    let mut sdists: Vec<String> = Vec::new();
    let mut sdist_names: Vec<String> = Vec::new();
    let mut workspace: Vec<String> = Vec::new();
    let mut block: Vec<String> = Vec::new();

    let flush = |block: &mut Vec<String>,
                 wheels: &mut Vec<String>,
                 sdists: &mut Vec<String>,
                 sdist_names: &mut Vec<String>,
                 workspace: &mut Vec<String>| {
        if block.is_empty() {
            return;
        }
        let head = block[0].trim();
        if head.starts_with("./") {
            let before_semi = head.split_once(';').map_or(head, |(h, _)| h);
            let cleaned = before_semi.trim().trim_end_matches('\\').trim();
            workspace.push(cleaned.to_string());
        } else {
            let name = split_pkg_name(head);
            if sdist_only.contains(&name) {
                sdists.extend(block.iter().cloned());
                sdist_names.push(name);
            } else {
                wheels.extend(block.iter().cloned());
            }
        }
        block.clear();
    };

    for line in exported.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if !line.chars().next().is_some_and(char::is_whitespace) {
            flush(
                &mut block,
                &mut wheels,
                &mut sdists,
                &mut sdist_names,
                &mut workspace,
            );
        }
        block.push(line.to_string());
    }
    flush(
        &mut block,
        &mut wheels,
        &mut sdists,
        &mut sdist_names,
        &mut workspace,
    );
    sdist_names.sort();

    Ok(json!({
        "wheels": wheels,
        "sdists": sdists,
        "sdist_names": sdist_names,
        "workspace": workspace,
    }))
}

pub fn op_build_constraints(payload: &Value) -> RpcResult<Value> {
    let lock = load_lock_value(payload)?;
    let packages = lock
        .get("package")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::key_error("package"))?;

    let mut sorted: Vec<&serde_json::Map<String, Value>> =
        packages.iter().filter_map(Value::as_object).collect();
    sorted.sort_by(|a, b| {
        let na = a.get("name").and_then(Value::as_str).unwrap_or("");
        let nb = b.get("name").and_then(Value::as_str).unwrap_or("");
        na.cmp(nb)
    });

    let mut rows: Vec<String> = Vec::new();
    for pkg in sorted {
        let name = pkg.get("name").and_then(Value::as_str).unwrap_or("");
        if name != "setuptools" && name != "wheel" {
            continue;
        }
        let Some(wheels) = pkg.get("wheels").and_then(Value::as_array) else {
            continue;
        };
        if wheels.is_empty() {
            continue;
        }
        let version = pkg
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("version"))?;
        let mut hashes = Vec::with_capacity(wheels.len());
        for wheel in wheels {
            let hash = wheel
                .get("hash")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("hash"))?;
            hashes.push(format!("--hash={hash}"));
        }
        rows.push(format!("{name}=={version} {}", hashes.join(" ")));
    }
    let mut out = rows.join("\n");
    out.push('\n');
    Ok(Value::String(out))
}

fn split_lines_keepends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            lines.push(&text[start..=i]);
            i += 1;
            start = i;
        } else if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                lines.push(&text[start..=i + 1]);
                i += 2;
            } else {
                lines.push(&text[start..=i]);
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn dist_info_children(site: &Path, filename: &str) -> RpcResult<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    let entries = fs::read_dir(site)
        .map_err(|e| RpcError::os_error(format!("read_dir {}: {e}", site.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| RpcError::os_error(format!("read_dir {}: {e}", site.display())))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".dist-info") {
            continue;
        }
        let target = entry.path().join(filename);
        if target.is_file() {
            found.push((name, target));
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(found)
}

pub fn op_drop_build_host_metadata(payload: &Value) -> RpcResult<Value> {
    let site = Path::new(req_str(payload, "site")?);
    let bin_dir = site.join("bin");
    if bin_dir.exists() {
        fs::remove_dir_all(&bin_dir)
            .map_err(|e| RpcError::os_error(format!("remove {}: {e}", bin_dir.display())))?;
    }
    for (dir_name, record_path) in dist_info_children(site, "RECORD")? {
        if let Some(parent) = record_path.parent() {
            let cache = parent.join("uv_cache.json");
            if cache.exists() {
                fs::remove_file(&cache)
                    .map_err(|e| RpcError::os_error(format!("unlink {}: {e}", cache.display())))?;
            }
        }
        let dropped = format!("{dir_name}/uv_cache.json");
        let raw = fs::read_to_string(&record_path)
            .map_err(|e| RpcError::os_error(format!("read {}: {e}", record_path.display())))?;
        let lines = split_lines_keepends(&raw);
        let kept: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| {
                let first_col = line.split_once(',').map_or(*line, |(c, _)| c);
                !line.starts_with("bin/") && first_col != dropped
            })
            .collect();
        if kept.len() != lines.len() {
            fs::write(&record_path, kept.concat())
                .map_err(|e| RpcError::os_error(format!("write {}: {e}", record_path.display())))?;
        }
    }
    Ok(Value::Null)
}

pub fn op_installed_distributions(payload: &Value) -> RpcResult<Value> {
    let site = Path::new(req_str(payload, "site")?);
    let mut rows = Vec::new();
    for (dir_name, wheel_path) in dist_info_children(site, "WHEEL")? {
        let dist = dir_name.strip_suffix(".dist-info").unwrap_or(&dir_name);
        let (name, version) = match dist.rsplit_once('-') {
            Some((n, v)) => (n, v),
            None => ("", dist),
        };
        let text = fs::read_to_string(&wheel_path)
            .map_err(|e| RpcError::os_error(format!("read {}: {e}", wheel_path.display())))?;
        let tags: Vec<String> = text
            .lines()
            .filter_map(|line| {
                line.strip_prefix("Tag:")
                    .map(|rest| rest.trim().to_string())
            })
            .collect();
        let pure = text.contains("Root-Is-Purelib: true");
        rows.push(json!({
            "name": name,
            "version": version,
            "tags": tags,
            "pure": pure,
        }));
    }
    Ok(Value::Array(rows))
}

pub fn op_require_pure(payload: &Value) -> RpcResult<Value> {
    let distributions = payload
        .get("distributions")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("distributions must be a list"))?;
    let names = payload
        .get("names")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("names must be a list"))?;

    let mut wanted: HashSet<String> = HashSet::new();
    for n in names {
        let s = n
            .as_str()
            .ok_or_else(|| RpcError::type_error("name must be a string"))?;
        wanted.insert(s.to_lowercase().replace('-', "_"));
    }

    for row in distributions {
        let obj = row
            .as_object()
            .ok_or_else(|| RpcError::type_error("distribution row must be an object"))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("name"))?;
        let pure = obj.get("pure").and_then(Value::as_bool).unwrap_or(false);
        if wanted.contains(&name.to_lowercase().replace('-', "_")) && !pure {
            let tags: Vec<&str> = obj
                .get("tags")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            return Err(payload_error(format!(
                "{name} has no wheel for the target and its sdist builds a native extension ({})",
                tags.join(", ")
            )));
        }
    }
    Ok(Value::Null)
}

pub fn op_validate_payload_lock(payload: &Value) -> RpcResult<Value> {
    let tofu_dir = Path::new(req_str(payload, "tofu_dir")?);
    let python_minor = req_str(payload, "python_minor")?;
    let pbs_version = req_str(payload, "pbs_version")?;
    let uv_version = req_str(payload, "uv_version")?;

    let py_ver_path = tofu_dir.join(".python-version");
    let py_ver = fs::read_to_string(&py_ver_path)
        .map_err(|e| RpcError::os_error(format!("read {}: {e}", py_ver_path.display())))?;
    let prefix = format!("{python_minor}.");
    if py_ver.trim() != python_minor || !pbs_version.starts_with(&prefix) {
        return Err(payload_error(format!(
            ".python-version and pinned CPython {pbs_version} disagree"
        )));
    }

    let lock_path = tofu_dir.join("uv.lock");
    let lock_text = fs::read_to_string(&lock_path)
        .map_err(|e| RpcError::os_error(format!("read {}: {e}", lock_path.display())))?;
    let parsed: toml::Value = toml::from_str(&lock_text)
        .map_err(|e| payload_error(format!("invalid uv.lock TOML: {e}")))?;
    let lock_uv = parsed
        .get("package")
        .and_then(toml::Value::as_array)
        .and_then(|pkgs| {
            pkgs.iter().find_map(|pkg| {
                let name = pkg.get("name").and_then(toml::Value::as_str)?;
                if name == "uv" {
                    pkg.get("version").and_then(toml::Value::as_str)
                } else {
                    None
                }
            })
        });
    if lock_uv != Some(uv_version) {
        let shown = lock_uv.unwrap_or("None");
        return Err(payload_error(format!(
            "uv.lock pins uv {shown}, pins.json pins {uv_version}; run resolve"
        )));
    }
    Ok(Value::Null)
}

pub fn op_remove_bytecode(payload: &Value) -> RpcResult<Value> {
    let root = Path::new(req_str(payload, "root")?);
    let mut pycache_dirs: Vec<PathBuf> = Vec::new();
    let mut pyc_files: Vec<PathBuf> = Vec::new();

    for entry in WalkDir::new(root).into_iter().filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy();
        if entry.file_type().is_dir() && name == "__pycache__" {
            pycache_dirs.push(entry.into_path());
        } else if entry.file_type().is_file() && name.ends_with(".pyc") {
            pyc_files.push(entry.into_path());
        }
    }
    pycache_dirs.sort();
    pycache_dirs.reverse();
    for dir in pycache_dirs {
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .map_err(|e| RpcError::os_error(format!("remove {}: {e}", dir.display())))?;
        }
    }
    for file in pyc_files {
        if file.exists() {
            fs::remove_file(&file)
                .map_err(|e| RpcError::os_error(format!("unlink {}: {e}", file.display())))?;
        }
    }
    Ok(Value::Null)
}

#[cfg(unix)]
fn set_mode_0755(path: &Path) -> RpcResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|e| RpcError::os_error(format!("chmod {}: {e}", path.display())))
}

#[cfg(not(unix))]
fn set_mode_0755(_path: &Path) -> RpcResult<()> {
    Ok(())
}

pub fn op_wheelhouse_requirements(payload: &Value) -> RpcResult<Value> {
    let wheelhouse = Path::new(req_str(payload, "wheelhouse")?);
    let mut names: Vec<String> = Vec::new();
    for entry in fs::read_dir(wheelhouse)
        .map_err(|e| RpcError::os_error(format!("read_dir {}: {e}", wheelhouse.display())))?
    {
        let entry = entry
            .map_err(|e| RpcError::os_error(format!("read_dir {}: {e}", wheelhouse.display())))?;
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.ends_with(".whl") {
            names.push(fname);
        }
    }
    names.sort();
    let mut reqs = Vec::with_capacity(names.len());
    for fname in names {
        let mut parts = fname.split('-');
        let name = parts.next().unwrap_or("");
        let version = parts.next().unwrap_or("");
        reqs.push(Value::String(format!("{name}=={version}")));
    }
    Ok(Value::Array(reqs))
}

pub fn op_stage_payload_binaries(payload: &Value) -> RpcResult<Value> {
    let stage = Path::new(req_str(payload, "stage")?);
    let launcher = Path::new(req_str(payload, "launcher")?);
    let uv_root = Path::new(req_str(payload, "uv_root")?);
    let triple = req_str(payload, "triple")?;
    let library_name = req_str(payload, "library_name")?;

    let bin_dir = stage.join("bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|e| RpcError::os_error(format!("mkdir {}: {e}", bin_dir.display())))?;

    let copy_exec = |src: &Path, dst: &Path| -> RpcResult<()> {
        fs::copy(src, dst).map_err(|e| {
            RpcError::os_error(format!("copy {} -> {}: {e}", src.display(), dst.display()))
        })?;
        set_mode_0755(dst)
    };

    copy_exec(launcher, &bin_dir.join("tofu-local-kernel"))?;
    let uv_dir = uv_root.join(format!("uv-{triple}"));
    for name in ["uv", "uvx"] {
        copy_exec(&uv_dir.join(name), &bin_dir.join(name))?;
    }

    let tofudb_record = match payload.get("tofudb").and_then(Value::as_str) {
        None => Value::Null,
        Some(tdb_str) => {
            let tdb = Path::new(tdb_str);
            let mut rec = serde_json::Map::new();
            let mut candidates: Vec<(PathBuf, &str)> = vec![(tdb.to_path_buf(), "tofu-db")];
            if let Some(parent) = tdb.parent() {
                candidates.push((parent.join(library_name), library_name));
            }
            for (src, name) in candidates {
                if !src.is_file() {
                    continue;
                }
                let dst = bin_dir.join(name);
                copy_exec(&src, &dst)?;
                let (sha, _) = super::tree::sha256_file_internal(&dst)?;
                rec.insert(name.to_string(), Value::String(sha));
            }
            Value::Object(rec)
        }
    };

    let version_path = stage.join("tofu").join("VERSION");
    let version = fs::read_to_string(&version_path)
        .map_err(|e| RpcError::os_error(format!("read {}: {e}", version_path.display())))?
        .trim()
        .to_string();

    Ok(json!({
        "tofudb": tofudb_record,
        "version": version,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_requirements_and_constraints() {
        let lock_toml = r#"
[[package]]
name = "setuptools"
version = "70.0.0"
wheels = [{ hash = "sha256:aaa" }]

[[package]]
name = "wheel"
version = "0.43.0"
wheels = [{ hash = "sha256:bbb" }]

[[package]]
name = "pure-sdist"
version = "1.2.3"
sdist = { url = "https://example.invalid/pure-sdist-1.2.3.tar.gz" }

[[package]]
name = "normal-pkg"
version = "2.0.0"
wheels = [{ hash = "sha256:ccc" }]
"#;
        let exported = "\
# comment
normal_pkg==2.0.0 \\
    --hash=sha256:ccc
pure_sdist==1.2.3 \\
    --hash=sha256:ddd
./packages/tofu-local ; python_version >= '3.12'
";
        let split = op_split_requirements(&json!({
            "exported": exported,
            "lock_toml": lock_toml,
        }))
        .unwrap();
        assert_eq!(split["sdist_names"], json!(["pure-sdist"]));
        assert_eq!(split["workspace"], json!(["./packages/tofu-local"]));
        assert_eq!(split["wheels"].as_array().unwrap().len(), 2);
        assert_eq!(split["sdists"].as_array().unwrap().len(), 2);

        let constraints = op_build_constraints(&json!({"lock_toml": lock_toml})).unwrap();
        assert_eq!(
            constraints,
            "setuptools==70.0.0 --hash=sha256:aaa\nwheel==0.43.0 --hash=sha256:bbb\n"
        );
    }

    #[test]
    fn drop_host_metadata_and_installed_distributions() {
        let tmp =
            std::env::temp_dir().join(format!("tofu_ops_payload_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let info = tmp.join("demo-1.0.dist-info");
        fs::create_dir_all(&info).unwrap();
        fs::create_dir_all(tmp.join("bin")).unwrap();
        fs::write(tmp.join("bin/demo"), "#!/build/host/python3\n").unwrap();
        fs::write(info.join("uv_cache.json"), r#"{"timestamp": 1}"#).unwrap();
        fs::write(
            info.join("RECORD"),
            "bin/demo,sha256=abc,22\ndemo/__init__.py,sha256=def,0\ndemo-1.0.dist-info/uv_cache.json,sha256=ghi,16\ndemo-1.0.dist-info/RECORD,,\n",
        )
        .unwrap();
        fs::write(
            info.join("WHEEL"),
            "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
        )
        .unwrap();

        op_drop_build_host_metadata(&json!({"site": tmp.to_string_lossy()})).unwrap();
        assert!(!tmp.join("bin").exists());
        assert!(!info.join("uv_cache.json").exists());
        assert_eq!(
            fs::read_to_string(info.join("RECORD")).unwrap(),
            "demo/__init__.py,sha256=def,0\ndemo-1.0.dist-info/RECORD,,\n"
        );

        let dists = op_installed_distributions(&json!({"site": tmp.to_string_lossy()})).unwrap();
        assert_eq!(
            dists,
            json!([{"name": "demo", "version": "1.0", "tags": ["py3-none-any"], "pure": true}])
        );
        op_require_pure(&json!({"distributions": dists, "names": ["demo"]})).unwrap();
        let _ = fs::remove_dir_all(&tmp);
    }
}
