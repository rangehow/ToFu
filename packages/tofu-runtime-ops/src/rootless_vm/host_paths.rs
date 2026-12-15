//! Host-only scratch placement policy (`rootless_vm/host_paths`).

use std::fs;
#[cfg(unix)]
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
        #[cfg(unix)]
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
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        let res = builder.create(&directory);
        if let Err(err) = res {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(map_io_err(err, &directory));
            }
        }
    }
    validate_host_path_inner(&root.to_string_lossy(), ctx)?;
    let meta = fs::metadata(&root).map_err(|e| map_io_err(e, &root))?;
    if !meta.file_type().is_dir() || !is_owned_private(&meta, ctx.euid) {
        return Err(OpsError::permission_error(format!(
            "host scratch root must be owned and private (0700): {}",
            root.display()
        )));
    }
    Ok(root)
}

#[cfg(unix)]
fn is_owned_private(meta: &fs::Metadata, euid: u32) -> bool {
    meta.uid() == euid && (meta.mode() & 0o077) == 0
}

#[cfg(not(unix))]
fn is_owned_private(_meta: &fs::Metadata, _euid: u32) -> bool {
    true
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
    if !is_owned_private(&info, ctx.euid) {
        return Err(OpsError::permission_error(format!(
            "child runtime root must be owned and private: {}",
            runtime.display()
        )));
    }
    let mut dirs = std::collections::HashMap::new();
    for name in ["tmp", "cache", "state", "data", "home", "config"] {
        let candidate = runtime.join(name);
        let path = validate_host_path_inner(&candidate.to_string_lossy(), &ctx)?;
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        let res = builder.create(&path);
        if let Err(err) = res {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(map_io_err(err, &path));
            }
        }
        let info = fs::metadata(&path).map_err(|e| map_io_err(e, &path))?;
        if !info.file_type().is_dir() || !is_owned_private(&info, ctx.euid) {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct PrivateBase(PathBuf);

    impl PrivateBase {
        fn new(label: &str) -> Self {
            // Prefer std::env::temp_dir() when it is private (non-world-writable, non-forbidden),
            // otherwise fall back to the workspace target dir so tests remain hermetic even if TMPDIR=/tmp.
            let candidate_root = std::env::temp_dir();
            let usable_temp = !FORBIDDEN.iter().any(|f| candidate_root.starts_with(f))
                && !has_world_writable_ancestor(&candidate_root);
            let parent = if usable_temp {
                candidate_root
            } else {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("target")
            };
            let dir = parent.join(format!(
                "tofu-host-paths-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&dir)
                .expect("create private test root");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir)
        }
    }

    impl Drop for PrivateBase {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn has_world_writable_ancestor(path: &Path) -> bool {
        let mut cur = Some(path);
        while let Some(p) = cur {
            if let Ok(m) = fs::symlink_metadata(p) {
                if m.file_type().is_dir() && (m.mode() & 0o002) != 0 {
                    return true;
                }
            }
            cur = p.parent();
        }
        false
    }

    fn base_ctx(checkout: &Path, euid: u32, home: &Path) -> HostPathContext {
        HostPathContext {
            checkout_root: checkout.to_path_buf(),
            euid,
            home: home.to_string_lossy().into_owned(),
            allow_private_local_roots: String::new(),
            local_scratch: String::new(),
            tmpdir_set: false,
            tmpdir: String::new(),
            eval_root_set: false,
            eval_root: String::new(),
        }
    }

    #[test]
    fn network_volume_opt_in_and_local_scratch_base_policy() {
        assert_eq!(
            op_network_volume(&json!({"path": "/mnt/rangehow/repo/sub"})).unwrap(),
            json!("/mnt/rangehow")
        );
        assert_eq!(
            op_network_volume(&json!({"path": "/home/alice/repo"})).unwrap(),
            Value::Null
        );
        assert_eq!(
            op_network_volume(&json!({"path": "/mnt"})).unwrap(),
            Value::Null
        );

        for yes in ["1", "true", "YES", " on "] {
            assert_eq!(
                op_local_storage_opt_in(&json!({"allow_private_local_roots": yes})).unwrap(),
                json!(true)
            );
        }
        for no in ["", "0", "false", "no"] {
            assert_eq!(
                op_local_storage_opt_in(&json!({"allow_private_local_roots": no})).unwrap(),
                json!(false)
            );
        }

        assert_eq!(
            op_local_scratch_base(&json!({"home": "/home/alice"})).unwrap(),
            json!("/home/alice/.local/share/tofu/rootless-vm")
        );
        assert_eq!(
            op_local_scratch_base(
                &json!({"home": "/home/alice", "local_scratch": "~/custom//dir"})
            )
            .unwrap(),
            json!("/home/alice/custom/dir")
        );
    }

    #[test]
    fn host_path_validation_refuses_traversal_shared_tmp_network_escape_symlinks_and_world_writable(
    ) {
        let base = PrivateBase::new("validate");
        let uid = fs::metadata(&base.0).unwrap().uid();
        let mnt_checkout = PathBuf::from("/mnt/vol-a/checkout");
        let ctx_mnt = base_ctx(&mnt_checkout, uid, &base.0);

        // Relative path and '..' traversal refused.
        for bad in ["relative/path", "/mnt/vol-a/sub/../escape", "~/../escape"] {
            let err = validate_host_path_inner(bad, &ctx_mnt).expect_err("bad path refused");
            assert_eq!(err.error_type, "ValueError");
            assert!(err
                .message
                .contains("host path must be absolute without '..'"));
        }

        // Root '/' and shared host tmp roots refused without local opt-in.
        for shared in ["/", "/tmp", "/tmp/job", "/var/tmp/job", "/dev/shm/job"] {
            let err = validate_host_path_inner(shared, &ctx_mnt).expect_err("shared tmp refused");
            assert_eq!(err.error_type, "ValueError");
            assert!(err
                .message
                .contains("shared host temporary path is forbidden"));
        }

        // Checkout under /mnt/<vol> refuses storage outside /mnt/<vol> unless opted in.
        let escaped = validate_host_path_inner("/mnt/vol-b/scratch", &ctx_mnt)
            .expect_err("cross-volume storage refused");
        assert_eq!(escaped.error_type, "ValueError");
        assert_eq!(
            escaped.message,
            "this checkout requires host storage under /mnt/vol-a"
        );

        // Opt-in relaxes /mnt/<vol> confinement (checked against real private dir).
        let mut ctx_local = base_ctx(&base.0, uid, &base.0);
        ctx_local.allow_private_local_roots = "1".into();

        // Symlink ancestor refused.
        let real_sub = base.0.join("real");
        fs::DirBuilder::new().mode(0o700).create(&real_sub).unwrap();
        let link_sub = base.0.join("sym");
        symlink(&real_sub, &link_sub).unwrap();
        let sym_err =
            validate_host_path_inner(&link_sub.join("child").to_string_lossy(), &ctx_local)
                .expect_err("symlink ancestor refused");
        assert_eq!(sym_err.error_type, "ValueError");
        assert!(sym_err
            .message
            .contains("host path must not contain symlinks"));

        // Non-directory ancestor refused.
        let reg = base.0.join("file-ancestor");
        fs::write(&reg, b"x").unwrap();
        let file_err = validate_host_path_inner(&reg.join("child").to_string_lossy(), &ctx_local)
            .expect_err("file ancestor refused");
        assert_eq!(file_err.error_type, "ValueError");
        assert!(file_err
            .message
            .contains("host path ancestor is not a directory"));

        // World-writable directory refused.
        let ww = base.0.join("world-writable");
        fs::create_dir(&ww).unwrap();
        fs::set_permissions(&ww, fs::Permissions::from_mode(0o777)).unwrap();
        let ww_err = validate_host_path_inner(&ww.join("child").to_string_lossy(), &ctx_local)
            .expect_err("world-writable dir refused");
        assert_eq!(ww_err.error_type, "PermissionError");
        assert!(ww_err
            .message
            .contains("host path directory is world-writable"));
        fs::set_permissions(&ww, fs::Permissions::from_mode(0o700)).unwrap();

        // Valid private descendant succeeds via op_validate_host_path.
        let valid_target = real_sub.join("scratch");
        let ok = op_validate_host_path(&json!({
            "path": valid_target.to_string_lossy(),
            "checkout_root": base.0.to_string_lossy(),
            "euid": uid,
            "home": base.0.to_string_lossy(),
            "allow_private_local_roots": "1",
        }))
        .expect("valid host path");
        assert_eq!(ok, json!(valid_target.to_string_lossy()));
    }

    #[test]
    fn private_temporary_root_and_child_storage_environment_create_0700_layout() {
        let base = PrivateBase::new("env");
        let uid = fs::metadata(&base.0).unwrap().uid();

        // Empty ROOTLESS_VM_TMPDIR or TOFU_EVAL_ROOT is explicitly refused.
        let empty_tmp = op_private_temporary_root(&json!({
            "checkout_root": base.0.to_string_lossy(),
            "euid": uid,
            "home": base.0.to_string_lossy(),
            "allow_private_local_roots": "1",
            "tmpdir_set": true,
            "tmpdir": "   ",
        }))
        .expect_err("empty tmpdir refused");
        assert_eq!(empty_tmp.message, "ROOTLESS_VM_TMPDIR must not be empty");

        let empty_eval = op_private_temporary_root(&json!({
            "checkout_root": base.0.to_string_lossy(),
            "euid": uid,
            "home": base.0.to_string_lossy(),
            "allow_private_local_roots": "1",
            "eval_root_set": true,
            "eval_root": "",
        }))
        .expect_err("empty eval_root refused");
        assert_eq!(empty_eval.message, "TOFU_EVAL_ROOT must not be empty");

        // Owner root builds full private runtime layout and exports all expected env keys.
        let owner_root = base.0.join("owner-job");
        let env_map = op_child_storage_environment(&json!({
            "owner_root": owner_root.to_string_lossy(),
            "checkout_root": base.0.to_string_lossy(),
            "euid": uid,
            "home": base.0.to_string_lossy(),
            "allow_private_local_roots": "1",
        }))
        .expect("child storage environment");

        let expected_tmp = owner_root.join(".runtime").join("tmp");
        assert_eq!(env_map["TMPDIR"], json!(expected_tmp.to_string_lossy()));
        assert_eq!(env_map["TMP"], env_map["TMPDIR"]);
        assert_eq!(env_map["TEMP"], env_map["TMPDIR"]);
        assert_eq!(env_map["ROOTLESS_VM_TMPDIR"], env_map["TMPDIR"]);
        assert_eq!(
            env_map["XDG_CACHE_HOME"],
            json!(owner_root.join(".runtime/cache").to_string_lossy())
        );
        assert_eq!(
            env_map["HF_HUB_CACHE"],
            json!(owner_root
                .join(".runtime/cache/huggingface/hub")
                .to_string_lossy())
        );

        for sub in ["tmp", "cache", "state", "data", "home", "config"] {
            let p = owner_root.join(".runtime").join(sub);
            let meta = fs::metadata(&p).expect("subdir created");
            assert!(meta.is_dir());
            assert_eq!(meta.mode() & 0o077, 0, "{sub} must be private 0700");
        }

        // Group-readable root fails ownership/privacy check.
        let bad_tmp = base.0.join("loose-tmp");
        fs::create_dir(&bad_tmp).unwrap();
        fs::set_permissions(&bad_tmp, fs::Permissions::from_mode(0o750)).unwrap();
        let perm_err = op_private_temporary_root(&json!({
            "checkout_root": base.0.to_string_lossy(),
            "euid": uid,
            "home": base.0.to_string_lossy(),
            "allow_private_local_roots": "1",
            "tmpdir_set": true,
            "tmpdir": bad_tmp.to_string_lossy(),
        }))
        .expect_err("group-readable scratch root refused");
        assert_eq!(perm_err.error_type, "PermissionError");
        assert!(perm_err
            .message
            .contains("must be owned and private (0700)"));
    }
}
