//! Ephemeral QEMU session validation, disk planning, and command assembly (`rootless_vm/session.py`).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    checked_regular_file, expand_user, make_absolute, map_io_err, mkdir_p_mode, opt_bool, opt_f64,
    opt_i64, opt_str, req_str, resolve_non_strict, shlex_join,
};
use super::host_paths::{validate_host_path_inner, HostPathContext};

pub const CONTROL_PLANE_GUEST_HOST: &str = "10.0.2.101";
pub const MAX_LOOPBACK_SERVICES: usize = 8;
const MARKER_NAME: &str = ".rootless-vm-session.json";

fn service_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").unwrap())
}

fn qemu_unavailable(msg: impl Into<String>) -> OpsError {
    OpsError::new("QemuUnavailableError", msg)
}

pub fn validate_loopback_forward_obj(val: &Value) -> OpsResult<(String, String, i64)> {
    let Some(obj) = val.as_object() else {
        return Err(OpsError::value_error(
            "loopback_services entries must be LoopbackServiceForward values",
        ));
    };
    let name = match obj.get("name").and_then(Value::as_str) {
        Some(n) if service_name_re().is_match(n) => n,
        _ => {
            return Err(OpsError::value_error(
                "loopback service name must be lowercase ASCII with optional hyphens",
            ))
        }
    };
    let guest_host = obj.get("guest_host").and_then(Value::as_str).unwrap_or("");
    if guest_host != CONTROL_PLANE_GUEST_HOST {
        return Err(OpsError::value_error(format!(
            "loopback service guest_host must be {CONTROL_PLANE_GUEST_HOST}"
        )));
    }
    let mut guest_port_out: i64 = 0;
    for label in ["guest_port", "host_port"] {
        let port = obj
            .get(label)
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
            .filter(|&p| (1..=65535).contains(&p))
            .ok_or_else(|| {
                OpsError::value_error(format!(
                    "loopback service {label} must be an integer between 1 and 65535"
                ))
            })?;
        if label == "guest_port" {
            guest_port_out = port;
        }
    }
    let max_bytes = obj
        .get("maximum_bytes")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .unwrap_or(0);
    if max_bytes < 1024 * 1024 {
        return Err(OpsError::value_error(
            "loopback service maximum_bytes must be at least 1 MiB",
        ));
    }
    let max_conns = obj
        .get("maximum_connections")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .unwrap_or(0);
    if !(1..=32).contains(&max_conns) {
        return Err(OpsError::value_error(
            "loopback service maximum_connections must be between 1 and 32",
        ));
    }
    Ok((name.to_string(), guest_host.to_string(), guest_port_out))
}

pub fn op_session_qmp_start_timeout(payload: &Value) -> OpsResult<Value> {
    let raw = opt_str(payload, "raw").unwrap_or("15");
    let timeout = match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => v,
        _ => 15.0,
    };
    Ok(json!({ "timeout": timeout }))
}

pub fn op_session_private_state_root(payload: &Value) -> OpsResult<Value> {
    let raw = req_str(payload, "path")?;
    let cwd = opt_str(payload, "cwd");
    let ctx = HostPathContext::from_payload(payload)?;
    let expanded_abs = make_absolute(&expand_user(raw, Some(&ctx.home)), cwd);
    let validated = validate_host_path_inner(&expanded_abs.to_string_lossy(), &ctx)?;
    if let Ok(lmeta) = fs::symlink_metadata(&validated) {
        if lmeta.file_type().is_symlink() {
            return Err(OpsError::value_error(format!(
                "state root must not be a symbolic link: {}",
                validated.display()
            )));
        }
    }
    let resolved = resolve_non_strict(&validated);
    if resolved.exists() {
        let lmeta = fs::symlink_metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
        if lmeta.file_type().is_symlink() || !lmeta.file_type().is_dir() {
            return Err(OpsError::value_error(format!(
                "state root must be a real directory: {}",
                resolved.display()
            )));
        }
        let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
        if (meta.mode() & 0o077) != 0 {
            return Err(OpsError::permission_error(format!(
                "state root must not be group/world accessible: {}",
                resolved.display()
            )));
        }
        if meta.uid() != ctx.euid {
            return Err(OpsError::permission_error(format!(
                "state root must be current-user-owned: {}",
                resolved.display()
            )));
        }
    } else {
        mkdir_p_mode(&resolved, 0o700)?;
    }
    if let Some(session_id) = opt_str(payload, "create_session_id") {
        let confined = opt_bool(payload, "confined", true);
        let session_dir = resolved.join(session_id);
        fs::create_dir(&session_dir).map_err(|e| map_io_err(e, &session_dir))?;
        fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| map_io_err(e, &session_dir))?;
        let marker = session_dir.join(MARKER_NAME);
        let marker_text = format!(
            "{}\n",
            serde_json::to_string(&json!({ "schema": 1, "session_id": session_id })).unwrap()
        );
        fs::write(&marker, marker_text.as_bytes()).map_err(|e| map_io_err(e, &marker))?;
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600))
            .map_err(|e| map_io_err(e, &marker))?;
        let jail_root = if confined {
            Some(session_dir.join("jail"))
        } else {
            None
        };
        let run_dir = match &jail_root {
            Some(j) => j.join("run"),
            None => session_dir.clone(),
        };
        mkdir_p_mode(&run_dir, 0o700)?;
        return Ok(json!({
            "path": resolved.to_string_lossy(),
            "session_dir": session_dir.to_string_lossy(),
            "marker": marker.to_string_lossy(),
            "jail_root": jail_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "run_dir": run_dir.to_string_lossy(),
        }));
    }
    Ok(json!({ "path": resolved.to_string_lossy() }))
}

pub fn op_session_validate_loopback_forward(payload: &Value) -> OpsResult<Value> {
    validate_loopback_forward_obj(payload)?;
    Ok(json!({ "ok": true }))
}

pub fn op_session_validate_spec_pre(payload: &Value) -> OpsResult<Value> {
    let euid = opt_i64(payload, "euid").unwrap_or(-1);
    let uid = opt_i64(payload, "uid").unwrap_or(-1);
    if euid == 0 || uid == 0 {
        return Err(OpsError::permission_error(
            "host root execution is forbidden; run as an ordinary user",
        ));
    }
    let network_valid = opt_bool(payload, "network_is_enum", false);
    let network = opt_str(payload, "network").unwrap_or("");
    if !network_valid || !matches!(network, "none" | "public") {
        return Err(OpsError::value_error(
            "only fail-closed network=none and proxied public egress are implemented",
        ));
    }
    let egress_max_bytes = opt_i64(payload, "egress_max_bytes").unwrap_or(0);
    if egress_max_bytes < 1024 * 1024 {
        return Err(OpsError::value_error(
            "egress_max_bytes must be at least 1 MiB",
        ));
    }
    let egress_global = opt_i64(payload, "egress_global_concurrency").unwrap_or(0);
    if !(1..=128).contains(&egress_global) {
        return Err(OpsError::value_error(
            "egress_global_concurrency must be between 1 and 128",
        ));
    }
    if !opt_bool(payload, "loopback_services_is_tuple", false) {
        return Err(OpsError::value_error(
            "loopback_services must be an immutable tuple",
        ));
    }
    let services = payload
        .get("loopback_services")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("loopback_services must be an immutable tuple"))?;
    if services.len() > MAX_LOOPBACK_SERVICES {
        return Err(OpsError::value_error(format!(
            "at most {MAX_LOOPBACK_SERVICES} loopback services are allowed"
        )));
    }
    let mut names: HashSet<String> = HashSet::new();
    let mut endpoints: HashSet<(String, i64)> = HashSet::new();
    for item in services {
        let (name, host, port) = validate_loopback_forward_obj(item)?;
        if !names.insert(name) || !endpoints.insert((host, port)) {
            return Err(OpsError::value_error(
                "loopback service names and guest endpoints must be unique",
            ));
        }
    }
    let has_restricted_network = network == "public" || !services.is_empty();
    Ok(json!({ "has_restricted_network": has_restricted_network }))
}

pub fn op_session_validate_spec_post(payload: &Value) -> OpsResult<Value> {
    let has_restricted_network = opt_bool(payload, "has_restricted_network", false);
    let require_qemu_sandbox = opt_bool(payload, "require_qemu_sandbox", true);
    let has_egress_bridge = opt_bool(payload, "has_egress_bridge", false);
    let has_qemu_img = opt_bool(payload, "has_qemu_img", false);

    if has_restricted_network && !opt_bool(payload, "supports_user_network", false) {
        return Err(qemu_unavailable(
            "QEMU was built without rootless user-network support",
        ));
    }
    if require_qemu_sandbox && !opt_bool(payload, "supports_sandbox", false) {
        return Err(qemu_unavailable(
            "QEMU was built without seccomp sandbox support; refusing unsafe session",
        ));
    }
    if require_qemu_sandbox && !opt_bool(payload, "supports_host_confinement", false) {
        return Err(qemu_unavailable(
            "unprivileged user/net/PID namespace confinement is unavailable",
        ));
    }
    if require_qemu_sandbox && has_restricted_network && !has_egress_bridge {
        return Err(qemu_unavailable(
            "the native rootless bridge is required for restricted networking",
        ));
    }
    let memory_mib = opt_i64(payload, "memory_mib").unwrap_or(0);
    if !(128..=1024 * 1024).contains(&memory_mib) {
        return Err(OpsError::value_error(
            "memory_mib must be between 128 and 1048576",
        ));
    }
    let cpus = opt_i64(payload, "cpus").unwrap_or(0);
    if !(1..=256).contains(&cpus) {
        return Err(OpsError::value_error("cpus must be between 1 and 256"));
    }
    if let Some(vts) = payload.get("virtual_time_shift").filter(|v| !v.is_null()) {
        let Some(v) = vts.as_i64() else {
            return Err(OpsError::value_error(
                "virtual_time_shift must be between 0 and 10",
            ));
        };
        if !(0..=10).contains(&v) {
            return Err(OpsError::value_error(
                "virtual_time_shift must be between 0 and 10",
            ));
        }
    }
    let dpt = opt_f64(payload, "disk_prepare_timeout_sec");
    if !matches!(dpt, Some(v) if v.is_finite() && (1.0..=86400.0).contains(&v)) {
        return Err(OpsError::value_error(
            "disk_prepare_timeout_sec must be finite and in 1..86400",
        ));
    }
    let home = opt_str(payload, "home");
    let base_disk = match opt_str(payload, "base_disk") {
        Some(p) => Some(checked_regular_file(p, home, "base_disk")?),
        None => None,
    };
    let kernel = match opt_str(payload, "kernel") {
        Some(p) => Some(checked_regular_file(p, home, "kernel")?),
        None => None,
    };
    let initrd = match opt_str(payload, "initrd") {
        Some(p) => Some(checked_regular_file(p, home, "initrd")?),
        None => None,
    };
    if let Some(ro_arr) = payload.get("read_only_images").and_then(Value::as_array) {
        for item in ro_arr {
            if let Some(p) = item.as_str() {
                checked_regular_file(p, home, "read_only_image")?;
            }
        }
    }
    if base_disk.is_none() && kernel.is_none() {
        return Err(OpsError::value_error("a base_disk or kernel is required"));
    }
    if initrd.is_some() && kernel.is_none() {
        return Err(OpsError::value_error("initrd requires kernel"));
    }
    if base_disk.is_some() && !has_qemu_img {
        return Err(qemu_unavailable(
            "qemu-img is required for copy-on-write disks",
        ));
    }
    if let Some(dvs) = payload
        .get("disk_virtual_size_gib")
        .filter(|v| !v.is_null())
    {
        if dvs.as_i64().unwrap_or(0) < 1 {
            return Err(OpsError::value_error(
                "disk_virtual_size_gib must be positive",
            ));
        }
    }
    Ok(json!({ "ok": true }))
}

pub fn op_session_parse_ldd(payload: &Value) -> OpsResult<Value> {
    let executable = req_str(payload, "executable")?;
    let returncode = opt_i64(payload, "returncode").unwrap_or(-1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    if returncode != 0 {
        return Err(OpsError::runtime_error(format!(
            "cannot inspect trusted executable dependencies: {executable}"
        )));
    }
    let mut libraries: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw_line in stdout.lines() {
        let fields: Vec<&str> = raw_line.split_whitespace().collect();
        let candidate = if fields.len() >= 3 && fields[1] == "=>" && fields[2].starts_with('/') {
            fields[2]
        } else if !fields.is_empty() && fields[0].starts_with('/') {
            fields[0]
        } else {
            ""
        };
        if !candidate.is_empty() {
            let p = Path::new(candidate);
            let resolved = fs::canonicalize(p).map_err(|e| map_io_err(e, p))?;
            if !resolved.is_file() {
                return Err(OpsError::runtime_error(format!(
                    "dependency is not a regular file: {}",
                    resolved.display()
                )));
            }
            if seen.insert(candidate.to_string()) {
                libraries.push(candidate.to_string());
            }
        }
    }
    Ok(json!({ "libraries": libraries }))
}

pub fn op_session_plan_disk_chain(payload: &Value) -> OpsResult<Value> {
    let qemu_img = req_str(payload, "qemu_img")?;
    let inputs_dir = Path::new(req_str(payload, "inputs_dir")?);
    let stdout = req_str(payload, "stdout")?;
    let chain: Value = serde_json::from_str(stdout)
        .map_err(|_| OpsError::runtime_error("qemu-img returned an invalid backing chain"))?;
    let Some(arr) = chain.as_array() else {
        return Err(OpsError::runtime_error(
            "base disk must have between 1 and 16 backing layers",
        ));
    };
    if arr.is_empty() || arr.len() > 16 {
        return Err(OpsError::runtime_error(
            "base disk must have between 1 and 16 backing layers",
        ));
    }

    let mut layers: Vec<(PathBuf, String, PathBuf, String)> = Vec::with_capacity(arr.len());
    for (index, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(OpsError::runtime_error(
                "qemu-img returned an invalid backing chain",
            ));
        };
        let (Some(filename), Some(image_format)) = (
            obj.get("filename").and_then(Value::as_str),
            obj.get("format").and_then(Value::as_str),
        ) else {
            return Err(OpsError::runtime_error(
                "qemu-img omitted a backing layer filename or format",
            ));
        };
        let source = fs::canonicalize(filename).map_err(|e| map_io_err(e, Path::new(filename)))?;
        if !source.is_file() {
            return Err(OpsError::runtime_error(format!(
                "backing layer is not a regular file: {}",
                source.display()
            )));
        }
        let guest = if index == 0 {
            "/inputs/base.qcow2".to_string()
        } else {
            format!("/inputs/backing-{index}.img")
        };
        let name = Path::new(&guest)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let target = inputs_dir.join(name);
        layers.push((target, guest, source, image_format.to_string()));
    }

    let clones: Vec<Value> = layers
        .iter()
        .map(|(target, _, source, _)| {
            json!({
                "source": source.to_string_lossy(),
                "target": target.to_string_lossy(),
            })
        })
        .collect();

    let mut rebases: Vec<Vec<String>> = Vec::new();
    for idx in 0..layers.len().saturating_sub(1) {
        let (ref target, _, _, ref image_format) = layers[idx];
        let (_, ref next_guest, _, ref next_format) = layers[idx + 1];
        rebases.push(vec![
            qemu_img.to_string(),
            "rebase".into(),
            "-u".into(),
            "-f".into(),
            image_format.clone(),
            "-F".into(),
            next_format.clone(),
            "-b".into(),
            next_guest.clone(),
            target.to_string_lossy().into_owned(),
        ]);
    }
    let targets: Vec<String> = layers
        .iter()
        .map(|(t, _, _, _)| t.to_string_lossy().into_owned())
        .collect();
    Ok(json!({
        "clones": clones,
        "rebases": rebases,
        "targets": targets,
    }))
}

pub fn op_session_plan_overlay(payload: &Value) -> OpsResult<Value> {
    let qemu_img = req_str(payload, "qemu_img")?;
    let stdout = req_str(payload, "stdout")?;
    let confined = opt_bool(payload, "confined", true);
    let base_disk_resolved = req_str(payload, "base_disk_resolved")?;
    let overlay_path = req_str(payload, "overlay_path")?;
    let overlay_name = req_str(payload, "overlay_name")?;
    let disk_virtual_size_gib = opt_i64(payload, "disk_virtual_size_gib");

    let image_info: Value = serde_json::from_str(stdout)
        .map_err(|_| OpsError::runtime_error("qemu-img did not report a base disk format"))?;
    let base_format = image_info
        .get("format")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OpsError::runtime_error("qemu-img did not report a base disk format"))?;
    let base_virtual_size = image_info
        .get("virtual-size")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            OpsError::runtime_error("qemu-img did not report a valid base virtual size")
        })?;
    let requested_bytes = disk_virtual_size_gib.map(|g| g * 1024 * 1024 * 1024);

    let mut command: Vec<String> = vec![
        qemu_img.into(),
        "create".into(),
        "-f".into(),
        "qcow2".into(),
        "-B".into(),
        base_format.into(),
        "-b".into(),
        if confined {
            "../inputs/base.qcow2".into()
        } else {
            base_disk_resolved.into()
        },
    ];
    if confined {
        command.push("-u".into());
    }
    command.push(if confined {
        overlay_name.into()
    } else {
        overlay_path.into()
    });
    if confined {
        let size = base_virtual_size.max(requested_bytes.unwrap_or(0));
        command.push(size.to_string());
    } else if let Some(req_b) = requested_bytes {
        if req_b > base_virtual_size {
            command.push(format!("{}G", disk_virtual_size_gib.unwrap()));
        }
    }
    let effective_size = base_virtual_size.max(requested_bytes.unwrap_or(base_virtual_size));
    Ok(json!({
        "argv": command,
        "overlay_virtual_size_bytes": effective_size,
    }))
}

pub fn op_session_command(payload: &Value) -> OpsResult<Value> {
    let prlimit = opt_str(payload, "prlimit_which").filter(|s| !s.is_empty());
    let Some(prlimit_s) = prlimit else {
        return Err(qemu_unavailable(
            "prlimit is required to bound QEMU host resource consumption",
        ));
    };
    let prlimit_res = fs::canonicalize(prlimit_s).unwrap_or_else(|_| Path::new(prlimit_s).into());
    let launcher = req_str(payload, "launcher")?;
    let pdeath = req_str(payload, "parent_death_wrapper")?;
    let python = req_str(payload, "python_executable")?;
    let qemu = req_str(payload, "qemu")?;
    let memory_mib = opt_i64(payload, "memory_mib").unwrap_or(1024);
    let cpus = opt_i64(payload, "cpus").unwrap_or(2);
    let confined = opt_bool(payload, "confined", true);
    let paused = opt_bool(payload, "paused", false);
    let supports_sandbox = opt_bool(payload, "supports_sandbox", false);
    let virtual_time_shift = opt_i64(payload, "virtual_time_shift");
    let overlay_vsize = opt_i64(payload, "overlay_virtual_size_bytes");
    let disk_virtual_size_gib = opt_i64(payload, "disk_virtual_size_gib");

    let address_space_bytes = (memory_mib * 2 + 2048) * 1024 * 1024;
    let gib: i64 = 1024 * 1024 * 1024;
    let file_size_bytes = match overlay_vsize {
        Some(v) => v + 2 * gib,
        None => (disk_virtual_size_gib.unwrap_or(22) + 2) * gib,
    };

    let mut cmd: Vec<String> = vec![
        prlimit_res.to_string_lossy().into_owned(),
        "--core=0:0".into(),
        "--nofile=256:256".into(),
        format!("--as={address_space_bytes}:{address_space_bytes}"),
        format!("--fsize={file_size_bytes}:{file_size_bytes}"),
        "--".into(),
    ];

    if confined {
        let unshare = req_str(payload, "unshare")?;
        let jail_root = req_str(payload, "jail_root")?;
        cmd.extend([
            unshare.into(),
            "--propagation".into(),
            "unchanged".into(),
            "--user".into(),
            "--map-root-user".into(),
            "--net".into(),
            "--pid".into(),
            "--fork".into(),
            "--ipc".into(),
            "--uts".into(),
            python.into(),
            pdeath.into(),
            python.into(),
            launcher.into(),
            "--chroot".into(),
            jail_root.into(),
        ]);
    } else {
        cmd.extend([python.into(), launcher.into(), "--no-jail".into()]);
    }

    let accelerator = if virtual_time_shift.is_some() {
        "tcg,thread=single,tb-size=512"
    } else {
        "tcg,thread=multi,tb-size=512"
    };
    let serial_guest = req_str(payload, "serial_guest_path")?;
    let qga_guest = req_str(payload, "qga_guest_path")?;
    let qmp_guest = req_str(payload, "qmp_guest_path")?;

    cmd.extend([
        qemu.into(),
        "-accel".into(),
        accelerator.into(),
        "-machine".into(),
        "q35,vmport=off".into(),
        "-cpu".into(),
        "max,-svm,-vmx".into(),
        "-m".into(),
        memory_mib.to_string(),
        "-smp".into(),
        cpus.to_string(),
        "-nodefaults".into(),
        "-no-reboot".into(),
        "-display".into(),
        "none".into(),
        "-monitor".into(),
        "none".into(),
        "-serial".into(),
        format!("file:{serial_guest}"),
        "-chardev".into(),
        format!("socket,path={qga_guest},server=on,wait=off,id=qga0"),
        "-device".into(),
        "virtio-serial-pci,id=virtio-serial0".into(),
        "-device".into(),
        "virtserialport,chardev=qga0,name=org.qemu.guest_agent.0".into(),
        "-qmp".into(),
        format!("unix:{qmp_guest},server=on,wait=off"),
    ]);

    if let Some(vts) = virtual_time_shift {
        cmd.extend([
            "-icount".into(),
            format!("shift={vts},sleep=off"),
            "-rtc".into(),
            "clock=vm".into(),
        ]);
    }
    if let Some(bios) = opt_str(payload, "bios_guest_path") {
        cmd.extend(["-bios".into(), bios.into()]);
    }

    let egress_bridge_py = opt_str(payload, "egress_bridge_py").unwrap_or("");
    let egress_bridge_bin = opt_str(payload, "egress_bridge");
    let mut guest_forwards: Vec<String> = Vec::new();
    if let Some(forwards) = payload.get("forwards").and_then(Value::as_array) {
        for fwd in forwards {
            let guest_host = req_str(fwd, "guest_host")?;
            let guest_port = opt_i64(fwd, "guest_port")
                .ok_or_else(|| OpsError::value_error("missing 'guest_port'"))?;
            let jailed_socket = req_str(fwd, "jailed_socket")?;
            let host_socket = req_str(fwd, "host_socket")?;
            let bridge_parts: Vec<&str> = if confined {
                let bridge = egress_bridge_bin.ok_or_else(|| {
                    OpsError::runtime_error("confined forward requires egress_bridge binary")
                })?;
                vec![bridge, "--socket", jailed_socket]
            } else {
                vec![python, egress_bridge_py, "--socket", host_socket]
            };
            let bridge_command = shlex_join(&bridge_parts);
            guest_forwards.push(format!(
                "guestfwd=tcp:{guest_host}:{guest_port}-cmd:{bridge_command}"
            ));
        }
    }

    if guest_forwards.is_empty() {
        cmd.extend(["-nic".into(), "none".into()]);
    } else {
        cmd.extend([
            "-netdev".into(),
            format!(
                "user,id=egress,restrict=on,ipv6=off,{}",
                guest_forwards.join(",")
            ),
            "-device".into(),
            "virtio-net-pci,netdev=egress,romfile=".into(),
        ]);
    }

    if supports_sandbox {
        let restricted = !guest_forwards.is_empty();
        let policy = if restricted { "allow" } else { "deny" };
        cmd.extend([
            "-sandbox".into(),
            format!(
                "on,obsolete=deny,elevateprivileges={policy},spawn={policy},resourcecontrol=deny"
            ),
        ]);
    }
    if paused {
        cmd.push("-S".into());
    }
    if let Some(ov) = opt_str(payload, "overlay_guest_path") {
        cmd.extend([
            "-drive".into(),
            format!("file={ov},format=qcow2,if=virtio,cache=writeback"),
        ]);
    }
    if let Some(k) = opt_str(payload, "kernel_guest_path") {
        cmd.extend(["-kernel".into(), k.into()]);
    }
    if let Some(initrd) = opt_str(payload, "initrd_guest_path") {
        cmd.extend(["-initrd".into(), initrd.into()]);
    }
    if opt_bool(payload, "has_kernel", false) {
        if let Some(append) = opt_str(payload, "kernel_append").filter(|s| !s.is_empty()) {
            cmd.extend(["-append".into(), append.into()]);
        }
    }
    if let Some(ro_paths) = payload
        .get("read_only_guest_paths")
        .and_then(Value::as_array)
    {
        for (index, item) in ro_paths.iter().enumerate() {
            let Some(image) = item.as_str() else {
                continue;
            };
            let file_node = format!("readonly-file-{index}");
            let raw_node = format!("readonly-raw-{index}");
            let file_dev = serde_json::to_string(&json!({
                "driver": "file",
                "filename": image,
                "node-name": file_node,
                "read-only": true,
            }))
            .unwrap();
            let raw_dev = serde_json::to_string(&json!({
                "driver": "raw",
                "file": file_node,
                "node-name": raw_node,
                "read-only": true,
            }))
            .unwrap();
            cmd.extend([
                "-blockdev".into(),
                file_dev,
                "-blockdev".into(),
                raw_dev,
                "-device".into(),
                format!("ide-cd,drive={raw_node}"),
            ]);
        }
    }
    Ok(json!({ "argv": cmd }))
}

pub fn op_session_qmp_qga_ready(payload: &Value) -> OpsResult<Value> {
    let ready = payload
        .get("chardevs")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|item| {
                item.as_object().is_some_and(|obj| {
                    obj.get("label").and_then(Value::as_str) == Some("qga0")
                        && obj.get("frontend-open").and_then(Value::as_bool) == Some(true)
                })
            })
        });
    Ok(json!({ "ready": ready }))
}

pub fn op_session_validate_delete(payload: &Value) -> OpsResult<Value> {
    let state_root = resolve_non_strict(Path::new(req_str(payload, "state_root")?));
    let session_dir = resolve_non_strict(Path::new(req_str(payload, "session_dir")?));
    let session_id = req_str(payload, "session_id")?;

    let parent_ok = session_dir.parent() == Some(state_root.as_path());
    let name_ok = session_dir.file_name().and_then(|n| n.to_str()) == Some(session_id);
    if !parent_ok || !name_ok {
        return Err(OpsError::runtime_error(format!(
            "refusing to delete unexpected session path: {}",
            session_dir.display()
        )));
    }
    let marker = session_dir.join(MARKER_NAME);
    let raw = fs::read_to_string(&marker).map_err(|_| {
        OpsError::runtime_error(format!(
            "refusing to delete unmarked session: {}",
            session_dir.display()
        ))
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| {
        OpsError::runtime_error(format!(
            "refusing to delete unmarked session: {}",
            session_dir.display()
        ))
    })?;
    if parsed != json!({ "schema": 1, "session_id": session_id }) {
        return Err(OpsError::runtime_error(format!(
            "refusing to delete session with invalid marker: {}",
            session_dir.display()
        )));
    }
    Ok(json!({ "actual": session_dir.to_string_lossy() }))
}
