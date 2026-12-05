#![forbid(unsafe_code)]
//! Docker provider validation, context sealing, staging snapshot copy, argv & status parsing.

use crate::environments::json_schema::{as_schema_i128, as_strict_u64, env_err};
use crate::error::{RpcError, RpcResult};
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "aarch64", target_arch = "arm"))
))]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(target_os = "macos")]
const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const O_NOFOLLOW: i32 = 0;

fn base_digest_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:sha256:[a-f0-9]{64}|[^\s@]+@sha256:[a-f0-9]{64})$")
            .expect("valid base digest regex")
    })
}

fn resolve_lexical(path: &Path, cwd: Option<&Path>) -> PathBuf {
    let base_path = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(dir) = cwd {
        dir.join(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    if let Ok(canon) = fs::canonicalize(&base_path) {
        return canon;
    }
    let mut out = PathBuf::new();
    for comp in base_path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn resolve_context(
    project_root: &str,
    spec: &Value,
    cwd: Option<&Path>,
) -> RpcResult<(PathBuf, PathBuf)> {
    if project_root.is_empty() {
        return Err(env_err(
            "project_required",
            "Docker builds require a declared project root",
            false,
        ));
    }
    let root = resolve_lexical(Path::new(project_root), cwd);
    let rel_ctx = spec
        .get("image")
        .and_then(|v| v.get("context"))
        .and_then(Value::as_str)
        .unwrap_or(".");
    let joined = root.join(rel_ctx);
    let context = resolve_lexical(&joined, cwd);
    if !context.starts_with(&root) || !context.is_dir() {
        return Err(env_err(
            "context_outside_project",
            "Build context must be inside the declared project",
            false,
        ));
    }
    Ok((root, context))
}

fn walk_context_paths(context: &Path, file_limit: usize) -> RpcResult<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut stack = vec![context.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| RpcError::os_error(format!("failed reading context dir: {e}")))?;
        let mut subdirs = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|e| RpcError::os_error(format!("failed reading context entry: {e}")))?;
            let path = entry.path();
            paths.push(path.clone());
            if paths.len() > file_limit {
                return Err(env_err(
                    "context_budget",
                    "Build context exceeds configured capacity",
                    false,
                ));
            }
            let ft = entry
                .file_type()
                .map_err(|e| RpcError::os_error(format!("failed reading entry type: {e}")))?;
            if ft.is_dir() && !ft.is_symlink() {
                subdirs.push(path);
            }
        }
        stack.extend(subdirs);
    }
    // Sort by path components to match Python `sorted(Path)` lexicographic order.
    paths.sort_by(|a, b| a.components().cmp(b.components()));
    Ok(paths)
}

#[cfg(unix)]
fn file_imode(meta: &fs::Metadata) -> u32 {
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_imode(meta: &fs::Metadata) -> u32 {
    if meta.is_dir() {
        0o755
    } else {
        0o644
    }
}

pub fn seal_context_dir(context: &Path, byte_limit: u64, file_limit: usize) -> RpcResult<String> {
    let paths = walk_context_paths(context, file_limit)?;
    let mut digest = Sha256::new();
    let mut count: usize = 0;
    let mut total: u64 = 0;
    let mut buf = [0u8; 65536];

    for path in paths {
        let lmeta = fs::symlink_metadata(&path)
            .map_err(|e| RpcError::os_error(format!("lstat failed: {e}")))?;
        if lmeta.file_type().is_symlink() {
            return Err(env_err(
                "context_symlink",
                "Build context symlinks require a custom verified context provider",
                false,
            ));
        }
        let rel = path
            .strip_prefix(context)
            .map_err(|e| RpcError::os_error(format!("relative path failed: {e}")))?;
        let rel_str = rel.to_string_lossy();
        let mode_str = file_imode(&lmeta).to_string();
        digest.update(rel_str.as_bytes());
        digest.update(b"\0");
        digest.update(mode_str.as_bytes());
        digest.update(b"\0");
        if lmeta.file_type().is_dir() {
            digest.update(b"directory\0");
            continue;
        }
        if !lmeta.file_type().is_file() {
            return Err(env_err(
                "context_special_file",
                "Context requires regular files",
                false,
            ));
        }
        count += 1;
        total = total.saturating_add(lmeta.len());
        if count > file_limit || total > byte_limit {
            return Err(env_err(
                "context_budget",
                "Build context exceeds configured capacity",
                false,
            ));
        }
        digest.update(rel_str.as_bytes());
        digest.update(b"\0");
        let mut file = File::open(&path)
            .map_err(|e| RpcError::os_error(format!("open context file failed: {e}")))?;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| RpcError::os_error(format!("read context file failed: {e}")))?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
        }
        digest.update(b"\0");
    }
    Ok(hex::encode(digest.finalize()))
}

fn value_as_py_str(val: Option<&Value>) -> String {
    match val {
        None => String::new(),
        Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn docker_parse_catalog(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let query_lower = query.to_lowercase();
    let mut images = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(trimmed)
            .map_err(|e| RpcError::value_error(format!("invalid docker catalog jsonl: {e}")))?;
        let repo = value_as_py_str(row.get("Repository"));
        let tag = value_as_py_str(row.get("Tag"));
        let label = format!("{repo}:{tag}");
        if !query.is_empty() && !label.to_lowercase().contains(&query_lower) {
            continue;
        }
        images.push(json!({
            "base": row.get("ID").cloned().unwrap_or(Value::Null),
            "revision": row.get("Digest").cloned().unwrap_or(Value::Null),
            "reference": label
        }));
        if images.len() == 20 {
            break;
        }
    }
    Ok(json!({
        "images": images,
        "queues": [],
        "constraints": {
            "build_context": "owned local project",
            "ports": "loopback only"
        }
    }))
}

pub fn docker_validate(payload: &Value) -> RpcResult<Value> {
    let project_root = payload
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let executable = payload
        .get("executable")
        .and_then(Value::as_str)
        .unwrap_or("docker");
    let byte_limit = payload
        .get("context_byte_limit")
        .and_then(as_strict_u64)
        .unwrap_or(1_073_741_824);
    let file_limit = payload
        .get("context_file_limit")
        .and_then(as_strict_u64)
        .unwrap_or(100_000) as usize;

    let cwd = payload.get("cwd").and_then(Value::as_str).map(Path::new);
    let (root, context) = resolve_context(project_root, spec, cwd)?;
    let image = spec
        .get("image")
        .and_then(Value::as_object)
        .ok_or_else(|| env_err("invalid_recipe", "Image specification missing", false))?;
    let instructions = image
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("");
    if instructions
        .lines()
        .any(|line| line.split_ascii_whitespace().next().is_some_and(|token| token.eq_ignore_ascii_case("FROM")))
    {
        return Err(env_err(
            "invalid_recipe",
            "Instructions extend the declared base and must not replace FROM",
            false,
        ));
    }
    let base = image.get("base").and_then(Value::as_str).unwrap_or("");
    if base.chars().any(|c| matches!(c, '\r' | '\n' | ' ')) {
        return Err(env_err(
            "invalid_recipe",
            "Base image must be one exact reference",
            false,
        ));
    }
    if !base_digest_re().is_match(base) {
        return Err(env_err(
            "mutable_base",
            "Select an immutable base digest from the catalog",
            false,
        ));
    }
    if let Some(opts) = spec.get("provider_options") {
        let non_empty = match opts {
            Value::Null => false,
            Value::Object(m) => !m.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            Value::Number(_) => true,
        };
        if non_empty {
            return Err(env_err(
                "unsupported_option",
                "Docker provider accepts no platform-specific options",
                false,
            ));
        }
    }
    let workspace = spec
        .get("workspace")
        .and_then(Value::as_object)
        .ok_or_else(|| env_err("invalid_recipe", "Workspace specification missing", false))?;
    let has_queue = workspace
        .get("queue")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_ide = workspace
        .get("ide")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if has_queue || has_ide {
        return Err(env_err(
            "unsupported_option",
            "Docker IDE startup belongs in the image command; scheduler queues require another provider",
            false,
        ));
    }
    let gpu_count = workspace
        .get("gpu_count")
        .and_then(as_schema_i128)
        .unwrap_or(0);
    let gpu_type = workspace
        .get("gpu_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if gpu_count != 0 && gpu_type != "nvidia" {
        return Err(env_err(
            "unsupported_gpu",
            "Docker GPU provider requires explicit nvidia runtime",
            false,
        ));
    }
    if let Some(mounts) = workspace.get("mounts").and_then(Value::as_array) {
        for mount in mounts {
            let src_raw = mount.get("source").and_then(Value::as_str).unwrap_or("");
            let target = mount.get("target").and_then(Value::as_str).unwrap_or("");
            let source = resolve_lexical(Path::new(src_raw), cwd);
            if !source.starts_with(&root) || !source.exists() {
                return Err(env_err(
                    "mount_outside_project",
                    "Mount source must be inside declared project",
                    false,
                ));
            }
            let src_str = source.to_string_lossy();
            if !target.starts_with('/') || src_str.contains(',') || target.contains(',') {
                return Err(env_err(
                    "invalid_mount",
                    "Mount paths must be safe absolute destinations",
                    false,
                ));
            }
        }
    }
    let profile = spec.get("profile").and_then(Value::as_str).unwrap_or("");
    let service_port = workspace
        .get("service_port")
        .and_then(as_schema_i128)
        .unwrap_or(0);
    if profile == "tofu_service" && service_port == 0 {
        return Err(env_err(
            "readiness_required",
            "Service profile requires an application service_port",
            false,
        ));
    }

    let seal = seal_context_dir(&context, byte_limit, file_limit)?;
    Ok(json!({
        "provider_api": 1,
        "context_sha256": seal,
        "executable": executable,
        "root": root.to_string_lossy(),
        "context": context.to_string_lossy()
    }))
}

pub fn docker_image_tag(payload: &Value) -> RpcResult<Value> {
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let op_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = spec
        .get("image")
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(format!("tofu-environment/{name}:{op_id}")))
}

fn open_nofollow(path: &Path) -> RpcResult<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if O_NOFOLLOW != 0 {
        opts.custom_flags(O_NOFOLLOW);
    }
    opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(40) || e.raw_os_error() == Some(62) {
            // ELOOP on Linux (40) or macOS (62)
            return env_err(
                "context_symlink",
                "Build context symlinks are unsupported",
                false,
            );
        }
        RpcError::os_error(format!("failed opening context file: {e}"))
    })
}

pub fn docker_prepare_build(payload: &Value) -> RpcResult<Value> {
    let project_root = payload
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let staging_dir = payload
        .get("staging_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_sha256 = payload
        .get("expected_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let copy_limit = payload
        .get("copy_limit")
        .and_then(as_strict_u64)
        .unwrap_or(0);
    let byte_limit = payload
        .get("context_byte_limit")
        .and_then(as_strict_u64)
        .unwrap_or(copy_limit);
    let file_limit = payload
        .get("context_file_limit")
        .and_then(as_strict_u64)
        .unwrap_or(100_000) as usize;
    let operation_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner_scope = payload
        .get("owner_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let image_id = payload
        .get("image_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let cwd = payload.get("cwd").and_then(Value::as_str).map(Path::new);
    let (_, context) = resolve_context(project_root, spec, cwd)?;
    let image = spec
        .get("image")
        .and_then(Value::as_object)
        .ok_or_else(|| env_err("invalid_recipe", "Image specification missing", false))?;
    let base = image.get("base").and_then(Value::as_str).unwrap_or("");
    let instructions = image
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dockerfile = format!("FROM {base}\n{instructions}\n");

    let staged = Path::new(staging_dir);
    let mut count: usize = 0;
    let mut total: u64 = 0;
    let mut directories: Vec<(PathBuf, u32)> = Vec::new();
    let mut buf = [0u8; 65536];

    for path in walk_context_paths(&context, file_limit)? {
        let rel = path
            .strip_prefix(&context)
            .map_err(|e| RpcError::os_error(format!("relative path failed: {e}")))?;
        let lmeta = fs::symlink_metadata(&path)
            .map_err(|e| RpcError::os_error(format!("lstat failed: {e}")))?;
        if lmeta.file_type().is_symlink() {
            return Err(env_err(
                "context_symlink",
                "Build context symlinks are unsupported",
                false,
            ));
        }
        let destination = staged.join(rel);
        if lmeta.file_type().is_dir() {
            fs::create_dir_all(&destination)
                .map_err(|e| RpcError::os_error(format!("mkdir failed: {e}")))?;
            directories.push((destination, file_imode(&lmeta)));
            continue;
        }
        let mut source = open_nofollow(&path)?;
        let fmeta = source
            .metadata()
            .map_err(|e| RpcError::os_error(format!("fstat failed: {e}")))?;
        if !fmeta.file_type().is_file() {
            return Err(env_err(
                "context_special_file",
                "Context requires regular files",
                false,
            ));
        }
        count += 1;
        if count > file_limit {
            return Err(env_err(
                "context_budget",
                "Build context exceeds configured capacity",
                false,
            ));
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| RpcError::os_error(format!("mkdir parent failed: {e}")))?;
        }
        let mut target = File::create(&destination)
            .map_err(|e| RpcError::os_error(format!("create staged file failed: {e}")))?;
        loop {
            let n = source
                .read(&mut buf)
                .map_err(|e| RpcError::os_error(format!("read source failed: {e}")))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > copy_limit {
                return Err(env_err(
                    "context_budget",
                    "Build context exceeds configured capacity",
                    false,
                ));
            }
            target
                .write_all(&buf[..n])
                .map_err(|e| RpcError::os_error(format!("write staged file failed: {e}")))?;
        }
        #[cfg(unix)]
        fs::set_permissions(&destination, fs::Permissions::from_mode(file_imode(&fmeta)))
            .map_err(|e| RpcError::os_error(format!("chmod file failed: {e}")))?;
    }

    #[cfg(unix)]
    for (dir, mode) in directories.into_iter().rev() {
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode))
            .map_err(|e| RpcError::os_error(format!("chmod dir failed: {e}")))?;
    }
    #[cfg(not(unix))]
    let _ = directories;

    let actual_seal = seal_context_dir(staged, byte_limit, file_limit)?;
    if actual_seal != expected_sha256 {
        return Err(env_err(
            "context_changed",
            "Build context changed after approval; replan",
            false,
        ));
    }

    Ok(json!({
        "dockerfile": dockerfile,
        "argv": [
            "build",
            "--label",
            format!("tofu.environment.operation={operation_id}"),
            "--label",
            format!("tofu.environment.owner={owner_scope}"),
            "--tag",
            image_id,
            "--file",
            "-",
            staging_dir
        ]
    }))
}

fn item_is_owned(item: &Value, owner_scope: &str, operation_id: &str) -> bool {
    let Some(labels) = item
        .get("Config")
        .and_then(|c| c.get("Labels"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    labels.get("tofu.environment.owner").and_then(Value::as_str) == Some(owner_scope)
        && labels
            .get("tofu.environment.operation")
            .and_then(Value::as_str)
            == Some(operation_id)
}

pub fn docker_check_owned_labels(payload: &Value) -> RpcResult<Value> {
    let item = payload.get("item").unwrap_or(&Value::Null);
    let owner_scope = payload
        .get("owner_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let operation_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = payload
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("Resource ownership does not match");
    if !item_is_owned(item, owner_scope, operation_id) {
        return Err(env_err("foreign_resource", message, false));
    }
    Ok(json!({ "owned": true }))
}

pub fn docker_workspace_argv(payload: &Value) -> RpcResult<Value> {
    let image = payload.get("image").unwrap_or(&Value::Null);
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let owner_scope = payload
        .get("owner_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let operation_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let cwd = payload.get("cwd").and_then(Value::as_str).map(Path::new);
    let Some(image_id) = image
        .get("Id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(env_err(
            "foreign_resource",
            "Workspace requires the exact owned built image",
            false,
        ));
    };
    if !item_is_owned(image, owner_scope, operation_id) {
        return Err(env_err(
            "foreign_resource",
            "Workspace requires the exact owned built image",
            false,
        ));
    }
    let workspace = spec
        .get("workspace")
        .and_then(Value::as_object)
        .ok_or_else(|| env_err("invalid_spec", "Workspace specification missing", false))?;

    let cpu = workspace
        .get("cpu")
        .map(Value::to_string)
        .unwrap_or_default();
    let mem = workspace
        .get("memory_gib")
        .map(Value::to_string)
        .unwrap_or_default();
    let mut args = vec![
        "create".to_string(),
        "--name".to_string(),
        format!("tofu-env-{operation_id}"),
        "--label".to_string(),
        format!("tofu.environment.operation={operation_id}"),
        "--label".to_string(),
        format!("tofu.environment.owner={owner_scope}"),
        "--cpus".to_string(),
        cpu,
        "--memory".to_string(),
        format!("{mem}g"),
    ];

    let mut ports: BTreeSet<i128> = BTreeSet::new();
    if let Some(arr) = workspace.get("ports").and_then(Value::as_array) {
        for p in arr {
            if let Some(n) = as_schema_i128(p) {
                ports.insert(n);
            }
        }
    }
    if let Some(sp) = workspace.get("service_port").and_then(as_schema_i128) {
        if sp != 0 {
            ports.insert(sp);
        }
    }
    for port in ports {
        args.push("--publish".to_string());
        args.push(format!("127.0.0.1::{port}"));
    }

    if let Some(gpu_count) = workspace.get("gpu_count").and_then(as_schema_i128) {
        if gpu_count != 0 {
            args.push("--gpus".to_string());
            args.push(gpu_count.to_string());
        }
    }
    if let Some(mounts) = workspace.get("mounts").and_then(Value::as_array) {
        for mount in mounts {
            let src = resolve_lexical(
                Path::new(mount.get("source").and_then(Value::as_str).unwrap_or("")),
                cwd,
            );
            let dst = mount.get("target").and_then(Value::as_str).unwrap_or("");
            let ro = mount
                .get("read_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            args.push("--mount".to_string());
            args.push(format!(
                "type=bind,src={},dst={}{}",
                src.to_string_lossy(),
                dst,
                if ro { ",readonly" } else { "" }
            ));
        }
    }
    args.push(image_id.to_string());
    if let Some(cmd) = workspace.get("startup_command").and_then(Value::as_array) {
        for part in cmd {
            if let Some(s) = part.as_str() {
                args.push(s.to_string());
            }
        }
    }
    Ok(json!({ "argv": args }))
}

pub fn docker_parse_workspace_status(payload: &Value) -> RpcResult<Value> {
    let item = payload.get("item").unwrap_or(&Value::Null);
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let workspace_id = payload
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner_scope = payload
        .get("owner_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let operation_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    if !item_is_owned(item, owner_scope, operation_id) {
        return Err(env_err(
            "foreign_resource",
            "Workspace ownership does not match",
            false,
        ));
    }
    let state_obj = item.get("State").and_then(Value::as_object);
    let running = state_obj
        .and_then(|s| s.get("Running"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !running {
        let status = state_obj
            .and_then(|s| s.get("Status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(json!({
            "state": if status == "exited" { "failed" } else { "waiting" }
        }));
    }

    let empty_ports = Map::new();
    let ports = item
        .get("NetworkSettings")
        .and_then(|ns| ns.get("Ports"))
        .and_then(Value::as_object)
        .unwrap_or(&empty_ports);

    let mut safe = Map::new();
    for (k, v) in ports {
        let list = v
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|x| {
                        json!({
                            "host": x.get("HostIp").cloned().unwrap_or(Value::Null),
                            "port": x.get("HostPort").cloned().unwrap_or(Value::Null)
                        })
                    })
                    .collect::<Vec<Value>>()
            })
            .unwrap_or_default();
        safe.insert(k.clone(), Value::Array(list));
    }

    let profile = spec.get("profile").and_then(Value::as_str).unwrap_or("");
    if profile == "tofu_service" {
        let service_port = spec
            .get("workspace")
            .and_then(|w| w.get("service_port"))
            .and_then(as_schema_i128)
            .unwrap_or(0);
        let key = format!("{service_port}/tcp");
        let mappings = ports.get(&key).and_then(Value::as_array);
        let mut owned_ports: Vec<u16> = Vec::new();
        if let Some(arr) = mappings {
            for x in arr {
                if x.get("HostIp").and_then(Value::as_str) != Some("127.0.0.1") {
                    continue;
                }
                let hp_str = match x.get("HostPort") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => String::new(),
                };
                if !hp_str.is_empty() && hp_str.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(port_num) = hp_str.parse::<u32>() {
                        if (1..=65535).contains(&port_num) {
                            owned_ports.push(port_num as u16);
                        }
                    }
                }
            }
        }
        if owned_ports.len() != 1 {
            return Ok(json!({ "state": "waiting" }));
        }
        let service_url = format!("http://127.0.0.1:{}", owned_ports[0]);
        let readiness_path = spec
            .get("workspace")
            .and_then(|w| w.get("readiness_path"))
            .and_then(Value::as_str)
            .unwrap_or("/api/ready");
        let probe_url = format!("{service_url}{readiness_path}");
        return Ok(json!({
            "state": "needs_probe",
            "probe_url": probe_url,
            "connection": {
                "kind": "docker",
                "workspace_id": workspace_id,
                "ports": Value::Object(safe),
                "service_url": service_url
            }
        }));
    }

    Ok(json!({
        "state": "ready",
        "connection": {
            "kind": "docker",
            "workspace_id": workspace_id,
            "ports": Value::Object(safe)
        }
    }))
}

pub const DOCKER_READINESS_BODY_BYTES: usize = 65_536;

pub fn docker_validate_probe_payload(payload: &Value) -> RpcResult<Value> {
    let raw_b64 = payload.get("raw_b64").and_then(Value::as_str).unwrap_or("");
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw_b64) else {
        return Ok(Value::Bool(false));
    };
    if bytes.len() > DOCKER_READINESS_BODY_BYTES {
        return Ok(Value::Bool(false));
    }
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(Value::Bool(false));
    };
    let ready = val.as_object().is_some_and(|obj| {
        obj.get("ready") == Some(&Value::Bool(true))
            || obj
                .get("data")
                .and_then(Value::as_object)
                .and_then(|d| d.get("ready"))
                == Some(&Value::Bool(true))
    });
    Ok(Value::Bool(ready))
}

pub fn docker_reconcile_phase(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("plan");
    match mode {
        "plan" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let phase = record
                .get("uncertain_phase")
                .and_then(Value::as_str)
                .or_else(|| record.get("phase").and_then(Value::as_str))
                .unwrap_or("");
            let op_id = record
                .get("operation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            match phase {
                "creating_image" | "starting_build" => {
                    let name = record
                        .get("plan")
                        .and_then(|p| p.get("spec"))
                        .and_then(|s| s.get("image"))
                        .and_then(|i| i.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let image_id = format!("tofu-environment/{name}:{op_id}");
                    Ok(json!({
                        "kind": "image",
                        "identity": image_id,
                        "origin": phase
                    }))
                }
                "creating_workspace" | "activating_workspace" => Ok(json!({
                    "kind": "container",
                    "identity": format!("tofu-env-{op_id}"),
                    "origin": phase
                })),
                _ => Ok(Value::Null),
            }
        }
        "evaluate" => {
            let origin = payload.get("origin").and_then(Value::as_str).unwrap_or("");
            let item = payload.get("item").unwrap_or(&Value::Null);
            let owner_scope = payload
                .get("owner_scope")
                .and_then(Value::as_str)
                .unwrap_or("");
            let operation_id = payload
                .get("operation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let identity = payload
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !item_is_owned(item, owner_scope, operation_id) {
                return Ok(Value::Null);
            }
            match origin {
                "creating_image" | "starting_build" => Ok(json!({
                    "phase": if origin == "starting_build" { "image_ready" } else { "image_created" },
                    "image_id": identity
                })),
                "creating_workspace" | "activating_workspace" => {
                    let running = item
                        .get("State")
                        .and_then(|s| s.get("Running"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let id = item.get("Id").cloned().unwrap_or(Value::Null);
                    Ok(json!({
                        "phase": if running { "activating" } else { "workspace_created" },
                        "workspace_id": id
                    }))
                }
                _ => Ok(Value::Null),
            }
        }
        _ => Err(RpcError::value_error(format!(
            "unknown docker_reconcile_phase mode: {mode}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catalog_jsonl_with_case_insensitive_filter_and_20_cap() {
        let mut lines = String::new();
        for i in 0..25 {
            lines.push_str(&format!(
                r#"{{"ID":"sha256:{i}","Digest":"sha256:d{i}","Repository":"Ubuntu","Tag":"v{i}"}}"#
            ));
            lines.push('\n');
        }
        let out = docker_parse_catalog(&json!({"raw": lines, "query": "ubuntu"})).unwrap();
        assert_eq!(out["images"].as_array().unwrap().len(), 20);
        assert_eq!(out["images"][0]["reference"], "Ubuntu:v0");
    }

    #[test]
    fn validates_probe_payload_shapes_and_size() {
        let encode = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        assert_eq!(
            docker_validate_probe_payload(&json!({"raw_b64": encode(br#"{"ready":true}"#)}))
                .unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            docker_validate_probe_payload(
                &json!({"raw_b64": encode(br#"{"data":{"ready":true}}"#)})
            )
            .unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            docker_validate_probe_payload(&json!({"raw_b64": encode(br#"{"ready":false}"#)}))
                .unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            docker_validate_probe_payload(&json!({"raw_b64": encode(&vec![b' '; 65537])})).unwrap(),
            Value::Bool(false)
        );
    }

    #[test]
    fn parses_workspace_status_for_service_and_dev() {
        let item = json!({
            "Config": {"Labels": {"tofu.environment.owner": "s", "tofu.environment.operation": "op"}},
            "State": {"Running": true},
            "NetworkSettings": {"Ports": {"15000/tcp": [{"HostIp": "127.0.0.1", "HostPort": "25000"}]}}
        });
        let spec = json!({
            "profile": "tofu_service",
            "workspace": {"service_port": 15000}
        });
        let res = docker_parse_workspace_status(&json!({
            "item": item, "spec": spec, "workspace_id": "cid", "owner_scope": "s", "operation_id": "op"
        }))
        .unwrap();
        assert_eq!(res["state"], "needs_probe");
        assert_eq!(res["probe_url"], "http://127.0.0.1:25000/api/ready");
    }
}
