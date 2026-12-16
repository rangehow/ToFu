//! QEMU TCG discovery, probes, QMP framing, and preflight planning (`rootless_vm/qemu`).

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{expand_user, opt_bool, opt_i64, opt_str, req_str};

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"QEMU emulator version\s+(\d+)\.(\d+)(?:\.(\d+))?")
            .expect("valid static regex: qemu_version")
    })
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

fn is_executable_metadata(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta.is_file() && (meta.mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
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
            .map(|m| is_executable_metadata(&m))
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
    if !is_executable_metadata(&meta) {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-qemu-test-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).expect("create tempdir");
            Self(dir)
        }
    }

    impl Drop for ScopedDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn timeout_and_executable_resolution_enforce_executable_bits() {
        assert_eq!(
            op_qemu_preflight_timeout(&json!({"raw": "12.5"})).unwrap(),
            json!({"timeout": 12.5})
        );
        for bad in ["0", "-3", "NaN", "inf", "abc"] {
            assert_eq!(
                op_qemu_preflight_timeout(&json!({"raw": bad})).unwrap(),
                json!({"timeout": 8.0}),
                "fallback timeout for {bad}"
            );
        }

        let dir = ScopedDir::new("exec");
        #[cfg(unix)]
        {
            let non_exec = dir.0.join("not-exec");
            fs::write(&non_exec, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600)).unwrap();

            let err_non_exec = op_qemu_resolve_executable(&json!({
                "candidate": non_exec.to_string_lossy(),
                "env_name": "ROOTLESS_VM_QEMU",
            }))
            .expect_err("non-executable candidate refused");
            assert_eq!(err_non_exec.error_type, "QemuUnavailableError");
            assert!(err_non_exec.message.contains("ROOTLESS_VM_QEMU"));

            let err_which_non_exec = op_qemu_resolve_executable(&json!({
                "which_resolved": non_exec.to_string_lossy(),
                "env_name": "ROOTLESS_VM_QEMU",
            }))
            .expect_err("non-executable which_resolved refused");
            assert_eq!(err_which_non_exec.error_type, "QemuUnavailableError");
            assert!(err_which_non_exec
                .message
                .contains("not an executable file"));
        }

        let exec = dir.0.join("fake-qemu");
        fs::write(&exec, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o700)).unwrap();
        let resolved = op_qemu_resolve_executable(&json!({
            "candidate": exec.to_string_lossy(),
            "env_name": "ROOTLESS_VM_QEMU",
        }))
        .expect("executable resolved");
        assert_eq!(
            resolved["path"],
            json!(fs::canonicalize(&exec).unwrap().to_string_lossy())
        );
    }

    #[test]
    fn version_and_accelerator_parsers_require_tcg_and_zero_exit() {
        let v3 = op_qemu_parse_version(&json!({
            "returncode": 0,
            "stdout": "QEMU emulator version 9.1.2 (Debian 1:9.1.2)\nCopyright...",
        }))
        .unwrap();
        assert_eq!(v3, json!({"version": [9, 1, 2]}));

        let v2 = op_qemu_parse_version(&json!({
            "returncode": 0,
            "stdout": "",
            "stderr": "QEMU emulator version 8.2\n",
        }))
        .unwrap();
        assert_eq!(v2, json!({"version": [8, 2, 0]}));

        let bad_rc = op_qemu_parse_version(&json!({
            "returncode": 1,
            "stdout": "QEMU emulator version 9.0.0",
        }))
        .expect_err("nonzero rc refused");
        assert_eq!(bad_rc.error_type, "QemuUnavailableError");
        assert!(bad_rc.message.starts_with("cannot parse QEMU version:"));

        let bad_text = op_qemu_parse_version(&json!({
            "returncode": 0,
            "stdout": "not qemu",
        }))
        .expect_err("unparseable banner refused");
        assert_eq!(bad_text.error_type, "QemuUnavailableError");

        let accels = op_qemu_parse_accelerators(&json!({
            "returncode": 0,
            "stdout": "Accelerators supported in QEMU binary:\nkvm\ntcg\n",
        }))
        .unwrap();
        assert_eq!(accels, json!({"accelerators": ["kvm", "tcg"]}));

        let no_tcg = op_qemu_parse_accelerators(&json!({
            "returncode": 0,
            "stdout": "Accelerators supported in QEMU binary:\nkvm\n",
        }))
        .expect_err("missing tcg refused");
        assert_eq!(no_tcg.error_type, "QemuUnavailableError");
        assert!(no_tcg
            .message
            .contains("lacks the required TCG accelerator"));

        let accel_rc = op_qemu_parse_accelerators(&json!({
            "returncode": 127,
            "stderr": "failed",
        }))
        .expect_err("nonzero rc refused");
        assert_eq!(accel_rc.message, "cannot query QEMU accelerators: failed");
    }

    #[test]
    fn probe_planning_and_parsing_cover_sandbox_network_confinement_and_preflight() {
        let sandbox_plan = op_qemu_probe_plan(&json!({
            "kind": "sandbox",
            "qemu": "/usr/bin/qemu-system-x86_64",
        }))
        .unwrap();
        assert_eq!(sandbox_plan["argv"][1], json!("-sandbox"));
        assert!(sandbox_plan["stdin"]
            .as_str()
            .unwrap()
            .contains("qmp_capabilities"));

        let net_plan = op_qemu_probe_plan(&json!({
            "kind": "user_network",
            "qemu": "/usr/bin/qemu-system-x86_64",
        }))
        .unwrap();
        assert!(net_plan["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("user,id=probe,restrict=on,ipv6=off")));

        let conf_plan = op_qemu_probe_plan(&json!({
            "kind": "host_confinement",
            "unshare": "/usr/bin/unshare",
            "python_executable": "/usr/bin/python3",
            "launcher": "/opt/launcher.py",
            "root": "/tmp/empty",
        }))
        .unwrap();
        assert_eq!(conf_plan["argv"][0], json!("/usr/bin/unshare"));
        assert_eq!(conf_plan["stdin"], Value::Null);

        let preflight_plan = op_qemu_probe_plan(&json!({
            "kind": "preflight",
            "python_executable": "/usr/bin/python3",
            "launcher": "/opt/launcher.py",
            "probe_dir": "/var/probe",
            "qemu": "/usr/bin/qemu",
            "qmp_path": "/var/probe/qmp.sock",
        }))
        .unwrap();
        assert!(preflight_plan["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("unix:/var/probe/qmp.sock,server=on,wait=off")));

        assert_eq!(
            op_qemu_probe_plan(&json!({"kind": "unknown"}))
                .unwrap_err()
                .message,
            "unknown QEMU probe kind: unknown"
        );

        // Parse sandbox probe: requires QMP greeting + quit return + valid JSON lines + rc==0.
        let valid_sandbox = "{\"QMP\":{\"version\":{}}}\n{\"id\":\"quit\",\"return\":{}}\n";
        assert_eq!(
            op_qemu_parse_probe(
                &json!({"kind": "sandbox", "returncode": 0, "stdout": valid_sandbox})
            )
            .unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            op_qemu_parse_probe(
                &json!({"kind": "sandbox", "returncode": 0, "stdout": "{bad\n{\"QMP\":{}}\n"})
            )
            .unwrap(),
            json!({"ok": false})
        );
        assert_eq!(
            op_qemu_parse_probe(
                &json!({"kind": "sandbox", "returncode": 1, "stdout": valid_sandbox})
            )
            .unwrap(),
            json!({"ok": false})
        );

        assert_eq!(
            op_qemu_parse_probe(
                &json!({"kind": "user_network", "returncode": 0, "stdout": "{\"id\": \"quit\"}"})
            )
            .unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            op_qemu_parse_probe(
                &json!({"kind": "host_confinement", "returncode": 0, "stdout": " confined \n"})
            )
            .unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            op_qemu_parse_probe(
                &json!({"kind": "host_confinement", "returncode": 0, "stdout": "escaped"})
            )
            .unwrap(),
            json!({"ok": false})
        );
    }

    #[test]
    fn qmp_validation_and_process_security_checks_enforce_strict_contracts() {
        // Response matching, non-matching events, empty EOF, invalid JSON, and QMP errors.
        let matched = op_qemu_qmp_validate(&json!({
            "kind": "response",
            "line": "{\"id\":\"cap-1\",\"return\":{}}",
            "command": "qmp_capabilities",
            "request_id": "cap-1",
        }))
        .unwrap();
        assert_eq!(matched["matched"], json!(true));

        let unmatched = op_qemu_qmp_validate(&json!({
            "kind": "response",
            "line": "{\"event\":\"SHUTDOWN\"}",
            "command": "qmp_capabilities",
            "request_id": "cap-1",
        }))
        .unwrap();
        assert_eq!(unmatched, json!({"matched": false}));

        let eof = op_qemu_qmp_validate(&json!({
            "kind": "response",
            "line": "",
            "command": "quit",
            "request_id": "q1",
        }))
        .expect_err("empty line means closed QMP");
        assert_eq!(eof.message, "QMP closed while waiting for quit");

        let qmp_err = op_qemu_qmp_validate(&json!({
            "kind": "response",
            "line": "{\"id\":\"q1\",\"error\":{\"class\":\"GenericError\"}}",
            "command": "query-status",
            "request_id": "q1",
        }))
        .expect_err("QMP error reply must fail");
        assert!(qmp_err.message.starts_with("QMP query-status failed:"));

        // Greeting and prelaunch status validation.
        let greeting = "{\"QMP\":{\"version\":{\"qemu\":{\"major\":9,\"minor\":1,\"micro\":0}}}}";
        assert_eq!(
            op_qemu_qmp_validate(&json!({
                "kind": "greeting_and_status",
                "greeting_line": greeting,
                "status": {"running": false, "status": "prelaunch"},
            }))
            .unwrap(),
            json!({"qmp_version": [9, 1, 0]})
        );
        let running_err = op_qemu_qmp_validate(&json!({
            "kind": "greeting_and_status",
            "greeting_line": greeting,
            "status": {"running": true, "status": "running"},
        }))
        .expect_err("running state rejected");
        assert!(running_err.message.starts_with("unexpected QEMU state:"));

        // Seccomp mode 2 and no_new_privileges required.
        assert_eq!(
            op_qemu_qmp_validate(&json!({
                "kind": "validate_security",
                "seccomp": 2,
                "no_new_privileges": true,
            }))
            .unwrap(),
            json!({"ok": true})
        );
        assert!(op_qemu_qmp_validate(&json!({
            "kind": "validate_security",
            "seccomp": 0,
            "no_new_privileges": true,
        }))
        .unwrap_err()
        .message
        .contains("seccomp filter mode"));
        assert_eq!(
            op_qemu_qmp_validate(&json!({
                "kind": "validate_security",
                "seccomp": 2,
                "no_new_privileges": false,
            }))
            .unwrap_err()
            .message,
            "QEMU process lacks no_new_privs"
        );

        // Reading /proc/<self>/status parses real kernel fields without panicking.
        let self_sec = op_qemu_read_process_security(&json!({"pid": std::process::id()})).unwrap();
        assert!(self_sec["caps"].as_str().unwrap().len() >= 16);
        assert!(self_sec["seccomp"].is_i64());
    }
}
