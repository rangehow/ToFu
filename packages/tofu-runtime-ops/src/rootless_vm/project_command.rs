//! Trusted jailed-command validation and argv builder (`rootless_vm/project_command.py`).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    has_parent_dir, map_io_err, normalize_posix_lexical, opt_f64, opt_i64, opt_str, req_str,
    sha256_file,
};
use super::host_paths::{validate_host_path_inner, HostPathContext};

pub fn guest_path_parts(value: &str) -> OpsResult<Vec<String>> {
    if value.contains('\0') {
        return Err(OpsError::value_error(
            "guest paths must be canonical absolute file paths",
        ));
    }
    let normalized = normalize_posix_lexical(value);
    let path = Path::new(value);
    if !path.is_absolute() || value != normalized || has_parent_dir(path) {
        return Err(OpsError::value_error(
            "guest paths must be canonical absolute file paths",
        ));
    }
    let parts: Vec<String> = value
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if parts.is_empty() {
        return Err(OpsError::value_error(
            "guest paths must be canonical absolute file paths",
        ));
    }
    Ok(parts)
}

fn check_pinned_file(jail: &Path, guest_path: &str, digest: &str) -> OpsResult<()> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(OpsError::value_error(
            "toolchain requires complete SHA-256 digests",
        ));
    }
    let parts = guest_path_parts(guest_path)?;
    let mut cur = jail.to_path_buf();
    for seg in &parts[..parts.len() - 1] {
        cur.push(seg);
        let lmeta = fs::symlink_metadata(&cur).map_err(|e| map_io_err(e, &cur))?;
        if lmeta.file_type().is_symlink() {
            return Err(OpsError::os_error(format!(
                "Too many levels of symbolic links: {}",
                cur.display()
            )));
        }
        if !lmeta.file_type().is_dir() {
            return Err(OpsError::os_error(format!(
                "Not a directory: {}",
                cur.display()
            )));
        }
    }
    cur.push(&parts[parts.len() - 1]);
    let lmeta = fs::symlink_metadata(&cur).map_err(|e| map_io_err(e, &cur))?;
    if lmeta.file_type().is_symlink() {
        return Err(OpsError::os_error(format!(
            "Too many levels of symbolic links: {}",
            cur.display()
        )));
    }
    if !lmeta.file_type().is_file() || lmeta.nlink() != 1 {
        return Err(OpsError::value_error(
            "toolchain must contain private regular copies",
        ));
    }
    let actual = sha256_file(&cur)?;
    if actual != digest {
        return Err(OpsError::value_error("pinned toolchain digest changed"));
    }
    Ok(())
}

pub fn op_project_guest_path(payload: &Value) -> OpsResult<Value> {
    let value = req_str(payload, "value")?;
    let parts = guest_path_parts(value)?;
    Ok(json!({ "parts": parts }))
}

pub fn op_project_launch_arguments(payload: &Value) -> OpsResult<Value> {
    let ctx = HostPathContext::from_payload(payload)?;

    let Some(argv_arr) = payload.get("argv").and_then(Value::as_array) else {
        return Err(OpsError::value_error(
            "guest command requires structured arguments",
        ));
    };
    if argv_arr.is_empty() {
        return Err(OpsError::value_error(
            "guest command requires structured arguments",
        ));
    }
    let mut argv: Vec<String> = Vec::with_capacity(argv_arr.len());
    for item in argv_arr {
        let Some(s) = item.as_str() else {
            return Err(OpsError::value_error(
                "guest command requires structured arguments",
            ));
        };
        if s.contains('\0') {
            return Err(OpsError::value_error(
                "guest command requires structured arguments",
            ));
        }
        argv.push(s.to_string());
    }
    guest_path_parts(&argv[0])?;

    for key in ["deadline_epoch", "timeout_seconds"] {
        match opt_f64(payload, key) {
            Some(v) if v.is_finite() && v > 0.0 => {}
            _ => {
                return Err(OpsError::value_error(
                    "jailed commands require finite positive deadlines",
                ))
            }
        }
    }

    let memory_bytes = opt_i64(payload, "memory_bytes")
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            OpsError::value_error("jailed commands require explicit positive resource limits")
        })?;
    let file_bytes = opt_i64(payload, "file_bytes")
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            OpsError::value_error("jailed commands require explicit positive resource limits")
        })?;
    let file_descriptors = opt_i64(payload, "file_descriptors")
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            OpsError::value_error("jailed commands require explicit positive resource limits")
        })?;
    let cpu_seconds = opt_i64(payload, "cpu_seconds")
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            OpsError::value_error("jailed commands require explicit positive resource limits")
        })?;

    let jail_raw = req_str(payload, "jail")?;
    let jail = validate_host_path_inner(jail_raw, &ctx)?;
    let jmeta = fs::symlink_metadata(&jail).map_err(|e| map_io_err(e, &jail))?;
    if !jmeta.file_type().is_dir() || jmeta.uid() != ctx.euid || (jmeta.mode() & 0o7777) != 0o700 {
        return Err(OpsError::permission_error(
            "command jail must be an owned private directory",
        ));
    }

    let Some(toolchain_arr) = payload.get("toolchain").and_then(Value::as_array) else {
        return Err(OpsError::value_error(
            "toolchain manifest must be immutable path/digest pairs",
        ));
    };
    let mut seen_paths: HashSet<String> = HashSet::with_capacity(toolchain_arr.len());
    let mut pins: Vec<(String, String)> = Vec::with_capacity(toolchain_arr.len());
    for pin in toolchain_arr {
        let Some(pair) = pin.as_array() else {
            return Err(OpsError::value_error(
                "toolchain manifest must be immutable path/digest pairs",
            ));
        };
        if pair.len() != 2 {
            return Err(OpsError::value_error(
                "toolchain manifest must be immutable path/digest pairs",
            ));
        }
        let Some(p) = pair[0].as_str() else {
            return Err(OpsError::value_error(
                "toolchain manifest must be immutable path/digest pairs",
            ));
        };
        let Some(d) = pair[1].as_str() else {
            return Err(OpsError::value_error(
                "toolchain manifest must be immutable path/digest pairs",
            ));
        };
        seen_paths.insert(p.to_string());
        pins.push((p.to_string(), d.to_string()));
    }
    if seen_paths.len() != pins.len() || !seen_paths.contains(&argv[0]) {
        return Err(OpsError::value_error(
            "toolchain must pin the exact guest executable once",
        ));
    }
    for (path, digest) in &pins {
        check_pinned_file(&jail, path, digest)?;
    }

    let unshare = opt_str(payload, "unshare_which").filter(|s| !s.is_empty());
    let prlimit = opt_str(payload, "prlimit_which").filter(|s| !s.is_empty());
    let (Some(unshare_s), Some(prlimit_s)) = (unshare, prlimit) else {
        return Err(OpsError::runtime_error(
            "required namespace supervision is unavailable",
        ));
    };
    let prlimit_res = fs::canonicalize(prlimit_s).unwrap_or_else(|_| Path::new(prlimit_s).into());
    let unshare_res = fs::canonicalize(unshare_s).unwrap_or_else(|_| Path::new(unshare_s).into());

    let python = req_str(payload, "python_executable")?;
    let pdeath = req_str(payload, "pdeath_exec_path")?;
    let launcher = req_str(payload, "qemu_launcher_path")?;
    let pid =
        opt_i64(payload, "pid").ok_or_else(|| OpsError::value_error("missing integer 'pid'"))?;

    let mut out: Vec<String> = vec![
        prlimit_res.to_string_lossy().into_owned(),
        "--core=0:0".into(),
        format!("--as={memory_bytes}:{memory_bytes}"),
        format!("--fsize={file_bytes}:{file_bytes}"),
        format!("--nofile={file_descriptors}:{file_descriptors}"),
        format!("--cpu={cpu_seconds}:{cpu_seconds}"),
        "--".into(),
        python.into(),
        pdeath.into(),
        "--project-supervisor".into(),
        pid.to_string(),
        unshare_res.to_string_lossy().into_owned(),
        "--user".into(),
        "--map-root-user".into(),
        "--pid".into(),
        "--net".into(),
        "--ipc".into(),
        "--uts".into(),
        "--fork".into(),
        python.into(),
        launcher.into(),
        "--project-command".into(),
        jail.to_string_lossy().into_owned(),
    ];
    out.extend(argv);
    Ok(json!({ "argv": out }))
}
