//! Loopback service relay validation and launch planning (`rootless_vm/loopback_service.py`).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{expand_user, map_io_err, opt_i64, opt_str, opt_u32, req_str};

const MAX_CONNECTIONS: i64 = 32;

pub fn op_loopback_init_plan(payload: &Value) -> OpsResult<Value> {
    let host_port = opt_i64(payload, "host_port").unwrap_or(0);
    let maximum_bytes = opt_i64(payload, "maximum_bytes").unwrap_or(0);
    let maximum_connections = opt_i64(payload, "maximum_connections").unwrap_or(0);
    if !(1..=65535).contains(&host_port) {
        return Err(OpsError::value_error(
            "loopback service host port must be between 1 and 65535",
        ));
    }
    if maximum_bytes < 1024 * 1024 {
        return Err(OpsError::value_error(
            "loopback service maximum_bytes must be at least 1 MiB",
        ));
    }
    if !(1..=MAX_CONNECTIONS).contains(&maximum_connections) {
        return Err(OpsError::value_error(format!(
            "loopback service maximum_connections must be between 1 and {MAX_CONNECTIONS}"
        )));
    }
    let uid =
        opt_u32(payload, "uid").ok_or_else(|| OpsError::value_error("missing integer 'uid'"))?;
    let home = opt_str(payload, "home");
    let sock_expanded = expand_user(req_str(payload, "socket_path")?, home);
    let parent_raw = sock_expanded
        .parent()
        .ok_or_else(|| OpsError::value_error("socket_path has no parent"))?;
    let parent = fs::canonicalize(parent_raw).map_err(|e| map_io_err(e, parent_raw))?;
    let pinfo = fs::metadata(&parent).map_err(|e| map_io_err(e, &parent))?;
    if pinfo.uid() != uid || (pinfo.mode() & 0o077) != 0 {
        return Err(OpsError::permission_error(
            "loopback service socket parent must be private and owned",
        ));
    }
    let sock_name = sock_expanded
        .file_name()
        .ok_or_else(|| OpsError::value_error("socket_path has no filename"))?;
    let socket_path = parent.join(sock_name);
    if socket_path.exists()
        || fs::symlink_metadata(&socket_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(OpsError::file_exists(format!(
            "loopback service socket path already exists: {}",
            socket_path.display()
        )));
    }
    Ok(json!({
        "parent": parent.to_string_lossy(),
        "socket_path": socket_path.to_string_lossy(),
    }))
}

pub fn op_loopback_start_plan(payload: &Value) -> OpsResult<Value> {
    let python = req_str(payload, "python_executable")?;
    let script = req_str(payload, "script_path")?;
    let listen_fd = opt_i64(payload, "listen_fd")
        .ok_or_else(|| OpsError::value_error("missing integer 'listen_fd'"))?;
    let host_port = opt_i64(payload, "host_port").unwrap_or(0);
    let maximum_bytes = opt_i64(payload, "maximum_bytes").unwrap_or(0);
    let maximum_connections = opt_i64(payload, "maximum_connections").unwrap_or(0);

    let mut command: Vec<String> = Vec::new();
    let prlimit = Path::new("/usr/bin/prlimit");
    if prlimit.is_file() {
        let as_bytes: i64 = 256 * 1024 * 1024;
        command.extend([
            "/usr/bin/prlimit".into(),
            "--core=0:0".into(),
            "--nofile=128:128".into(),
            format!("--as={as_bytes}:{as_bytes}"),
            "--fsize=0:0".into(),
            "--".into(),
        ]);
    }
    command.extend([
        python.into(),
        script.into(),
        "--listen-fd".into(),
        listen_fd.to_string(),
    ]);
    let config_line = serde_json::to_string(&json!({
        "host_port": host_port,
        "maximum_bytes": maximum_bytes,
        "maximum_connections": maximum_connections,
    }))
    .unwrap()
        + "\n";
    Ok(json!({
        "argv": command,
        "config_line": config_line,
    }))
}
