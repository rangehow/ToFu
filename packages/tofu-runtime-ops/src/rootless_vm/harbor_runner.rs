//! One-command Harbor launcher policy and argv builder (`rootless_vm/harbor_runner.py`).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    expand_user, make_absolute, map_io_err, mkdir_p_mode, opt_bool, opt_str, py_repr_str, req_str,
    resolve_non_strict,
};
use super::harness_profiles::lookup_profile;
use super::host_paths::{validate_host_path_inner, HostPathContext};

fn private_output_dir(raw: &str, cwd: Option<&str>, ctx: &HostPathContext) -> OpsResult<PathBuf> {
    let expanded_abs = make_absolute(&expand_user(raw, Some(&ctx.home)), cwd);
    let validated = validate_host_path_inner(&expanded_abs.to_string_lossy(), ctx)?;
    if let Ok(lmeta) = fs::symlink_metadata(&validated) {
        if lmeta.file_type().is_symlink() {
            return Err(OpsError::value_error(format!(
                "private output path must not be a symbolic link: {}",
                validated.display()
            )));
        }
    }
    let resolved = resolve_non_strict(&validated);
    if resolved.exists() {
        let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
        if !meta.is_dir() {
            return Err(OpsError::value_error(format!(
                "private output path must be a directory: {}",
                resolved.display()
            )));
        }
        if (meta.mode() & 0o077) != 0 || meta.uid() != ctx.euid {
            return Err(OpsError::permission_error(format!(
                "private output path must not be group/world accessible: {}",
                resolved.display()
            )));
        }
    } else {
        mkdir_p_mode(&resolved, 0o700)?;
    }
    Ok(resolved)
}

pub fn op_harbor_argv(payload: &Value) -> OpsResult<Value> {
    let ctx = HostPathContext::from_payload(payload)?;
    let cwd = opt_str(payload, "cwd");
    let harness = req_str(payload, "harness")?;
    let oracle = opt_bool(payload, "oracle", false);
    let allow_guest_credentials = opt_bool(payload, "allow_guest_credentials", false);
    let profile = lookup_profile(harness)?;

    if matches!(profile.profile_id, "codex-kimi" | "tofu-kimi" | "opencode") {
        return Err(OpsError::value_error(format!(
            "{} requires the formal evaluations.swebench launcher so \
             the host-only proxy lifecycle and evidence shards are enforced",
            profile.profile_id
        )));
    }
    if !oracle && profile.requires_guest_credentials() && !allow_guest_credentials {
        return Err(OpsError::permission_error(format!(
            "harness {} requires explicitly authorized, short-lived guest credentials",
            py_repr_str(profile.profile_id)
        )));
    }

    let task_expanded = expand_user(req_str(payload, "task_path")?, Some(&ctx.home));
    let task_path = fs::canonicalize(&task_expanded).map_err(|e| map_io_err(e, &task_expanded))?;
    if !task_path.is_dir() {
        return Err(OpsError::value_error(format!(
            "task path must be a directory: {}",
            task_path.display()
        )));
    }
    let base_expanded = expand_user(req_str(payload, "base_disk")?, Some(&ctx.home));
    let base_disk = fs::canonicalize(&base_expanded).map_err(|e| map_io_err(e, &base_expanded))?;
    let iso_expanded = expand_user(req_str(payload, "image_iso")?, Some(&ctx.home));
    let image_iso = fs::canonicalize(&iso_expanded).map_err(|e| map_io_err(e, &iso_expanded))?;
    if !base_disk.is_file() || !image_iso.is_file() {
        return Err(OpsError::value_error(
            "base disk and image ISO must be regular files",
        ));
    }

    let state_root = private_output_dir(req_str(payload, "state_root")?, cwd, &ctx)?;
    let cache_root = private_output_dir(req_str(payload, "prepared_cache_root")?, cwd, &ctx)?;
    let jobs_dir = private_output_dir(req_str(payload, "jobs_dir")?, cwd, &ctx)?;

    let harbor_raw = req_str(payload, "harbor")?;
    let harbor_exec = match opt_str(payload, "harbor_resolved") {
        Some(resolved) if !resolved.is_empty() => resolved.to_string(),
        _ => {
            let p = expand_user(harbor_raw, Some(&ctx.home));
            if let Ok(meta) = fs::metadata(&p) {
                if meta.is_file() && (meta.mode() & 0o111) != 0 {
                    fs::canonicalize(&p)
                        .unwrap_or(p)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    return Err(OpsError::value_error(format!(
                        "Harbor executable not found: {harbor_raw}"
                    )));
                }
            } else {
                return Err(OpsError::value_error(format!(
                    "Harbor executable not found: {harbor_raw}"
                )));
            }
        }
    };

    let base_disk_sha256 = req_str(payload, "base_disk_sha256")?;
    let image_iso_sha256 = req_str(payload, "image_iso_sha256")?;
    let image_reference = req_str(payload, "image_reference")?;
    let model = opt_str(payload, "model").unwrap_or("deepseek-v4-flash-meituan");
    let python_runtime_image = opt_str(payload, "python_runtime_image");
    let job_name = opt_str(payload, "job_name");

    let mut argv: Vec<String> = vec![
        harbor_exec,
        "run".into(),
        "--path".into(),
        task_path.to_string_lossy().into_owned(),
        "--agent".into(),
        if oracle {
            "oracle".into()
        } else {
            profile.harbor_agent.into()
        },
        "--env".into(),
        "rootless_vm.harbor_environment:RootlessQemuEnvironment".into(),
        "--environment-kwarg".into(),
        format!("base_disk={}", base_disk.display()),
        "--environment-kwarg".into(),
        format!("base_disk_sha256={base_disk_sha256}"),
        "--environment-kwarg".into(),
        format!("image_iso={}", image_iso.display()),
        "--environment-kwarg".into(),
        format!("image_iso_sha256={image_iso_sha256}"),
        "--environment-kwarg".into(),
        format!("image_reference={image_reference}"),
        "--environment-kwarg".into(),
        format!("state_root={}", state_root.display()),
        "--environment-kwarg".into(),
        format!("prepared_cache_root={}", cache_root.display()),
        "--jobs-dir".into(),
        jobs_dir.to_string_lossy().into_owned(),
        "--n-concurrent".into(),
        "1".into(),
        "--yes".into(),
    ];

    if !oracle {
        if model.trim().is_empty() {
            return Err(OpsError::value_error("model must not be empty"));
        }
        argv.push("--model".into());
        argv.push(model.into());
    }
    if let Some(py_img) = python_runtime_image {
        if !py_img.is_empty() {
            argv.push("--environment-kwarg".into());
            argv.push(format!("python_runtime_image={py_img}"));
        }
    }
    if let Some(jname) = job_name {
        if !jname.is_empty() {
            argv.push("--job-name".into());
            argv.push(jname.into());
        }
    }

    // Touch Path import for cleanliness
    let _ = Path::new("");
    Ok(json!({ "argv": argv }))
}
