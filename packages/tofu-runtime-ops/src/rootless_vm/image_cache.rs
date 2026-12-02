//! Digest-addressed prepared VM image cache engine (`rootless_vm/image_cache.py`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::error::{OpsError, OpsResult};

use super::common::{
    canonical_sha256, checked_regular_file, expand_user, make_absolute, map_io_err, mkdir_p_mode,
    opt_f64, opt_str, req_str, resolve_non_strict, sha256_file, shlex_quote,
};
use super::host_paths::{validate_host_path_inner, HostPathContext};

pub const SCHEMA: i64 = 4;
pub const BUILD_CONTEXT_SCHEMA: i64 = 6;
pub const MAX_BUILD_CONTEXT_BYTES: u64 = 1024 * 1024 * 1024;
pub const GUEST_NIC_SETUP: &str = "\
iface=; for path in /sys/class/net/*; do \
candidate=${path##*/}; [ -e \"$path/device\" ] && \
{ iface=$candidate; break; }; done; test -n \"$iface\" && \
ip link set \"$iface\" up && \
ip address replace 10.0.2.15/24 dev \"$iface\" && \
ip route replace default via 10.0.2.2 dev \"$iface\"";

fn cache_private_dir_inner(
    raw: &str,
    cwd: Option<&str>,
    ctx: &HostPathContext,
) -> OpsResult<PathBuf> {
    let expanded_abs = make_absolute(&expand_user(raw, Some(&ctx.home)), cwd);
    let validated = validate_host_path_inner(&expanded_abs.to_string_lossy(), ctx)?;
    if let Ok(lmeta) = fs::symlink_metadata(&validated) {
        if lmeta.file_type().is_symlink() {
            return Err(OpsError::value_error(format!(
                "cache path must not be a symbolic link: {}",
                validated.display()
            )));
        }
    }
    let resolved = resolve_non_strict(&validated);
    if resolved.exists() {
        let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
        if !meta.is_dir() || (meta.mode() & 0o077) != 0 || meta.uid() != ctx.euid {
            return Err(OpsError::permission_error(format!(
                "cache path must be an owned private directory: {}",
                resolved.display()
            )));
        }
    } else {
        mkdir_p_mode(&resolved, 0o700)?;
    }
    Ok(resolved)
}

fn normalized_sha256(expected: Option<&str>, actual: &str, label: &str) -> OpsResult<String> {
    let Some(raw) = expected else {
        return Ok(actual.to_string());
    };
    let norm = raw
        .strip_prefix("sha256:")
        .unwrap_or(raw)
        .to_ascii_lowercase();
    if norm.len() != 64 || !norm.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(OpsError::value_error(format!(
            "{label} SHA-256 must contain 64 hexadecimal digits"
        )));
    }
    if norm != actual {
        return Err(OpsError::value_error(format!("{label} SHA-256 mismatch")));
    }
    Ok(norm)
}

pub fn build_context_digest_inner(path_raw: &str, home: Option<&str>) -> OpsResult<(String, u64)> {
    let expanded = expand_user(path_raw, home);
    let root = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    if !root.is_dir() {
        return Err(OpsError::value_error(format!(
            "build_context must be a directory: {}",
            root.display()
        )));
    }
    if !root.join("Dockerfile").is_file() {
        return Err(OpsError::value_error(format!(
            "build_context has no Dockerfile: {}",
            root.display()
        )));
    }

    let mut items: Vec<(String, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&root).follow_links(false).min_depth(1) {
        let entry = entry.map_err(|e| OpsError::os_error(format!("walkdir failed: {e}")))?;
        let path = entry.path().to_path_buf();
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        items.push((rel, path));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));

    let mut digest = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 1024 * 1024];
    for (relative, item) in &items {
        let lmeta = fs::symlink_metadata(item).map_err(|e| map_io_err(e, item))?;
        if lmeta.file_type().is_symlink() {
            return Err(OpsError::value_error(format!(
                "build_context must not contain symlinks: {relative}"
            )));
        }
        let mode = lmeta.mode() & 0o7777;
        if lmeta.file_type().is_dir() {
            digest.update(format!("d\0{relative}\0{mode:o}\0").as_bytes());
            continue;
        }
        if !lmeta.file_type().is_file() {
            return Err(OpsError::value_error(format!(
                "build_context contains a non-regular file: {relative}"
            )));
        }
        let size = lmeta.size();
        total += size;
        if total > MAX_BUILD_CONTEXT_BYTES {
            return Err(OpsError::value_error(
                "build_context exceeds the 1 GiB safety limit",
            ));
        }
        digest.update(format!("f\0{relative}\0{mode:o}\0{size}\0").as_bytes());
        let mut file = File::open(item).map_err(|e| map_io_err(e, item))?;
        loop {
            let n = file.read(&mut buf).map_err(|e| map_io_err(e, item))?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
        }
    }
    Ok((hex::encode(digest.finalize()), total))
}

fn recipe_to_dict(
    schema: i64,
    base_disk_sha256: &str,
    payload_iso_sha256: &str,
    task_image: &str,
    python_runtime_image: Option<&str>,
    build_context_sha256: Option<&str>,
    runtime_backend: &str,
) -> Value {
    let mut map = Map::new();
    map.insert("schema".into(), json!(schema));
    map.insert("base_disk_sha256".into(), json!(base_disk_sha256));
    map.insert("payload_iso_sha256".into(), json!(payload_iso_sha256));
    map.insert("task_image".into(), json!(task_image));
    map.insert(
        "python_runtime_image".into(),
        match python_runtime_image {
            Some(s) => Value::String(s.to_string()),
            None => Value::Null,
        },
    );
    map.insert("runtime_backend".into(), json!(runtime_backend));
    if let Some(bc) = build_context_sha256 {
        map.insert("build_context_sha256".into(), json!(bc));
    }
    Value::Object(map)
}

fn marker_payload_inner(
    recipe_dict: &Value,
    schema: i64,
    digest: &str,
    runtime_backend: &str,
    disk_sha256: &str,
    image_config: &Value,
) -> Value {
    json!({
        "schema": schema,
        "recipe": recipe_dict,
        "recipe_digest": digest,
        "disk_sha256": disk_sha256,
        "image_reference": format!("rootless-prepared:{digest}"),
        "runtime_backend": runtime_backend,
        "guest_rootfs": format!("/opt/rootless-prepared/{digest}/rootfs"),
        "image_config": image_config,
    })
}

pub fn op_sha256_file(payload: &Value) -> OpsResult<Value> {
    let path_str = req_str(payload, "path")?;
    let home = opt_str(payload, "home");
    let expanded = expand_user(path_str, home);
    let resolved = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    Ok(json!({ "sha256": sha256_file(&resolved)? }))
}

pub fn op_cache_private_dir(payload: &Value) -> OpsResult<Value> {
    let path = req_str(payload, "path")?;
    let cwd = opt_str(payload, "cwd");
    let ctx = HostPathContext::from_payload(payload)?;
    let resolved = cache_private_dir_inner(path, cwd, &ctx)?;
    Ok(json!({ "path": resolved.to_string_lossy() }))
}

pub fn op_cache_build_context_digest(payload: &Value) -> OpsResult<Value> {
    let path = req_str(payload, "path")?;
    let home = opt_str(payload, "home");
    let (digest, total) = build_context_digest_inner(path, home)?;
    Ok(json!({ "digest": digest, "total_bytes": total }))
}

pub fn op_cache_recipe_identity(payload: &Value) -> OpsResult<Value> {
    let schema = payload
        .get("schema")
        .and_then(Value::as_i64)
        .ok_or_else(|| OpsError::value_error("missing integer 'schema'"))?;
    let base_disk_sha256 = req_str(payload, "base_disk_sha256")?;
    let payload_iso_sha256 = req_str(payload, "payload_iso_sha256")?;
    let task_image = req_str(payload, "task_image")?;
    let python_runtime_image = opt_str(payload, "python_runtime_image");
    let build_context_sha256 = opt_str(payload, "build_context_sha256");
    let runtime_backend = opt_str(payload, "runtime_backend").unwrap_or("runc");

    let dict = recipe_to_dict(
        schema,
        base_disk_sha256,
        payload_iso_sha256,
        task_image,
        python_runtime_image,
        build_context_sha256,
        runtime_backend,
    );
    let digest = canonical_sha256(&dict)?;
    Ok(json!({
        "to_dict": dict,
        "digest": digest,
        "prepared_image_reference": format!("rootless-prepared:{digest}"),
    }))
}

pub fn op_cache_init(payload: &Value) -> OpsResult<Value> {
    let prepare_timeout = opt_f64(payload, "prepare_timeout_sec").unwrap_or(0.0);
    if !(60.0..=7200.0).contains(&prepare_timeout) {
        return Err(OpsError::value_error(
            "prepare_timeout_sec must be between 60 and 7200",
        ));
    }
    let ctx = HostPathContext::from_payload(payload)?;
    let cwd = opt_str(payload, "cwd");
    let cache_root = cache_private_dir_inner(req_str(payload, "cache_root")?, cwd, &ctx)?;
    let base_disk =
        checked_regular_file(req_str(payload, "base_disk")?, Some(&ctx.home), "base_disk")?;
    let payload_iso = checked_regular_file(
        req_str(payload, "payload_iso")?,
        Some(&ctx.home),
        "payload_iso",
    )?;
    let base_sha = normalized_sha256(
        opt_str(payload, "expected_base_disk_sha256"),
        &sha256_file(&base_disk)?,
        "base_disk",
    )?;
    let iso_sha = normalized_sha256(
        opt_str(payload, "expected_payload_iso_sha256"),
        &sha256_file(&payload_iso)?,
        "payload_iso",
    )?;
    let (build_context_resolved, build_context_sha) = match opt_str(payload, "build_context") {
        Some(bc) => {
            let expanded = expand_user(bc, Some(&ctx.home));
            let canon = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
            let (sha, _) = build_context_digest_inner(&canon.to_string_lossy(), Some(&ctx.home))?;
            (Some(canon.to_string_lossy().into_owned()), Some(sha))
        }
        None => (None, None),
    };
    let schema = if build_context_sha.is_some() {
        BUILD_CONTEXT_SCHEMA
    } else {
        SCHEMA
    };
    let task_image = req_str(payload, "task_image")?;
    let python_runtime_image = opt_str(payload, "python_runtime_image");
    let dict = recipe_to_dict(
        schema,
        &base_sha,
        &iso_sha,
        task_image,
        python_runtime_image,
        build_context_sha.as_deref(),
        "runc",
    );
    let digest = canonical_sha256(&dict)?;
    let entry = cache_root.join(&digest);
    Ok(json!({
        "cache_root": cache_root.to_string_lossy(),
        "base_disk": base_disk.to_string_lossy(),
        "payload_iso": payload_iso.to_string_lossy(),
        "build_context": build_context_resolved,
        "schema": schema,
        "base_disk_sha256": base_sha,
        "payload_iso_sha256": iso_sha,
        "build_context_sha256": build_context_sha,
        "digest": digest,
        "entry": entry.to_string_lossy(),
        "disk": entry.join("prepared.qcow2").to_string_lossy(),
        "marker": entry.join("prepared-image.json").to_string_lossy(),
    }))
}

pub fn op_cache_marker_payload(payload: &Value) -> OpsResult<Value> {
    let schema = payload
        .get("schema")
        .and_then(Value::as_i64)
        .ok_or_else(|| OpsError::value_error("missing integer 'schema'"))?;
    let recipe_dict = payload
        .get("recipe")
        .ok_or_else(|| OpsError::value_error("missing 'recipe'"))?;
    let digest = req_str(payload, "digest")?;
    let runtime_backend = opt_str(payload, "runtime_backend").unwrap_or("runc");
    let image_config = payload
        .get("image_config")
        .ok_or_else(|| OpsError::value_error("missing 'image_config'"))?;
    if let Some(temp_entry_str) = opt_str(payload, "publish_temp_entry") {
        let temp_entry = Path::new(temp_entry_str);
        let overlay = Path::new(req_str(payload, "publish_overlay")?);
        let entry = Path::new(req_str(payload, "publish_entry")?);
        let cache_root = Path::new(req_str(payload, "publish_cache_root")?);
        let target_disk = temp_entry.join("prepared.qcow2");
        fs::rename(overlay, &target_disk).map_err(|e| map_io_err(e, &target_disk))?;
        fs::set_permissions(&target_disk, fs::Permissions::from_mode(0o444))
            .map_err(|e| map_io_err(e, &target_disk))?;
        let disk_sha = sha256_file(&target_disk)?;
        let marker_val = marker_payload_inner(
            recipe_dict,
            schema,
            digest,
            runtime_backend,
            &disk_sha,
            image_config,
        );
        let sorted = super::common::sort_json_value(&marker_val);
        let text = serde_json::to_string_pretty(&sorted)
            .map_err(|e| OpsError::value_error(format!("JSON encode failed: {e}")))?
            + "\n";
        let marker_path = temp_entry.join("prepared-image.json");
        {
            let mut f = File::create(&marker_path).map_err(|e| map_io_err(e, &marker_path))?;
            f.write_all(text.as_bytes())
                .map_err(|e| map_io_err(e, &marker_path))?;
            f.sync_all().map_err(|e| map_io_err(e, &marker_path))?;
        }
        fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| map_io_err(e, &marker_path))?;
        File::open(&target_disk)
            .and_then(|f| f.sync_all())
            .map_err(|e| map_io_err(e, &target_disk))?;
        fs::rename(temp_entry, entry).map_err(|e| map_io_err(e, entry))?;
        if let Ok(dir) = File::open(cache_root) {
            let _ = dir.sync_all();
        }
        return Ok(marker_val);
    }
    let disk_sha256 = req_str(payload, "disk_sha256")?;
    Ok(marker_payload_inner(
        recipe_dict,
        schema,
        digest,
        runtime_backend,
        disk_sha256,
        image_config,
    ))
}

pub fn op_cache_check_hit(payload: &Value) -> OpsResult<Value> {
    let entry = Path::new(req_str(payload, "entry")?);
    let disk = Path::new(req_str(payload, "disk")?);
    let marker = Path::new(req_str(payload, "marker")?);
    let expected_recipe = payload
        .get("recipe")
        .ok_or_else(|| OpsError::value_error("missing 'recipe'"))?;
    let schema = payload
        .get("schema")
        .and_then(Value::as_i64)
        .ok_or_else(|| OpsError::value_error("missing 'schema'"))?;
    let digest = req_str(payload, "digest")?;
    let runtime_backend = opt_str(payload, "runtime_backend").unwrap_or("runc");

    let entry_ok = fs::symlink_metadata(entry)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false);
    let disk_meta = fs::symlink_metadata(disk).ok();
    let disk_ok = disk_meta
        .as_ref()
        .is_some_and(|m| !m.file_type().is_symlink() && m.is_file());
    let marker_ok = marker.is_file();
    if !entry_ok || !disk_ok || !marker_ok {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    }
    let Ok(raw) = fs::read_to_string(marker) else {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    };
    let Ok(marker_val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    };
    let Some(marker_obj) = marker_val.as_object() else {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    };
    let Some(expected_disk_sha) = marker_obj.get("disk_sha256").and_then(Value::as_str) else {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    };
    let Some(image_config) = marker_obj.get("image_config").filter(|v| v.is_object()) else {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    };
    let expected = marker_payload_inner(
        expected_recipe,
        schema,
        digest,
        runtime_backend,
        expected_disk_sha,
        image_config,
    );
    if marker_val != expected {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    }
    if (disk_meta.unwrap().mode() & 0o222) != 0 {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    }
    let actual_sha = sha256_file(disk)?;
    if actual_sha != expected_disk_sha {
        return Ok(json!({ "hit": false, "marker": Value::Null }));
    }
    Ok(json!({ "hit": true, "marker": marker_val }))
}

pub fn op_cache_prepare_scripts(payload: &Value) -> OpsResult<Value> {
    let task_image = req_str(payload, "task_image")?;
    let prepared_ref = req_str(payload, "prepared_image_reference")?;
    let guest_bundle = req_str(payload, "guest_bundle")?;
    let python_runtime_image = opt_str(payload, "python_runtime_image");
    let has_build_context = payload
        .get("has_build_context")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let guest_context = opt_str(payload, "guest_context").unwrap_or("");
    let guest_tar = opt_str(payload, "guest_tar").unwrap_or("");
    let proxy_url = opt_str(payload, "proxy_url").unwrap_or("");

    let task_q = shlex_quote(task_image);
    let prep_q = shlex_quote(prepared_ref);
    let bundle_q = shlex_quote(guest_bundle);

    let docker_wait = "rc-service docker start >/dev/null 2>&1 || true; \
timeout 180 sh -c 'until docker info >/dev/null 2>&1; \
do sleep 1; done' || \
{ rc-service docker status || true; exit 1; }";
    let mount_load = "mkdir -p /mnt/rootless-payload && \
mount -o ro /dev/sr0 /mnt/rootless-payload && \
archives=$(find /mnt/rootless-payload -maxdepth 1 -type f -name '*.tar' -print | sort) && \
test -n \"$archives\" && \
for archive in $archives; do docker load -i \"$archive\"; done";
    let inspect_task = format!("docker image inspect {task_q} >/dev/null");
    let nic_setup = format!("ip link set lo up && {GUEST_NIC_SETUP}");

    let build_cmd = if has_build_context {
        let proxy_q = shlex_quote(proxy_url);
        let ctx_q = shlex_quote(guest_context);
        let tar_q = shlex_quote(guest_tar);
        format!(
            "mkdir -p {ctx_q} && tar -xf {tar_q} -C {ctx_q} && \
             DOCKER_BUILDKIT=0 docker build --pull=false --network=host \
             --build-arg HTTP_PROXY={proxy_q} --build-arg HTTPS_PROXY={proxy_q} \
             --build-arg http_proxy={proxy_q} --build-arg https_proxy={proxy_q} \
             -t {prep_q} {ctx_q}"
        )
    } else if let Some(py_img) = python_runtime_image.filter(|s| !s.is_empty()) {
        let rt_q = shlex_quote(py_img);
        format!(
            "docker image inspect {rt_q} >/dev/null && \
             docker create --name prepare-task {task_q} sleep infinity && \
             docker create --name prepare-runtime {rt_q} && \
             mkdir -p /var/tmp/prepare-runtime && \
             docker cp prepare-runtime:/usr/local/. /var/tmp/prepare-runtime && \
             docker cp /var/tmp/prepare-runtime/. prepare-task:/usr/local && \
             docker commit prepare-task {prep_q} >/dev/null && \
             docker rm prepare-task prepare-runtime >/dev/null && \
             rm -rf /var/tmp/prepare-runtime"
        )
    } else {
        format!("docker tag {task_q} {prep_q}")
    };

    let build_cleanup = if has_build_context {
        format!(
            "rm -rf {} {}",
            shlex_quote(guest_context),
            shlex_quote(guest_tar)
        )
    } else {
        String::new()
    };
    let inspect_prepared = format!("docker image inspect {prep_q}");
    let export_rootfs = format!(
        "mkdir -p {bundle_q}/rootfs && \
         container=$(docker create {prep_q} sleep infinity) && \
         docker export \"$container\" | tar -xpf - -C {bundle_q}/rootfs && \
         docker rm \"$container\" >/dev/null && \
         rc-update del docker boot >/dev/null 2>&1 || true"
    );
    let prune_builder = "rc-service docker stop >/dev/null 2>&1 || true; \
rm -rf /var/lib/docker /var/lib/containerd /root/.docker /var/tmp/rootless-build-*";
    let final_sync = if has_build_context {
        "sync".to_string()
    } else {
        format!("docker image inspect {prep_q} >/dev/null && sync")
    };

    Ok(json!({
        "docker_wait": docker_wait,
        "mount_load": mount_load,
        "inspect_task": inspect_task,
        "nic_setup": nic_setup,
        "build_cmd": build_cmd,
        "build_cleanup": build_cleanup,
        "inspect_prepared": inspect_prepared,
        "export_rootfs": export_rootfs,
        "prune_builder": prune_builder,
        "final_sync": final_sync,
    }))
}

pub fn op_cache_parse_inspect(payload: &Value) -> OpsResult<Value> {
    let stdout = req_str(payload, "stdout")?;
    let inspected: Value = serde_json::from_str(stdout)
        .map_err(|_| OpsError::runtime_error("Docker returned invalid prepared image metadata"))?;
    let config = inspected
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("Config"))
        .ok_or_else(|| {
            OpsError::runtime_error("Docker returned invalid prepared image metadata")
        })?;
    let empty_obj = Map::new();
    let cfg_obj = if config.is_null() {
        &empty_obj
    } else {
        config.as_object().ok_or_else(|| {
            OpsError::runtime_error("Docker returned invalid prepared image metadata")
        })?
    };
    let env_val = cfg_obj.get("Env");
    let image_env: Vec<String> = match env_val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(OpsError::runtime_error(
                        "prepared image Env metadata is invalid",
                    ));
                };
                out.push(s.to_string());
            }
            out
        }
        _ => {
            return Err(OpsError::runtime_error(
                "prepared image Env metadata is invalid",
            ))
        }
    };
    let image_workdir = match cfg_obj.get("WorkingDir").and_then(Value::as_str) {
        Some(wd) if wd.starts_with('/') => wd,
        _ => "/",
    };
    Ok(json!({
        "env": image_env,
        "workdir": image_workdir,
    }))
}

pub fn op_cache_rebase_argv(payload: &Value) -> OpsResult<Value> {
    let qemu_img = req_str(payload, "qemu_img")?;
    let base_disk = req_str(payload, "base_disk")?;
    let overlay = req_str(payload, "overlay")?;
    Ok(json!({
        "argv": [
            qemu_img, "rebase", "-u", "-f", "qcow2", "-F", "qcow2", "-b", base_disk, overlay
        ]
    }))
}
