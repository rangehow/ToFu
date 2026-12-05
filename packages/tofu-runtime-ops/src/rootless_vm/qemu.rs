//! QEMU TCG discovery, probes, QMP framing, and preflight planning (`rootless_vm/qemu.py`).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{expand_user, opt_bool, opt_i64, opt_str, req_str};

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"QEMU emulator version\s+(\d+)\.(\d+)(?:\.(\d+))?").unwrap())
}

pub(super) fn qemu_unavailable(msg: impl Into<String>) -> OpsError {
    OpsError::new("QemuUnavailableError", msg)
}

pub fn op_qemu_preflight_timeout(payload: &Value) -> OpsResult<Value> {
    let raw = opt_str(payload, "raw").unwrap_or("8");
    let timeout = match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => v,
        _ => 8.0,
    };
    Ok(json!({ "timeout": timeout }))
}

pub fn op_qemu_resolve_executable(payload: &Value) -> OpsResult<Value> {
    let candidate = opt_str(payload, "candidate").unwrap_or("").trim();
    let which_resolved = opt_str(payload, "which_resolved").filter(|s| !s.is_empty());
    let env_name = req_str(payload, "env_name")?;
    let home = opt_str(payload, "home");

    let resolved_path = if let Some(w) = which_resolved {
        Path::new(w).to_path_buf()
    } else if !candidate.is_empty() {
        let p = expand_user(candidate, home);
        let ok = fs::metadata(&p)
            .map(|m| m.is_file() && (m.mode() & 0o111) != 0)
            .unwrap_or(false);
        if ok {
            fs::canonicalize(&p).unwrap_or(p)
        } else {
            return Err(qemu_unavailable(format!(
                "executable not found; pass it explicitly or set {env_name}"
            )));
        }
    } else {
        return Err(qemu_unavailable(format!(
            "executable not found; pass it explicitly or set {env_name}"
        )));
    };

    let canon = fs::canonicalize(&resolved_path).unwrap_or(resolved_path);
    let meta = fs::metadata(&canon)
        .map_err(|_| qemu_unavailable(format!("not an executable file: {}", canon.display())))?;
    if !meta.is_file() || (meta.mode() & 0o111) == 0 {
        return Err(qemu_unavailable(format!(
            "not an executable file: {}",
            canon.display()
        )));
    }
    Ok(json!({ "path": canon.to_string_lossy() }))
}

pub fn op_qemu_parse_version(payload: &Value) -> OpsResult<Value> {
    let returncode = opt_i64(payload, "returncode").unwrap_or(-1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let stderr = opt_str(payload, "stderr").unwrap_or("");
    let rendered = if !stdout.is_empty() { stdout } else { stderr }.trim();
    if returncode != 0 {
        return Err(qemu_unavailable(format!(
            "cannot parse QEMU version: {rendered}"
        )));
    }
    let Some(caps) = version_re().captures(rendered) else {
        return Err(qemu_unavailable(format!(
            "cannot parse QEMU version: {rendered}"
        )));
    };
    let major: i64 = caps[1].parse().unwrap_or(0);
    let minor: i64 = caps[2].parse().unwrap_or(0);
    let micro: i64 = caps
        .get(3)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    Ok(json!({ "version": [major, minor, micro] }))
}

pub fn op_qemu_parse_accelerators(payload: &Value) -> OpsResult<Value> {
    let returncode = opt_i64(payload, "returncode").unwrap_or(-1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let stderr = opt_str(payload, "stderr").unwrap_or("");
    if returncode != 0 {
        let detail = if !stderr.is_empty() { stderr } else { stdout }.trim();
        return Err(qemu_unavailable(format!(
            "cannot query QEMU accelerators: {detail}"
        )));
    }
    let text = if !stdout.is_empty() { stdout } else { stderr };
    let accelerators: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line
                    .to_ascii_lowercase()
                    .starts_with("accelerators supported")
        })
        .map(String::from)
        .collect();
    if !accelerators.iter().any(|a| a == "tcg") {
        return Err(qemu_unavailable(format!(
            "QEMU lacks the required TCG accelerator: {accelerators:?}"
        )));
    }
    Ok(json!({ "accelerators": accelerators }))
}

pub fn op_qemu_probe_plan(payload: &Value) -> OpsResult<Value> {
    let kind = req_str(payload, "kind")?;
    const QMP_STDIN: &str =
        "{\"execute\":\"qmp_capabilities\",\"id\":\"capabilities\"}\n{\"execute\":\"quit\",\"id\":\"quit\"}\n";
    match kind {
        "sandbox" => {
            let qemu = req_str(payload, "qemu")?;
            Ok(json!({
                "argv": [
                    qemu, "-sandbox", "on", "-machine", "none", "-nodefaults",
                    "-display", "none", "-monitor", "none", "-serial", "none",
                    "-S", "-qmp", "stdio",
                ],
                "stdin": QMP_STDIN,
            }))
        }
        "user_network" => {
            let qemu = req_str(payload, "qemu")?;
            Ok(json!({
                "argv": [
                    qemu, "-machine", "none", "-nodefaults", "-display", "none",
                    "-monitor", "none", "-serial", "none", "-netdev",
                    "user,id=probe,restrict=on,ipv6=off", "-S", "-qmp", "stdio",
                ],
                "stdin": QMP_STDIN,
            }))
        }
        "host_confinement" => {
            let unshare = req_str(payload, "unshare")?;
            let python = req_str(payload, "python_executable")?;
            let launcher = req_str(payload, "launcher")?;
            let root = req_str(payload, "root")?;
            Ok(json!({
                "argv": [
                    unshare, "--propagation", "unchanged", "--user", "--map-root-user",
                    "--net", "--pid", "--fork", "--ipc", "--uts",
                    python, launcher, "--probe-chroot", root,
                ],
                "stdin": Value::Null,
            }))
        }
        "preflight" => {
            let python = req_str(payload, "python_executable")?;
            let launcher = req_str(payload, "launcher")?;
            let probe_dir = req_str(payload, "probe_dir")?;
            let qemu = req_str(payload, "qemu")?;
            let qmp_path = req_str(payload, "qmp_path")?;
            let mut argv = vec![
                python,
                launcher,
                "--no-jail",
                "--host-tmpdir",
                probe_dir,
                qemu,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            argv.extend(diskless_preflight_arguments(qmp_path));
            Ok(json!({"argv": argv, "stdin": Value::Null}))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown QEMU probe kind: {kind}"
        ))),
    }
}

pub(super) fn diskless_preflight_arguments(qmp_path: &str) -> Vec<String> {
    let mut args = [
        "-machine",
        "none",
        "-accel",
        "tcg,thread=multi",
        "-nodefaults",
        "-display",
        "none",
        "-nic",
        "none",
        "-S",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    args.extend([
        "-qmp".to_owned(),
        format!("unix:{qmp_path},server=on,wait=off"),
        "-sandbox".to_owned(),
        "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny".to_owned(),
    ]);
    args
}

pub fn op_qemu_parse_probe(payload: &Value) -> OpsResult<Value> {
    let kind = req_str(payload, "kind")?;
    let returncode = opt_i64(payload, "returncode").unwrap_or(-1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let ok = match kind {
        "sandbox" => {
            if returncode != 0 {
                false
            } else {
                let mut responses: Vec<Value> = Vec::new();
                let mut valid = true;
                for line in stdout.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(line) {
                        Ok(v) => responses.push(v),
                        Err(_) => {
                            valid = false;
                            break;
                        }
                    }
                }
                valid
                    && responses
                        .iter()
                        .any(|r| r.as_object().is_some_and(|o| o.contains_key("QMP")))
                    && responses.iter().any(|r| {
                        r.as_object().is_some_and(|o| {
                            o.get("id").and_then(Value::as_str) == Some("quit")
                                && o.contains_key("return")
                        })
                    })
            }
        }
        "user_network" => returncode == 0 && stdout.replace(' ', "").contains("\"id\":\"quit\""),
        "host_confinement" => returncode == 0 && stdout.trim() == "confined",
        _ => {
            return Err(OpsError::value_error(format!(
                "unknown QEMU probe kind: {kind}"
            )))
        }
    };
    Ok(json!({ "ok": ok }))
}

pub fn op_qemu_read_process_security(payload: &Value) -> OpsResult<Value> {
    let pid = opt_i64(payload, "pid")
        .ok_or_else(|| OpsError::value_error("missing integer field 'pid'"))?;
    let mut caps = String::new();
    let mut seccomp: Option<i64> = None;
    let mut no_new_privileges = false;
    if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("CapEff:") {
                caps = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("Seccomp:") {
                if let Ok(v) = rest.trim().parse::<i64>() {
                    seccomp = Some(v);
                }
            } else if let Some(rest) = line.strip_prefix("NoNewPrivs:") {
                no_new_privileges = rest.trim() == "1";
            }
        }
    }
    Ok(json!({
        "caps": caps,
        "seccomp": seccomp,
        "no_new_privileges": no_new_privileges,
    }))
}

pub fn op_qemu_qmp_validate(payload: &Value) -> OpsResult<Value> {
    let kind = req_str(payload, "kind")?;
    match kind {
        "response" => {
            let line = req_str(payload, "line")?;
            let command = req_str(payload, "command")?;
            let request_id = req_str(payload, "request_id")?;
            if line.is_empty() {
                return Err(qemu_unavailable(format!(
                    "QMP closed while waiting for {command}"
                )));
            }
            let response: Value = serde_json::from_str(line)
                .map_err(|e| OpsError::value_error(format!("invalid QMP JSON: {e}")))?;
            let matched = response
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id == request_id);
            if !matched {
                return Ok(json!({ "matched": false }));
            }
            if let Some(err) = response.get("error") {
                return Err(qemu_unavailable(format!("QMP {command} failed: {err}")));
            }
            Ok(json!({ "matched": true, "response": response }))
        }
        "greeting_and_status" => {
            let greeting_line = req_str(payload, "greeting_line")?;
            let greeting: Value = serde_json::from_str(greeting_line)
                .map_err(|e| qemu_unavailable(format!("invalid QMP greeting: {e}")))?;
            let qemu_ver = greeting
                .get("QMP")
                .and_then(|v| v.get("version"))
                .and_then(|v| v.get("qemu"))
                .ok_or_else(|| qemu_unavailable("QMP greeting missing version"))?;
            let major = qemu_ver
                .get("major")
                .and_then(Value::as_i64)
                .ok_or_else(|| qemu_unavailable("QMP greeting missing major version"))?;
            let minor = qemu_ver
                .get("minor")
                .and_then(Value::as_i64)
                .ok_or_else(|| qemu_unavailable("QMP greeting missing minor version"))?;
            let micro = qemu_ver
                .get("micro")
                .and_then(Value::as_i64)
                .ok_or_else(|| qemu_unavailable("QMP greeting missing micro version"))?;
            if let Some(status) = payload.get("status").filter(|v| !v.is_null()) {
                let running = status
                    .get("running")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let state = status.get("status").and_then(Value::as_str).unwrap_or("");
                if running || state != "prelaunch" {
                    return Err(qemu_unavailable(format!("unexpected QEMU state: {status}")));
                }
            }
            Ok(json!({ "qmp_version": [major, minor, micro] }))
        }
        "validate_security" => {
            let seccomp = opt_i64(payload, "seccomp");
            let no_new_privs = opt_bool(payload, "no_new_privileges", false);
            if seccomp != Some(2) {
                return Err(qemu_unavailable(format!(
                    "QEMU process lacks seccomp filter mode: {seccomp:?}"
                )));
            }
            if !no_new_privs {
                return Err(qemu_unavailable("QEMU process lacks no_new_privs"));
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown QMP validate kind: {kind}"
        ))),
    }
}
