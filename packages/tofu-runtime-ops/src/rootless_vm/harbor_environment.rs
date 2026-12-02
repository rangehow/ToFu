//! Harbor RootlessQemuEnvironment planning, OCI 1.2.0 config, and command builders (`rootless_vm/harbor_environment.py`).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    checked_regular_file, has_parent_dir, normalize_posix_lexical, opt_bool, opt_f64, opt_i64,
    opt_str, py_repr_str, req_str, shlex_join, shlex_quote, verify_file_sha256,
};
use super::dockerfile::dockerfile_base_image_inner;
use super::image_cache::GUEST_NIC_SETUP;
use super::session::{
    validate_loopback_forward_obj, CONTROL_PLANE_GUEST_HOST, MAX_LOOPBACK_SERVICES,
};

const CONTAINER: &str = "task-env";
const SECRET_ENV_MARKERS: &[&str] = &["API_KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD"];
const ALLOWED_FORWARD_KEYS: &[&str] = &[
    "name",
    "guest_port",
    "host_port",
    "guest_host",
    "maximum_bytes",
    "maximum_connections",
];

pub fn parse_loopback_forwards_inner(raw: &Value) -> OpsResult<Vec<Value>> {
    if raw.is_null() || raw.as_str() == Some("") {
        return Ok(Vec::new());
    }
    let parsed_storage: Value;
    let items: &Value = if let Some(s) = raw.as_str() {
        parsed_storage = serde_json::from_str(s)
            .map_err(|_| OpsError::value_error("loopback_service_forwards must be valid JSON"))?;
        &parsed_storage
    } else {
        raw
    };
    let Some(arr) = items.as_array() else {
        return Err(OpsError::value_error(
            "loopback_service_forwards must be a list",
        ));
    };
    let mut normalized: Vec<Value> = Vec::with_capacity(arr.len());
    let mut names: HashSet<String> = HashSet::new();
    let mut endpoints: HashSet<(String, i64)> = HashSet::new();
    for (index, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(OpsError::value_error(format!(
                "loopback service {index} must be an object"
            )));
        };
        for key in obj.keys() {
            if !ALLOWED_FORWARD_KEYS.contains(&key.as_str()) {
                return Err(OpsError::value_error(format!(
                    "loopback service {index} has unsupported fields"
                )));
            }
        }
        if !obj.contains_key("name")
            || !obj.contains_key("guest_port")
            || !obj.contains_key("host_port")
        {
            return Err(OpsError::value_error(format!(
                "loopback service {index} has unsupported fields"
            )));
        }
        let mut full = Map::new();
        full.insert("name".into(), obj["name"].clone());
        full.insert("guest_port".into(), obj["guest_port"].clone());
        full.insert("host_port".into(), obj["host_port"].clone());
        full.insert(
            "guest_host".into(),
            obj.get("guest_host")
                .cloned()
                .unwrap_or_else(|| json!(CONTROL_PLANE_GUEST_HOST)),
        );
        full.insert(
            "maximum_bytes".into(),
            obj.get("maximum_bytes")
                .cloned()
                .unwrap_or_else(|| json!(2i64 * 1024 * 1024 * 1024)),
        );
        full.insert(
            "maximum_connections".into(),
            obj.get("maximum_connections")
                .cloned()
                .unwrap_or_else(|| json!(16i64)),
        );
        let full_val = Value::Object(full);
        let (name, host, port) = validate_loopback_forward_obj(&full_val)?;
        names.insert(name);
        endpoints.insert((host, port));
        normalized.push(full_val);
    }
    if normalized.len() > MAX_LOOPBACK_SERVICES
        || names.len() != normalized.len()
        || endpoints.len() != normalized.len()
    {
        return Err(OpsError::value_error(
            "loopback services must have unique names/endpoints and at most 8 entries",
        ));
    }
    Ok(normalized)
}

pub fn container_rootfs_path_inner(rootfs: &str, container_path: &str) -> OpsResult<String> {
    let norm = normalize_posix_lexical(container_path);
    let p = Path::new(&norm);
    if !p.is_absolute() || has_parent_dir(p) {
        return Err(OpsError::value_error(format!(
            "container path must be absolute without '..': {container_path}"
        )));
    }
    let rel = norm.trim_start_matches('/');
    let rootfs_norm = normalize_posix_lexical(rootfs);
    let joined = if rel.is_empty() {
        rootfs_norm
    } else if rootfs_norm == "/" {
        format!("/{rel}")
    } else {
        format!("{}/{rel}", rootfs_norm.trim_end_matches('/'))
    };
    Ok(normalize_posix_lexical(&joined))
}

pub fn container_timed_command_inner(command: &str, timeout: f64) -> String {
    let limit = (timeout.ceil() as i64).max(1);
    let rendered = shlex_quote(command);
    format!(
        "if command -v timeout >/dev/null 2>&1; then \
         exec timeout -s TERM -k 5 {limit} /bin/bash -lc {rendered}; \
         else exec /bin/bash -lc {rendered}; fi"
    )
}

pub fn verifier_exec_timeout_inner(
    default_timeout: f64,
    task_timeout: f64,
    multiplier: f64,
) -> f64 {
    let phase_timeout = task_timeout * multiplier;
    let diagnostic_margin = (phase_timeout * 0.01).clamp(2.0, 30.0);
    if task_timeout <= 0.0 {
        return default_timeout;
    }
    (phase_timeout - diagnostic_margin).max(1.0)
}

pub fn op_harbor_env_parse_forwards(payload: &Value) -> OpsResult<Value> {
    let raw = payload.get("value").unwrap_or(&Value::Null);
    Ok(json!({ "forwards": parse_loopback_forwards_inner(raw)? }))
}

pub fn op_harbor_env_verify_sha256(payload: &Value) -> OpsResult<Value> {
    let path_str = req_str(payload, "path")?;
    let label = req_str(payload, "label")?;
    let home = opt_str(payload, "home");
    let check_file = opt_bool(payload, "check_file", false);
    let resolved = if check_file {
        checked_regular_file(path_str, home, label)?
    } else {
        Path::new(path_str).to_path_buf()
    };
    if let Some(expected) = opt_str(payload, "expected") {
        verify_file_sha256(&resolved, expected, label)?;
    }
    Ok(json!({ "path": resolved.to_string_lossy() }))
}

pub fn op_harbor_env_merged_environment(payload: &Value) -> OpsResult<Value> {
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    if let Some(img_env) = payload.get("image_env").and_then(Value::as_array) {
        for item in img_env {
            if let Some(s) = item.as_str() {
                if let Some((k, v)) = s.split_once('=') {
                    if !k.is_empty() {
                        values.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
    }
    if let Some(overlay) = payload.get("overlay").and_then(Value::as_object) {
        for (k, v) in overlay {
            if let Some(s) = v.as_str() {
                values.insert(k.clone(), s.to_string());
            }
        }
    }
    values.entry("PATH".to_string()).or_insert_with(|| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()
    });
    let out: Vec<String> = values
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    Ok(json!({ "env": out }))
}

pub fn op_harbor_env_container_rootfs_path(payload: &Value) -> OpsResult<Value> {
    let rootfs = req_str(payload, "rootfs")?;
    let container_path = req_str(payload, "container_path")?;
    Ok(json!({ "path": container_rootfs_path_inner(rootfs, container_path)? }))
}

pub fn op_harbor_env_timed_command(payload: &Value) -> OpsResult<Value> {
    let command = req_str(payload, "command")?;
    let timeout = opt_f64(payload, "timeout").unwrap_or(1.0);
    Ok(json!({ "command": container_timed_command_inner(command, timeout) }))
}

pub fn op_harbor_env_verifier_timeout(payload: &Value) -> OpsResult<Value> {
    let default_timeout = opt_f64(payload, "default_timeout").unwrap_or(900.0);
    let task_timeout = opt_f64(payload, "task_timeout").unwrap_or(0.0);
    let multiplier = opt_f64(payload, "multiplier").unwrap_or(1.0);
    Ok(json!({
        "timeout": verifier_exec_timeout_inner(default_timeout, task_timeout, multiplier)
    }))
}

pub fn op_harbor_env_guest_network_setup(payload: &Value) -> OpsResult<Value> {
    let restricted = opt_bool(payload, "restricted_network", false);
    let cmd = if restricted {
        format!("ip link set lo up && {GUEST_NIC_SETUP}")
    } else {
        "ip link set lo up".to_string()
    };
    Ok(json!({ "command": cmd }))
}

pub fn op_harbor_env_oci_config(payload: &Value) -> OpsResult<Value> {
    let rootfs = req_str(payload, "rootfs")?;
    let env = payload
        .get("env")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let cwd = req_str(payload, "cwd")?;
    let cpus = opt_i64(payload, "cpus");
    let memory_mb = opt_i64(payload, "memory_mb");
    let private_net = opt_bool(payload, "private_network_namespace", false);

    let mut resources = Map::new();
    resources.insert("pids".into(), json!({ "limit": 2048 }));
    if let Some(c) = cpus.filter(|&v| v != 0) {
        resources.insert(
            "cpu".into(),
            json!({ "period": 100000, "quota": c * 100000 }),
        );
    }
    if let Some(m) = memory_mb.filter(|&v| v != 0) {
        resources.insert("memory".into(), json!({ "limit": m * 1024 * 1024 }));
    }
    let capabilities = json!([
        "CAP_AUDIT_WRITE",
        "CAP_CHOWN",
        "CAP_DAC_OVERRIDE",
        "CAP_FOWNER",
        "CAP_FSETID",
        "CAP_KILL",
        "CAP_MKNOD",
        "CAP_NET_BIND_SERVICE",
        "CAP_SETFCAP",
        "CAP_SETGID",
        "CAP_SETPCAP",
        "CAP_SETUID",
        "CAP_SYS_CHROOT",
    ]);
    let mut namespaces: Vec<Value> = vec![json!({ "type": "pid" })];
    if private_net {
        namespaces.push(json!({ "type": "network" }));
    }
    namespaces.extend([
        json!({ "type": "ipc" }),
        json!({ "type": "uts" }),
        json!({ "type": "mount" }),
        json!({ "type": "cgroup" }),
    ]);

    Ok(json!({
        "ociVersion": "1.2.0",
        "process": {
            "terminal": false,
            "user": { "uid": 0, "gid": 0 },
            "args": ["/bin/sh", "-lc", "exec sleep infinity"],
            "env": env,
            "cwd": cwd,
            "capabilities": {
                "bounding": capabilities,
                "effective": capabilities,
                "inheritable": capabilities,
                "permitted": capabilities,
            },
            "noNewPrivileges": false,
            "oomScoreAdj": 0,
        },
        "root": { "path": rootfs, "readonly": false },
        "hostname": "rootless-task",
        "mounts": [
            {
                "destination": "/etc/hosts",
                "type": "bind",
                "source": "/run/rootless-task/hosts",
                "options": ["bind", "ro", "nosuid", "nodev", "noexec"],
            },
            {
                "destination": "/proc",
                "type": "proc",
                "source": "proc",
                "options": ["nosuid", "noexec", "nodev"],
            },
            {
                "destination": "/dev",
                "type": "tmpfs",
                "source": "tmpfs",
                "options": ["nosuid", "strictatime", "mode=755", "size=65536k"],
            },
            {
                "destination": "/dev/pts",
                "type": "devpts",
                "source": "devpts",
                "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"],
            },
            {
                "destination": "/dev/shm",
                "type": "tmpfs",
                "source": "shm",
                "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"],
            },
            {
                "destination": "/sys",
                "type": "sysfs",
                "source": "sysfs",
                "options": ["nosuid", "noexec", "nodev", "ro"],
            },
            {
                "destination": "/sys/fs/cgroup",
                "type": "cgroup",
                "source": "cgroup",
                "options": ["nosuid", "noexec", "nodev", "relatime", "ro"],
            },
        ],
        "linux": {
            "resources": Value::Object(resources),
            "namespaces": namespaces,
            "maskedPaths": [
                "/proc/acpi",
                "/proc/asound",
                "/proc/kcore",
                "/proc/keys",
                "/proc/latency_stats",
                "/proc/timer_list",
                "/proc/timer_stats",
                "/proc/sched_debug",
                "/sys/firmware",
                "/proc/scsi",
            ],
            "readonlyPaths": [
                "/proc/bus",
                "/proc/fs",
                "/proc/irq",
                "/proc/sys",
                "/proc/sysrq-trigger",
            ],
        },
    }))
}

pub fn op_harbor_env_init_validate(payload: &Value) -> OpsResult<Value> {
    let home = opt_str(payload, "home");
    let base_disk = checked_regular_file(req_str(payload, "base_disk")?, home, "base_disk")?;
    if let Some(sha) = opt_str(payload, "base_disk_sha256") {
        verify_file_sha256(&base_disk, sha, "base_disk")?;
    }
    let has_iso = opt_str(payload, "image_iso").is_some();
    let has_store = opt_str(payload, "image_store").is_some();
    if has_iso == has_store {
        return Err(OpsError::value_error(
            "provide exactly one of image_iso or image_store",
        ));
    }
    let vm_cpus = opt_i64(payload, "vm_cpus").unwrap_or(0);
    if !(1..=256).contains(&vm_cpus) {
        return Err(OpsError::value_error("vm_cpus must be between 1 and 256"));
    }
    if let Some(mem) = opt_i64(payload, "vm_memory_mib") {
        if mem < 512 {
            return Err(OpsError::value_error("vm_memory_mib must be at least 512"));
        }
    }
    let transfer_limit = opt_i64(payload, "transfer_limit_bytes").unwrap_or(0);
    if transfer_limit < 1024 * 1024 {
        return Err(OpsError::value_error(
            "transfer_limit_bytes must be at least 1 MiB",
        ));
    }
    let egress_max = opt_i64(payload, "egress_max_bytes").unwrap_or(0);
    if egress_max < 1024 * 1024 {
        return Err(OpsError::value_error(
            "egress_max_bytes must be at least 1 MiB",
        ));
    }
    let egress_conc = opt_i64(payload, "egress_global_concurrency").unwrap_or(0);
    if !(1..=128).contains(&egress_conc) {
        return Err(OpsError::value_error(
            "egress_global_concurrency must be between 1 and 128",
        ));
    }
    let forwards = parse_loopback_forwards_inner(
        payload
            .get("loopback_service_forwards")
            .unwrap_or(&Value::Null),
    )?;
    let default_exec = opt_f64(payload, "default_exec_timeout_sec").unwrap_or(0.0);
    if !(1.0..=86400.0).contains(&default_exec) {
        return Err(OpsError::value_error(
            "default_exec_timeout_sec must be between 1 and 86400",
        ));
    }
    let mult = opt_f64(payload, "verifier_timeout_multiplier").unwrap_or(0.0);
    if !(1.0..=64.0).contains(&mult) {
        return Err(OpsError::value_error(
            "verifier_timeout_multiplier must be between 1 and 64",
        ));
    }
    if let Some(vts) = opt_i64(payload, "virtual_time_shift") {
        if !(0..=10).contains(&vts) {
            return Err(OpsError::value_error(
                "virtual_time_shift must be between 0 and 10",
            ));
        }
    }
    Ok(json!({
        "base_disk": base_disk.to_string_lossy(),
        "loopback_services": forwards,
    }))
}

pub fn op_harbor_env_validate_definition(payload: &Value) -> OpsResult<Value> {
    if !opt_bool(payload, "is_linux", false) {
        return Err(OpsError::value_error(
            "rootless-qemu currently supports Linux tasks only",
        ));
    }
    let has_docker_image = opt_bool(payload, "has_docker_image", false);
    let has_image_store = opt_bool(payload, "has_image_store", false);
    let has_prepared_cache = opt_bool(payload, "has_prepared_cache_root", false);
    if !has_docker_image {
        if !has_image_store {
            return Err(OpsError::value_error(
                "rootless-qemu requires docker_image, or image_store plus environment/Dockerfile",
            ));
        }
        let env_dir = req_str(payload, "environment_dir")?;
        dockerfile_base_image_inner(Path::new(env_dir))?;
        if !has_prepared_cache {
            return Err(OpsError::value_error(
                "Dockerfile tasks require prepared_cache_root so the build \
                 runs once inside an isolated guest",
            ));
        }
    }
    if opt_bool(payload, "has_extra_compose", false) {
        return Err(OpsError::value_error(
            "rootless-qemu does not support Docker Compose",
        ));
    }
    let net_mode = opt_str(payload, "network_mode").unwrap_or("");
    if !matches!(net_mode, "no-network" | "public") {
        return Err(OpsError::value_error(
            "rootless-qemu supports network_mode='no-network' or its \
             host-protected public HTTP(S) proxy; allowlist is not implemented",
        ));
    }
    if net_mode == "public" && !has_prepared_cache {
        return Err(OpsError::value_error(
            "public rootless-qemu tasks require prepared_cache_root so the \
             task runs with runc and cannot bypass the injected proxy",
        ));
    }
    let mut secret_names: Vec<String> = Vec::new();
    if let Some(names) = payload.get("startup_env_names").and_then(Value::as_array) {
        for n in names.iter().filter_map(Value::as_str) {
            let upper = n.to_ascii_uppercase();
            if SECRET_ENV_MARKERS.iter().any(|m| upper.contains(m)) {
                secret_names.push(n.to_string());
            }
        }
    }
    if !secret_names.is_empty() {
        secret_names.sort();
        return Err(OpsError::value_error(format!(
            "rootless-qemu refuses secret-shaped task environment variables: {}",
            secret_names.join(", ")
        )));
    }
    Ok(json!({ "ok": true }))
}

pub fn op_harbor_env_network_env(payload: &Value) -> OpsResult<Value> {
    let Some(url) = opt_str(payload, "proxy_url") else {
        return Ok(json!({ "env": {} }));
    };
    let is_verifier = opt_bool(payload, "is_verifier", false);
    let mut declared: Vec<String> = payload
        .get("declared_hosts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    declared.sort();
    declared.dedup();
    let mut bypass_parts = vec!["localhost,127.0.0.1,::1".to_string()];
    bypass_parts.extend(declared);
    let bypass = bypass_parts.join(",");

    let mut env = Map::new();
    env.insert("HTTP_PROXY".into(), json!(url));
    env.insert("HTTPS_PROXY".into(), json!(url));
    env.insert("NO_PROXY".into(), json!(bypass));
    env.insert("http_proxy".into(), json!(url));
    env.insert("https_proxy".into(), json!(url));
    env.insert("no_proxy".into(), json!(bypass));
    env.insert("GIT_CONFIG_COUNT".into(), json!("1"));
    env.insert("GIT_CONFIG_KEY_0".into(), json!("http.proxyAuthMethod"));
    env.insert("GIT_CONFIG_VALUE_0".into(), json!("basic"));
    if is_verifier {
        env.insert("UV_CONCURRENT_DOWNLOADS".into(), json!("2"));
        env.insert("UV_HTTP_RETRIES".into(), json!("20"));
        env.insert("UV_HTTP_TIMEOUT".into(), json!("60"));
        env.insert("PIP_RETRIES".into(), json!("20"));
        env.insert("PIP_DEFAULT_TIMEOUT".into(), json!("60"));
    } else {
        env.insert("UV_HTTP_RETRIES".into(), json!("30"));
        env.insert("UV_HTTP_TIMEOUT".into(), json!("120"));
        env.insert("PIP_RETRIES".into(), json!("30"));
        env.insert("PIP_DEFAULT_TIMEOUT".into(), json!("120"));
    }
    Ok(json!({ "env": Value::Object(env) }))
}

pub fn op_harbor_env_start_plan(payload: &Value) -> OpsResult<Value> {
    let kind = req_str(payload, "kind")?;
    match kind {
        "resources" => {
            let vm_mem = opt_i64(payload, "vm_memory_mib");
            let eff_mem = opt_i64(payload, "effective_memory_mb").unwrap_or(2048);
            let memory_mib = vm_mem.unwrap_or_else(|| eff_mem.max(512));
            let vm_cpus = opt_i64(payload, "vm_cpus").unwrap_or(2);
            let eff_cpus = opt_i64(payload, "effective_cpus").unwrap_or(1);
            let cpus = vm_cpus.max(eff_cpus);
            let storage_mb = opt_i64(payload, "effective_storage_mb").unwrap_or(10 * 1024);
            let disk_gib = ((storage_mb + 1023) / 1024).max(2);
            Ok(json!({
                "memory_mib": memory_mib,
                "cpus": cpus,
                "disk_gib": disk_gib,
            }))
        }
        "payload_setup" => Ok(json!({
            "command": "mkdir -p /mnt/task-image && \
                mount -o ro /dev/sr0 /mnt/task-image && \
                archives=$(find /mnt/task-image -maxdepth 1 -type f -name '*.tar' -print | sort) && \
                test -n \"$archives\" && \
                for archive in $archives; do docker load -i \"$archive\"; done"
        })),
        "runc_start" => {
            let guest_config = req_str(payload, "guest_config")?;
            let cmd = format!(
                "mkdir -p /run/rootless-task && \
                 umask 077 && printf '%s\\n' \
                 '127.0.0.1 localhost localhost.localdomain' \
                 '::1 localhost localhost.localdomain' \
                 > /run/rootless-task/hosts && \
                 chmod 0444 /run/rootless-task/hosts && \
                 mv {} /run/rootless-task/config.json && \
                 runc run -d --bundle /run/rootless-task {CONTAINER} \
                 </dev/null >/dev/null 2>/run/rootless-task/start.err",
                shlex_quote(guest_config)
            );
            Ok(json!({ "command": cmd }))
        }
        "docker_start" => {
            let restricted = opt_bool(payload, "restricted_network", false);
            let image_reference = req_str(payload, "image_reference")?;
            let mut argv: Vec<String> = vec![
                "docker".into(),
                "run".into(),
                "-d".into(),
                "--network".into(),
                if restricted { "bridge" } else { "none" }.into(),
                "--name".into(),
                CONTAINER.into(),
                "--pids-limit".into(),
                "2048".into(),
            ];
            if let Some(c) = opt_i64(payload, "cpus").filter(|&v| v != 0) {
                argv.extend(["--cpus".into(), c.to_string()]);
            }
            if let Some(m) = opt_i64(payload, "memory_mb").filter(|&v| v != 0) {
                argv.extend(["--memory".into(), format!("{m}m")]);
            }
            if let Some(env_obj) = payload.get("runtime_env").and_then(Value::as_object) {
                let mut pairs: Vec<(&String, &str)> = env_obj
                    .iter()
                    .filter_map(|(k, v)| Some((k, v.as_str()?)))
                    .collect();
                pairs.sort_by(|a, b| a.0.cmp(b.0));
                for (k, v) in pairs {
                    argv.extend(["--env".into(), format!("{k}={v}")]);
                }
            }
            if let Some(wd) = opt_str(payload, "workdir").filter(|s| !s.is_empty()) {
                argv.extend(["--workdir".into(), wd.into()]);
            }
            argv.extend([image_reference.into(), "sleep".into(), "infinity".into()]);
            Ok(json!({ "command": shlex_join(&argv) }))
        }
        "python_seed" => {
            let rt_q = shlex_quote(req_str(payload, "python_runtime_image")?);
            let cmd = format!(
                "docker create --name verifier-python {rt_q} && \
                 mkdir -p /var/tmp/verifier-python-runtime && \
                 docker cp verifier-python:/usr/local/. /var/tmp/verifier-python-runtime && \
                 docker cp /var/tmp/verifier-python-runtime/. {CONTAINER}:/usr/local && \
                 docker rm verifier-python && \
                 rm -rf /var/tmp/verifier-python-runtime"
            );
            Ok(json!({ "command": cmd }))
        }
        "grant_verifier_dir" => {
            let owner = req_str(payload, "owner")?;
            let backend = req_str(payload, "backend")?;
            let inner = format!(
                "chown -R {} /logs/verifier && chmod 0700 /logs/verifier",
                shlex_quote(owner)
            );
            let argv: Vec<String> = if backend == "runc" {
                vec![
                    "runc".into(),
                    "exec".into(),
                    "--user".into(),
                    "0:0".into(),
                    CONTAINER.into(),
                    "/bin/sh".into(),
                    "-c".into(),
                    inner,
                ]
            } else {
                vec![
                    "docker".into(),
                    "exec".into(),
                    "--user".into(),
                    "0".into(),
                    CONTAINER.into(),
                    "/bin/sh".into(),
                    "-c".into(),
                    inner,
                ]
            };
            Ok(json!({ "command": shlex_join(&argv) }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown harbor env start_plan kind: {kind}"
        ))),
    }
}

pub fn op_harbor_env_runc_user_parse(payload: &Value) -> OpsResult<Value> {
    let stage = req_str(payload, "stage")?;
    match stage {
        "split" => {
            let rendered = req_str(payload, "rendered")?;
            let guest_rootfs = opt_str(payload, "guest_rootfs").unwrap_or("");
            let (user_name, has_sep, group_name) = match rendered.split_once(':') {
                Some((u, g)) => (u, true, g),
                None => (rendered, false, ""),
            };
            if user_name.is_empty() || (has_sep && group_name.is_empty()) {
                return Err(OpsError::value_error(format!(
                    "invalid container user: {}",
                    py_repr_str(rendered)
                )));
            }
            let user_is_dec = user_name.bytes().all(|b| b.is_ascii_digit());
            let passwd_cmd = if user_is_dec {
                None
            } else {
                let passwd = format!("{guest_rootfs}/etc/passwd");
                Some(format!(
                    "awk -F: -v wanted={} '$1 == wanted {{print $3 \":\" $4; found=1; exit}} END {{if (!found) exit 1}}' {}",
                    shlex_quote(user_name),
                    shlex_quote(&passwd)
                ))
            };
            let group_cmd = if has_sep
                && group_name != "root"
                && !group_name.bytes().all(|b| b.is_ascii_digit())
            {
                let gfile = format!("{guest_rootfs}/etc/group");
                Some(format!(
                    "awk -F: -v wanted={} '$1 == wanted {{print $3; found=1; exit}} END {{if (!found) exit 1}}' {}",
                    shlex_quote(group_name),
                    shlex_quote(&gfile)
                ))
            } else {
                None
            };
            Ok(json!({
                "user_name": user_name,
                "has_sep": has_sep,
                "group_name": group_name,
                "user_is_dec": user_is_dec,
                "passwd_cmd": passwd_cmd,
                "group_cmd": group_cmd,
            }))
        }
        "resolve_passwd" => {
            let user_name = req_str(payload, "user_name")?;
            let rc = opt_i64(payload, "returncode").unwrap_or(-1);
            let stdout = opt_str(payload, "stdout").unwrap_or("").trim();
            if rc != 0 {
                return Err(OpsError::value_error(format!(
                    "container user does not exist: {}",
                    py_repr_str(user_name)
                )));
            }
            let Some((uid, gid)) = stdout.split_once(':') else {
                return Err(OpsError::runtime_error(
                    "container passwd entry has invalid numeric IDs",
                ));
            };
            if uid.is_empty()
                || gid.is_empty()
                || !uid.bytes().all(|b| b.is_ascii_digit())
                || !gid.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(OpsError::runtime_error(
                    "container passwd entry has invalid numeric IDs",
                ));
            }
            Ok(json!({ "uid": uid, "primary_gid": gid }))
        }
        "resolve_group" => {
            let group_name = req_str(payload, "group_name")?;
            let rc = opt_i64(payload, "returncode").unwrap_or(-1);
            let gid = opt_str(payload, "stdout").unwrap_or("").trim();
            if rc != 0 || gid.is_empty() || !gid.bytes().all(|b| b.is_ascii_digit()) {
                return Err(OpsError::value_error(format!(
                    "container group does not exist: {}",
                    py_repr_str(group_name)
                )));
            }
            Ok(json!({ "gid": gid }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown runc user parse stage: {stage}"
        ))),
    }
}

pub fn op_harbor_env_exec_plan(payload: &Value) -> OpsResult<Value> {
    let command = req_str(payload, "command")?;
    let backend = req_str(payload, "backend")?;
    let is_verifier = opt_bool(payload, "is_verifier", false);
    let default_timeout = opt_f64(payload, "default_exec_timeout_sec").unwrap_or(900.0);
    let explicit_timeout = opt_f64(payload, "timeout_sec");
    let task_verifier_timeout = opt_f64(payload, "task_verifier_timeout_sec");
    let verifier_mult = opt_f64(payload, "verifier_timeout_multiplier").unwrap_or(1.0);
    let has_vts = opt_bool(payload, "has_virtual_time_shift", false);

    let mut timeout = explicit_timeout.unwrap_or(default_timeout);
    if explicit_timeout.is_none() && is_verifier {
        if let Some(tvt) = task_verifier_timeout {
            timeout = verifier_exec_timeout_inner(timeout, tvt, verifier_mult);
        }
    }
    let omit_guest_timeout = has_vts && is_verifier;
    let container_command = if omit_guest_timeout {
        command.to_string()
    } else {
        container_timed_command_inner(command, timeout)
    };

    let mut env_pairs: Vec<(String, String)> = payload
        .get("command_env")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    env_pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut argv: Vec<String> = if backend == "runc" {
        let mut a = vec!["runc".into(), "exec".into()];
        if let Some(u) = opt_str(payload, "runc_user") {
            a.extend(["--user".into(), u.into()]);
        }
        if let Some(cwd) = opt_str(payload, "cwd") {
            a.extend(["--cwd".into(), cwd.into()]);
        }
        for (k, v) in &env_pairs {
            a.extend(["--env".into(), format!("{k}={v}")]);
        }
        a.extend([
            CONTAINER.into(),
            "/bin/bash".into(),
            "-lc".into(),
            container_command,
        ]);
        a
    } else {
        let mut a = vec!["docker".into(), "exec".into()];
        if let Some(u) = opt_str(payload, "docker_user") {
            a.extend(["--user".into(), u.into()]);
        }
        if let Some(cwd) = opt_str(payload, "cwd") {
            a.extend(["--workdir".into(), cwd.into()]);
        }
        for (k, v) in &env_pairs {
            a.extend(["--env".into(), format!("{k}={v}")]);
        }
        a.extend([
            CONTAINER.into(),
            "/bin/sh".into(),
            "-lc".into(),
            container_command,
        ]);
        a
    };

    if !omit_guest_timeout {
        let outer_limit = ((timeout.ceil() as i64) + 10).max(1);
        let mut wrapped = vec![
            "timeout".into(),
            "-s".into(),
            "TERM".into(),
            "-k".into(),
            "5".into(),
            outer_limit.to_string(),
        ];
        wrapped.append(&mut argv);
        argv = wrapped;
    }

    Ok(json!({
        "outer_command": shlex_join(&argv),
        "timeout": timeout,
        "outer_timeout": timeout + 20.0,
    }))
}

pub fn op_harbor_env_transfer_cmd(payload: &Value) -> OpsResult<Value> {
    let op_kind = req_str(payload, "op")?;
    let backend = req_str(payload, "backend")?;
    match op_kind {
        "upload_file" => {
            let transfer = req_str(payload, "transfer")?;
            let target_path = req_str(payload, "target_path")?;
            let cmd = if backend == "runc" {
                let rootfs = req_str(payload, "guest_rootfs")?;
                let mode = opt_i64(payload, "mode").unwrap_or(0o644);
                let guest_target = container_rootfs_path_inner(rootfs, target_path)?;
                let guest_parent = Path::new(&guest_target)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".to_string());
                format!(
                    "mkdir -p {} && cp {} {} && chmod {:o} {}",
                    shlex_quote(&guest_parent),
                    shlex_quote(transfer),
                    shlex_quote(&guest_target),
                    mode,
                    shlex_quote(&guest_target)
                )
            } else {
                let parent = Path::new(target_path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".to_string());
                format!(
                    "docker exec {CONTAINER} mkdir -p {} && docker cp {} {CONTAINER}:{}",
                    shlex_quote(&parent),
                    shlex_quote(transfer),
                    shlex_quote(target_path)
                )
            };
            Ok(json!({
                "command": cmd,
                "cleanup": format!("rm -f {}", shlex_quote(transfer)),
            }))
        }
        "upload_dir" => {
            let guest_tar = req_str(payload, "guest_tar")?;
            let guest_dir = req_str(payload, "guest_dir")?;
            let target_dir = req_str(payload, "target_dir")?;
            let cmd = if backend == "runc" {
                let rootfs = req_str(payload, "guest_rootfs")?;
                let guest_target = container_rootfs_path_inner(rootfs, target_dir)?;
                format!(
                    "mkdir -p {} && tar -xzf {} -C {}",
                    shlex_quote(&guest_target),
                    shlex_quote(guest_tar),
                    shlex_quote(&guest_target)
                )
            } else {
                format!(
                    "mkdir -p {} && tar -xzf {} -C {} && docker exec {CONTAINER} mkdir -p {} && docker cp {}/. {CONTAINER}:{}",
                    shlex_quote(guest_dir),
                    shlex_quote(guest_tar),
                    shlex_quote(guest_dir),
                    shlex_quote(target_dir),
                    shlex_quote(guest_dir),
                    shlex_quote(target_dir)
                )
            };
            Ok(json!({
                "command": cmd,
                "cleanup": format!("rm -rf {} {}", shlex_quote(guest_tar), shlex_quote(guest_dir)),
            }))
        }
        "download_file" => {
            let source_path = req_str(payload, "source_path")?;
            let transfer = req_str(payload, "transfer")?;
            if backend == "runc" {
                let rootfs = req_str(payload, "guest_rootfs")?;
                let guest_source = container_rootfs_path_inner(rootfs, source_path)?;
                Ok(json!({
                    "transfer": guest_source,
                    "copy_cmd": Value::Null,
                    "cleanup": Value::Null,
                }))
            } else {
                Ok(json!({
                    "transfer": transfer,
                    "copy_cmd": format!("docker cp {CONTAINER}:{} {}", shlex_quote(source_path), shlex_quote(transfer)),
                    "cleanup": format!("rm -f {}", shlex_quote(transfer)),
                }))
            }
        }
        "download_dir" => {
            let source_dir = req_str(payload, "source_dir")?;
            let guest_dir = req_str(payload, "guest_dir")?;
            let guest_tar = req_str(payload, "guest_tar")?;
            let cmd = if backend == "runc" {
                let rootfs = req_str(payload, "guest_rootfs")?;
                let guest_source = container_rootfs_path_inner(rootfs, source_dir)?;
                format!(
                    "test -d {} && tar -czf {} -C {} .",
                    shlex_quote(&guest_source),
                    shlex_quote(guest_tar),
                    shlex_quote(&guest_source)
                )
            } else {
                format!(
                    "mkdir -p {} && docker cp {CONTAINER}:{}/. {} && tar -czf {} -C {} .",
                    shlex_quote(guest_dir),
                    shlex_quote(source_dir),
                    shlex_quote(guest_dir),
                    shlex_quote(guest_tar),
                    shlex_quote(guest_dir)
                )
            };
            Ok(json!({
                "command": cmd,
                "cleanup": format!("rm -rf {} {}", shlex_quote(guest_tar), shlex_quote(guest_dir)),
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown transfer op: {op_kind}"
        ))),
    }
}
