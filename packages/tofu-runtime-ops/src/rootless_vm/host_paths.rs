//! Host-only scratch placement policy (`rootless_vm/host_paths.py`).

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    expand_user, has_parent_dir, map_io_err, normalize_posix_lexical, opt_bool, opt_str, opt_u32,
    req_str,
};

const FORBIDDEN: &[&str] = &["/tmp", "/var/tmp", "/dev/shm"];

#[derive(Debug, Clone)]
pub struct HostPathContext {
    pub checkout_root: PathBuf,
    pub euid: u32,
    pub home: String,
    pub allow_private_local_roots: String,
    pub local_scratch: String,
    pub tmpdir_set: bool,
    pub tmpdir: String,
    pub eval_root_set: bool,
    pub eval_root: String,
}

impl HostPathContext {
    pub fn from_payload(payload: &Value) -> OpsResult<Self> {
        let checkout_root = PathBuf::from(req_str(payload, "checkout_root")?);
        let euid = opt_u32(payload, "euid")
            .ok_or_else(|| OpsError::value_error("missing integer field 'euid'"))?;
        let home = req_str(payload, "home")?.to_string();
        let allow_private_local_roots = opt_str(payload, "allow_private_local_roots")
            .unwrap_or("")
            .to_string();
        let local_scratch = opt_str(payload, "local_scratch").unwrap_or("").to_string();
        let tmpdir_set = opt_bool(payload, "tmpdir_set", false);
        let tmpdir = opt_str(payload, "tmpdir").unwrap_or("").to_string();
        let eval_root_set = opt_bool(payload, "eval_root_set", false);
        let eval_root = opt_str(payload, "eval_root").unwrap_or("").to_string();
        Ok(Self {
            checkout_root,
            euid,
            home,
            allow_private_local_roots,
            local_scratch,
            tmpdir_set,
            tmpdir,
            eval_root_set,
            eval_root,
        })
    }

    pub fn local_storage_opt_in(&self) -> bool {
        local_storage_opt_in_str(&self.allow_private_local_roots)
    }

    pub fn local_scratch_base(&self) -> PathBuf {
        local_scratch_base_inner(&self.local_scratch, &self.home)
    }
}

pub fn network_volume_inner(path: &Path) -> Option<PathBuf> {
    let mut comps = path.components();
    let first = comps.next()?;
    let second = comps.next()?;
    let third = comps.next()?;
    if matches!(first, Component::RootDir) && matches!(second, Component::Normal(s) if s == "mnt") {
        if let Component::Normal(vol) = third {
            return Some(PathBuf::from("/mnt").join(vol));
        }
    }
    None
}

pub fn local_storage_opt_in_str(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn local_scratch_base_inner(override_val: &str, home: &str) -> PathBuf {
    let trimmed = override_val.trim();
    if !trimmed.is_empty() {
        let expanded = expand_user(trimmed, Some(home));
        return PathBuf::from(normalize_posix_lexical(&expanded.to_string_lossy()));
    }
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("tofu")
        .join("rootless-vm")
}

pub fn validate_host_path_inner(raw: &str, ctx: &HostPathContext) -> OpsResult<PathBuf> {
    let expanded = expand_user(raw, Some(&ctx.home));
    let normalized_str = normalize_posix_lexical(&expanded.to_string_lossy());
    let candidate = PathBuf::from(&normalized_str);
    if !candidate.is_absolute() || has_parent_dir(&candidate) {
        return Err(OpsError::value_error(format!(
            "host path must be absolute without '..': {}",
            candidate.display()
        )));
    }
    let local_opt_in = ctx.local_storage_opt_in();
    let is_forbidden = candidate == Path::new("/")
        || (!local_opt_in
            && FORBIDDEN
                .iter()
                .map(Path::new)
                .any(|root| candidate == root || candidate.starts_with(root)));
    if is_forbidden {
        return Err(OpsError::value_error(format!(
            "shared host temporary path is forbidden: {}",
            candidate.display()
        )));
    }
    let volume = network_volume_inner(&ctx.checkout_root);
    if !local_opt_in {
        if let Some(ref vol) = volume {
            if !candidate.starts_with(vol) {
                return Err(OpsError::value_error(format!(
                    "this checkout requires host storage under {}",
                    vol.display()
                )));
            }
        }
    }

    // Collect ancestors from root down to candidate inclusive.
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut cur: Option<&Path> = Some(&candidate);
    while let Some(p) = cur {
        chain.push(p.to_path_buf());
        cur = p.parent();
    }
    chain.reverse();

    for component in &chain {
        let meta = match fs::symlink_metadata(component) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(map_io_err(e, component)),
        };
        if meta.file_type().is_symlink() {
            return Err(OpsError::value_error(format!(
                "host path must not contain symlinks: {}",
                component.display()
            )));
        }
        if component != &candidate && !meta.file_type().is_dir() {
            return Err(OpsError::value_error(format!(
                "host path ancestor is not a directory: {}",
                component.display()
            )));
        }
        if meta.file_type().is_dir() && (meta.mode() & 0o002) != 0 {
            return Err(OpsError::permission_error(format!(
                "host path directory is world-writable: {}",
                component.display()
            )));
        }
    }
    Ok(candidate)
}

pub fn private_temporary_root_inner(
    owner_root: Option<&str>,
    ctx: &HostPathContext,
) -> OpsResult<PathBuf> {
    let raw_root = if let Some(owner) = owner_root {
        validate_host_path_inner(owner, ctx)?
            .join(".runtime")
            .join("tmp")
    } else if ctx.tmpdir_set {
        if ctx.tmpdir.trim().is_empty() {
            return Err(OpsError::value_error(
                "ROOTLESS_VM_TMPDIR must not be empty",
            ));
        }
        expand_user(&ctx.tmpdir, Some(&ctx.home))
    } else if ctx.eval_root_set {
        if ctx.eval_root.trim().is_empty() {
            return Err(OpsError::value_error("TOFU_EVAL_ROOT must not be empty"));
        }
        validate_host_path_inner(&ctx.eval_root, ctx)?
            .join(".runtime")
            .join("tmp")
    } else if ctx.local_storage_opt_in() {
        ctx.local_scratch_base().join("tmp")
    } else {
        ctx.checkout_root
            .join(".eval-runs")
            .join(".runtime")
            .join("tmp")
    };

    let root = validate_host_path_inner(&raw_root.to_string_lossy(), ctx)?;
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut current = root.clone();
    while !current.exists() {
        missing.push(current.clone());
        if !current.pop() {
            break;
        }
    }
    for directory in missing.into_iter().rev() {
        let res = fs::DirBuilder::new().mode(0o700).create(&directory);
        if let Err(err) = res {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(map_io_err(err, &directory));
            }
        }
    }
    validate_host_path_inner(&root.to_string_lossy(), ctx)?;
    let meta = fs::metadata(&root).map_err(|e| map_io_err(e, &root))?;
    if !meta.file_type().is_dir() || meta.uid() != ctx.euid || (meta.mode() & 0o077) != 0 {
        return Err(OpsError::permission_error(format!(
            "host scratch root must be owned and private (0700): {}",
            root.display()
        )));
    }
    Ok(root)
}

pub fn op_network_volume(payload: &Value) -> OpsResult<Value> {
    let raw = req_str(payload, "path")?;
    let norm = normalize_posix_lexical(raw);
    Ok(match network_volume_inner(Path::new(&norm)) {
        Some(v) => Value::String(v.to_string_lossy().into_owned()),
        None => Value::Null,
    })
}

pub fn op_local_storage_opt_in(payload: &Value) -> OpsResult<Value> {
    let raw = opt_str(payload, "allow_private_local_roots").unwrap_or("");
    Ok(Value::Bool(local_storage_opt_in_str(raw)))
}

pub fn op_local_scratch_base(payload: &Value) -> OpsResult<Value> {
    let override_val = opt_str(payload, "local_scratch").unwrap_or("");
    let home = req_str(payload, "home")?;
    let base = local_scratch_base_inner(override_val, home);
    Ok(Value::String(base.to_string_lossy().into_owned()))
}

pub fn op_validate_host_path(payload: &Value) -> OpsResult<Value> {
    let path = req_str(payload, "path")?;
    let ctx = HostPathContext::from_payload(payload)?;
    let validated = validate_host_path_inner(path, &ctx)?;
    Ok(Value::String(validated.to_string_lossy().into_owned()))
}

pub fn op_private_temporary_root(payload: &Value) -> OpsResult<Value> {
    let owner_root = opt_str(payload, "owner_root");
    let ctx = HostPathContext::from_payload(payload)?;
    let root = private_temporary_root_inner(owner_root, &ctx)?;
    Ok(Value::String(root.to_string_lossy().into_owned()))
}

pub fn op_child_storage_environment(payload: &Value) -> OpsResult<Value> {
    let owner_root = req_str(payload, "owner_root")?;
    let ctx = HostPathContext::from_payload(payload)?;
    let temporary = private_temporary_root_inner(Some(owner_root), &ctx)?;
    let runtime = temporary
        .parent()
        .ok_or_else(|| OpsError::value_error("temporary root has no parent"))?;
    let info = fs::metadata(runtime).map_err(|e| map_io_err(e, runtime))?;
    if info.uid() != ctx.euid || (info.mode() & 0o077) != 0 {
        return Err(OpsError::permission_error(format!(
            "child runtime root must be owned and private: {}",
            runtime.display()
        )));
    }
    let mut dirs = std::collections::HashMap::new();
    for name in ["tmp", "cache", "state", "data", "home", "config"] {
        let candidate = runtime.join(name);
        let path = validate_host_path_inner(&candidate.to_string_lossy(), &ctx)?;
        let res = fs::DirBuilder::new().mode(0o700).create(&path);
        if let Err(err) = res {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(map_io_err(err, &path));
            }
        }
        let info = fs::metadata(&path).map_err(|e| map_io_err(e, &path))?;
        if !info.file_type().is_dir() || info.uid() != ctx.euid || (info.mode() & 0o077) != 0 {
            return Err(OpsError::permission_error(format!(
                "child runtime directory must be owned and private: {}",
                path.display()
            )));
        }
        dirs.insert(name, path);
    }
    let temp_s = temporary.to_string_lossy().into_owned();
    let cache = &dirs["cache"];
    let cache_s = cache.to_string_lossy().into_owned();
    let join = |sub: &[&str]| -> String {
        let mut p = cache.clone();
        for s in sub {
            p.push(s);
        }
        p.to_string_lossy().into_owned()
    };
    Ok(json!({
        "TMPDIR": temp_s,
        "TMP": temp_s,
        "TEMP": temp_s,
        "ROOTLESS_VM_TMPDIR": temp_s,
        "HOME": dirs["home"].to_string_lossy(),
        "XDG_CONFIG_HOME": dirs["config"].to_string_lossy(),
        "XDG_CACHE_HOME": cache_s,
        "XDG_STATE_HOME": dirs["state"].to_string_lossy(),
        "XDG_DATA_HOME": dirs["data"].to_string_lossy(),
        "UV_CACHE_DIR": join(&["uv"]),
        "PIP_CACHE_DIR": join(&["pip"]),
        "HF_HOME": join(&["huggingface"]),
        "HF_DATASETS_CACHE": join(&["huggingface", "datasets"]),
        "HUGGINGFACE_HUB_CACHE": join(&["huggingface", "hub"]),
        "HF_HUB_CACHE": join(&["huggingface", "hub"]),
        "HF_ASSETS_CACHE": join(&["huggingface", "assets"]),
        "HF_MODULES_CACHE": join(&["huggingface", "modules"]),
        "TRANSFORMERS_CACHE": join(&["huggingface", "transformers"]),
        "TORCH_HOME": join(&["torch"]),
        "APPTAINER_TMPDIR": temp_s,
        "SINGULARITY_TMPDIR": temp_s,
        "APPTAINER_CACHEDIR": join(&["apptainer"]),
        "SINGULARITY_CACHEDIR": join(&["singularity"]),
        "npm_config_cache": join(&["npm"]),
        "PYTHONPYCACHEPREFIX": join(&["pycache"]),
    }))
}
