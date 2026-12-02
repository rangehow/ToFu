//! Reproducible offline base-disk lock validation, seed planning, and metadata (`rootless_vm/base_disk.py`).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use url::Url;

use crate::error::{OpsError, OpsResult};

use super::common::{
    atomic_write_private_json, expand_user, make_absolute, map_io_err, mkdir_p_mode, opt_i64,
    opt_str, py_repr_str, req_str, sha256_bytes, sha256_file, sha512_file,
};
use super::host_paths::{validate_host_path_inner, HostPathContext};

const ALPINE_HOST: &str = "dl-cdn.alpinelinux.org";
const MAX_IMAGE_BYTES: i64 = 2 * 1024 * 1024 * 1024;
const MAX_PACKAGE_BYTES: i64 = 128 * 1024 * 1024;
const MAX_PACKAGES_BYTES: i64 = 512 * 1024 * 1024;

const CLOUD_INIT_USER_DATA: &str = "\
#cloud-config
hostname: rootless-vm-builder
ssh_pwauth: false
disable_root: true
package_update: false
runcmd:
  - [ sh, -c, \"exec >/dev/ttyS0 2>&1; set -eux; \
trap 'sync; poweroff -f' EXIT; mkdir -p /mnt/rootless-seed \
/var/lib/rootless-vm; printf 'seed-mounted-pending\\n' > \
/var/lib/rootless-vm/provision-stage; \
mount -t iso9660 -o ro /dev/sr0 /mnt/rootless-seed; \
printf 'seed-mounted\\n' > /var/lib/rootless-vm/provision-stage; \
cd /mnt/rootless-seed/packages; sha256sum -c SHA256SUMS; \
printf 'packages-verified\\n' > /var/lib/rootless-vm/provision-stage; \
apk add --no-network ./*.apk; printf 'packages-installed\\n' > \
/var/lib/rootless-vm/provision-stage; \
for service in cloud-init-local cloud-init cloud-config cloud-final; do \
rc-update del $service boot 2>/dev/null || true; \
rc-update del $service default 2>/dev/null || true; done; \
rc-update add qemu-guest-agent default; rc-update add docker default; \
printf 'services-enabled\\n' > /var/lib/rootless-vm/provision-stage; \
printf 'rootless-vm-base-v1\\n' > /var/lib/rootless-vm/provisioned\" ]
";

const VERIFY_SCRIPT: &str = "\
if test \"$(cat /var/lib/rootless-vm/provisioned 2>/dev/null)\" != rootless-vm-base-v1; then \
echo stage=$(cat /var/lib/rootless-vm/provision-stage 2>/dev/null || echo missing); \
rc-service qemu-guest-agent status || true; \
rc-service docker status || true; docker info || true; \
tail -n 20 /var/log/messages 2>/dev/null || true; \
echo final-stage=$(cat /var/lib/rootless-vm/provision-stage 2>/dev/null || echo missing); \
exit 1; fi; \
docker --version && runc --version | head -n 1 \
&& rc-service qemu-guest-agent status \
&& timeout 180 sh -c 'until docker info >/dev/null 2>&1; do sleep 2; done'";

fn hex_256_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").unwrap())
}

fn hex_512_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{128}$").unwrap())
}

fn safe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._+-]{0,199}$").unwrap())
}

fn base_disk_private_dir_inner(
    raw: &str,
    label: &str,
    cwd: Option<&str>,
    ctx: &HostPathContext,
) -> OpsResult<PathBuf> {
    let expanded_abs = make_absolute(&expand_user(raw, Some(&ctx.home)), cwd);
    let candidate = validate_host_path_inner(&expanded_abs.to_string_lossy(), ctx)?;
    if let Ok(lmeta) = fs::symlink_metadata(&candidate) {
        if lmeta.file_type().is_symlink() {
            return Err(OpsError::value_error(format!(
                "{label} must not be a symbolic link: {}",
                candidate.display()
            )));
        }
    }
    mkdir_p_mode(&candidate, 0o700)?;
    let path = fs::canonicalize(&candidate).map_err(|e| map_io_err(e, &candidate))?;
    let meta = fs::metadata(&path).map_err(|e| map_io_err(e, &path))?;
    if !meta.is_dir() || (meta.mode() & 0o077) != 0 {
        return Err(OpsError::permission_error(format!(
            "{label} must be a private directory: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn parse_locked_download(value: Option<&Value>, image: bool) -> OpsResult<(Value, String, i64)> {
    let Some(obj) = value.and_then(Value::as_object) else {
        return Err(OpsError::value_error(
            "base disk lock entries must be objects",
        ));
    };
    let name = match obj.get("name").and_then(Value::as_str) {
        Some(n) if safe_name_re().is_match(n) => n,
        other => {
            let rendered = other
                .map(py_repr_str)
                .unwrap_or_else(|| format!("{:?}", obj.get("name")));
            return Err(OpsError::value_error(format!(
                "unsafe locked download name: {rendered}"
            )));
        }
    };
    if !image && !name.ends_with(".apk") {
        return Err(OpsError::value_error(format!(
            "locked package is not an APK: {name}"
        )));
    }
    let url_str = obj.get("url").and_then(Value::as_str).unwrap_or("");
    let parsed_ok = match Url::parse(url_str) {
        Ok(u) => {
            u.scheme() == "https"
                && u.host_str() == Some(ALPINE_HOST)
                && u.username().is_empty()
                && u.password().is_none()
                && !url_str
                    .split("://")
                    .nth(1)
                    .unwrap_or("")
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .contains('@')
                && u.query().is_none()
                && u.fragment().is_none()
        }
        Err(_) => false,
    };
    if !parsed_ok {
        return Err(OpsError::value_error(format!(
            "locked download must use the official Alpine host: {}",
            py_repr_str(url_str)
        )));
    }
    let algorithm = if image { "sha512" } else { "sha256" };
    let digest_re = if image { hex_512_re() } else { hex_256_re() };
    let Some(digest) = obj.get(algorithm).and_then(Value::as_str) else {
        return Err(OpsError::value_error(format!(
            "invalid locked {algorithm} for {name}"
        )));
    };
    if !digest_re.is_match(digest) {
        return Err(OpsError::value_error(format!(
            "invalid locked {algorithm} for {name}"
        )));
    }
    let limit = if image {
        MAX_IMAGE_BYTES
    } else {
        MAX_PACKAGE_BYTES
    };
    let size = obj
        .get("size")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .filter(|&s| s > 0 && s <= limit)
        .ok_or_else(|| {
            OpsError::value_error(format!(
                "invalid locked size for {name}: {:?}",
                obj.get("size")
            ))
        })?;

    Ok((
        json!({
            "name": name,
            "url": url_str,
            "digest": digest,
            "algorithm": algorithm,
            "size": size,
        }),
        name.to_string(),
        size,
    ))
}

pub fn op_base_disk_private_dir(payload: &Value) -> OpsResult<Value> {
    let raw = req_str(payload, "path")?;
    let label = req_str(payload, "label")?;
    let cwd = opt_str(payload, "cwd");
    let ctx = HostPathContext::from_payload(payload)?;
    let path = base_disk_private_dir_inner(raw, label, cwd, &ctx)?;
    Ok(json!({ "path": path.to_string_lossy() }))
}

pub fn op_base_disk_digest(payload: &Value) -> OpsResult<Value> {
    let path_str = req_str(payload, "path")?;
    let algorithm = req_str(payload, "algorithm")?;
    let p = Path::new(path_str);
    let hex = match algorithm {
        "sha256" => sha256_file(p)?,
        "sha512" => sha512_file(p)?,
        _ => {
            return Err(OpsError::value_error(format!(
                "unsupported digest algorithm: {algorithm}"
            )))
        }
    };
    Ok(json!({ "digest": hex }))
}

pub fn op_base_disk_load_lock(payload: &Value) -> OpsResult<Value> {
    let path_str = req_str(payload, "path")?;
    let home = opt_str(payload, "home");
    let expanded = expand_user(path_str, home);
    let lock_path = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    let raw = fs::read(&lock_path).map_err(|e| map_io_err(e, &lock_path))?;
    let value: Value = serde_json::from_slice(&raw).map_err(|_| {
        OpsError::value_error(format!(
            "invalid base disk lock JSON: {}",
            lock_path.display()
        ))
    })?;
    let Some(obj) = value.as_object() else {
        return Err(OpsError::value_error("unsupported base disk lock schema"));
    };
    let schema_ok = obj
        .get("schema")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        == Some(1);
    if !schema_ok {
        return Err(OpsError::value_error("unsupported base disk lock schema"));
    }
    if obj.get("platform").and_then(Value::as_str) != Some("linux/amd64") {
        return Err(OpsError::value_error(
            "base disk lock platform must be linux/amd64",
        ));
    }
    let (image_val, _, _) = parse_locked_download(obj.get("image"), true)?;
    let Some(pkg_rows) = obj.get("packages").and_then(Value::as_array) else {
        return Err(OpsError::value_error(
            "base disk lock must contain packages",
        ));
    };
    if pkg_rows.is_empty() {
        return Err(OpsError::value_error(
            "base disk lock must contain packages",
        ));
    }
    let mut packages: Vec<Value> = Vec::with_capacity(pkg_rows.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(pkg_rows.len());
    let mut total_size: i64 = 0;
    for row in pkg_rows {
        let (pkg_val, name, size) = parse_locked_download(Some(row), false)?;
        if !seen.insert(name) {
            return Err(OpsError::value_error(
                "base disk lock contains duplicate package names",
            ));
        }
        total_size += size;
        packages.push(pkg_val);
    }
    if total_size > MAX_PACKAGES_BYTES {
        return Err(OpsError::value_error(
            "locked APK set exceeds the 512 MiB safety limit",
        ));
    }
    Ok(json!({
        "image": image_val,
        "packages": packages,
        "digest": sha256_bytes(&raw),
    }))
}

pub fn op_base_disk_seed_plan(payload: &Value) -> OpsResult<Value> {
    let ctx = HostPathContext::from_payload(payload)?;
    let cwd = opt_str(payload, "cwd");
    let output_raw = req_str(payload, "output")?;
    let instance_id = req_str(payload, "instance_id")?;
    let expanded_abs = make_absolute(&expand_user(output_raw, Some(&ctx.home)), cwd);
    let output_path = validate_host_path_inner(&expanded_abs.to_string_lossy(), &ctx)?;
    if output_path.exists()
        || fs::symlink_metadata(&output_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(OpsError::value_error(format!(
            "refusing to overwrite seed ISO: {}",
            output_path.display()
        )));
    }
    if let Some(parent) = output_path.parent() {
        mkdir_p_mode(parent, 0o700)?;
    }

    let packages = payload
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("missing array 'packages'"))?;
    let mut sums = String::new();
    let mut file_entries: Vec<Value> = Vec::with_capacity(packages.len());
    for (index, item) in packages.iter().enumerate() {
        let name = req_str(item, "name")?;
        let digest = req_str(item, "digest")?;
        let path = req_str(item, "path")?;
        sums.push_str(&format!("{digest}  {name}\n"));
        file_entries.push(json!({
            "path": path,
            "iso_path": format!("/PACKAGES/P{index:07}.APK;1"),
            "rr_name": name,
            "joliet_path": format!("/packages/{name}"),
        }));
    }
    let meta_data = format!("instance-id: {instance_id}\nlocal-hostname: rootless-vm-builder\n");
    Ok(json!({
        "output_path": output_path.to_string_lossy(),
        "user_data": CLOUD_INIT_USER_DATA,
        "meta_data": meta_data,
        "sums": sums,
        "file_entries": file_entries,
    }))
}

pub fn op_base_disk_build_plan(payload: &Value) -> OpsResult<Value> {
    let ctx = HostPathContext::from_payload(payload)?;
    let cwd = opt_str(payload, "cwd");
    let disk_size_gib = opt_i64(payload, "disk_size_gib").unwrap_or(0);
    if !(4..=1024).contains(&disk_size_gib) {
        return Err(OpsError::value_error(
            "base disk size must be between 4 and 1024 GiB",
        ));
    }
    let has_qemu_img = payload
        .get("has_qemu_img")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_qemu_img {
        return Err(OpsError::value_error(
            "qemu-img is required to build a base disk",
        ));
    }
    let output_raw = req_str(payload, "output")?;
    let target_exp = expand_user(output_raw, Some(&ctx.home));
    if target_exp.exists()
        || fs::symlink_metadata(&target_exp)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(OpsError::value_error(format!(
            "refusing to overwrite base disk: {}",
            target_exp.display()
        )));
    }
    let parent = target_exp
        .parent()
        .ok_or_else(|| OpsError::value_error("output path has no parent directory"))?;
    let file_name = target_exp
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OpsError::value_error("invalid output filename"))?;
    let output_root = base_disk_private_dir_inner(
        &parent.to_string_lossy(),
        "base disk output directory",
        cwd,
        &ctx,
    )?;
    let target = output_root.join(file_name);
    let metadata = output_root.join(format!("{file_name}.json"));
    if metadata.exists()
        || fs::symlink_metadata(&metadata)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(OpsError::value_error(format!(
            "refusing to overwrite base disk metadata: {}",
            metadata.display()
        )));
    }
    let cache = base_disk_private_dir_inner(
        req_str(payload, "cache_root")?,
        "base disk download cache",
        cwd,
        &ctx,
    )?;
    let state = base_disk_private_dir_inner(
        req_str(payload, "state_root")?,
        "base disk state root",
        cwd,
        &ctx,
    )?;
    Ok(json!({
        "output_root": output_root.to_string_lossy(),
        "target": target.to_string_lossy(),
        "metadata": metadata.to_string_lossy(),
        "cache": cache.to_string_lossy(),
        "state": state.to_string_lossy(),
        "verify_script": VERIFY_SCRIPT,
    }))
}

pub fn op_base_disk_publish_metadata(payload: &Value) -> OpsResult<Value> {
    let metadata_path = req_str(payload, "metadata_path")?;
    let doc = payload
        .get("payload")
        .ok_or_else(|| OpsError::value_error("missing 'payload'"))?;
    atomic_write_private_json(Path::new(metadata_path), doc, true, false)?;
    Ok(json!({ "ok": true }))
}
