//! Comprehensive unit tests for pure-Rust `rootless_vm` operations (Waves A-D).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};

use crate::rpc::RpcState;

use super::{dispatch, OP_NAMES};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("tofu-rvm-test-{pid}-{seq}-{tag}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 700");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn call(op: &str, payload: Value) -> crate::error::OpsResult<Value> {
    let mut state = RpcState;
    dispatch(&mut state, op, &payload)
}

fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self")
        .or_else(|_| fs::metadata("."))
        .map(|m| m.uid())
        .unwrap_or(1000)
}

#[test]
fn op_names_are_unique_and_prefixed() {
    let mut seen = HashSet::new();
    for &op in OP_NAMES {
        assert!(op.starts_with("rootless_vm_"), "bad op prefix: {op}");
        assert!(seen.insert(op), "duplicate op name: {op}");
    }
    assert!(OP_NAMES.len() >= 100);
    let err = call("rootless_vm_nonexistent_op", json!({})).unwrap_err();
    assert_eq!(err.error_type, "ValueError");
}

#[test]
fn wave_a_dockerfile_integrity_and_profiles() {
    let td = TempDir::new("wave-a-leaf");
    fs::write(
        td.path().join("Dockerfile"),
        "# comment\nFROM \\\n  python:3.12-slim\nRUN echo hi\n",
    )
    .unwrap();
    let res = call(
        "rootless_vm_dockerfile_base_image",
        json!({ "environment_dir": td.path().to_string_lossy() }),
    )
    .unwrap();
    assert_eq!(res["base_image"], "python:3.12-slim");

    // Multi-stage must fail
    fs::write(
        td.path().join("Dockerfile"),
        "FROM alpine:3.20 AS build\nFROM scratch\n",
    )
    .unwrap();
    assert!(call(
        "rootless_vm_dockerfile_base_image",
        json!({ "environment_dir": td.path().to_string_lossy() }),
    )
    .is_err());

    // Integrity snapshot records files and symlinks without following symlinks
    let tree = td.path().join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("a.txt"), b"hello").unwrap();
    symlink(tree.join("a.txt"), tree.join("link.txt")).unwrap();
    let snap = call(
        "rootless_vm_snapshot_tree",
        json!({ "root": tree.to_string_lossy() }),
    )
    .unwrap();
    let entries = snap["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0][1], "file");
    assert_eq!(entries[1][1], "symlink");

    // Harness profiles
    let ids = call("rootless_vm_harness_profile_ids", json!({})).unwrap();
    assert_eq!(ids.as_array().unwrap().len(), 8);
    let prof = call(
        "rootless_vm_harness_profile",
        json!({ "profile_id": "tofu" }),
    )
    .unwrap();
    assert_eq!(prof["profile_id"], "tofu");
    let by_agent = call(
        "rootless_vm_profile_for_agent",
        json!({ "agent": "tofu-host" }),
    )
    .unwrap();
    assert_eq!(by_agent["profile_id"], "tofu");
}

#[test]
fn wave_a_host_paths_image_store_and_harbor_runner() {
    let td = TempDir::new("wave-a-paths");
    let checkout = td.path().join("repo");
    fs::create_dir(&checkout).unwrap();
    let uid = current_uid();
    // Shared /tmp must be refused when local scratch opt-in is not set
    let tmp_err = call(
        "rootless_vm_validate_host_path",
        json!({
            "checkout_root": checkout.to_string_lossy(),
            "euid": uid,
            "home": td.path().to_string_lossy(),
            "allow_private_local_roots": "",
            "path": "/tmp/tofu-forbidden-work",
            "cwd": td.path().to_string_lossy(),
        }),
    )
    .unwrap_err();
    assert_eq!(tmp_err.error_type, "ValueError");

    // Opted-in local scratch path is allowed even when checkout is on /mnt/<vol>
    let validated = call(
        "rootless_vm_validate_host_path",
        json!({
            "checkout_root": "/mnt/fake-volume/repo",
            "euid": uid,
            "home": "/mnt/fake-home",
            "allow_private_local_roots": "1",
            "local_scratch": "/var/lib/tofu-scratch",
            "path": "/var/lib/tofu-scratch/work",
            "cwd": "/mnt/fake-volume/repo",
        }),
    )
    .unwrap();
    assert_eq!(validated, json!("/var/lib/tofu-scratch/work"));

    // Image store resolution
    let store = td.path().join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let iso = store.join("img.iso");
    fs::write(&iso, b"iso-bytes").unwrap();
    let sha = call(
        "rootless_vm_sha256_file",
        json!({ "path": iso.to_string_lossy() }),
    )
    .unwrap()["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(
        store.join("index.json"),
        serde_json::to_string(&json!({
            "schema": 1,
            "images": {
                "alpine:3.20": {
                    "iso": "img.iso",
                    "sha256": sha,
                    "loaded_image_reference": format!("sha256:{sha}"),
                    "verifier_timeout_sec": 420
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let entry = call(
        "rootless_vm_resolve_image_store_entry",
        json!({
            "store_value": store.to_string_lossy(),
            "image_reference": "alpine:3.20",
            "home": td.path().to_string_lossy(),
        }),
    )
    .unwrap();
    assert_eq!(entry["sha256"], sha);
    assert_eq!(entry["metadata"]["verifier_timeout_sec"], 420);

    // Harbor runner formal-launcher refusal (ValueError) & guest-credentials gate (PermissionError)
    let formal_err = call(
        "rootless_vm_harbor_argv",
        json!({
            "checkout_root": checkout.to_string_lossy(),
            "euid": uid,
            "home": td.path().to_string_lossy(),
            "harness": "codex-kimi",
            "allow_guest_credentials": false,
            "oracle": false,
        }),
    )
    .unwrap_err();
    assert_eq!(formal_err.error_type, "ValueError");

    let cred_err = call(
        "rootless_vm_harbor_argv",
        json!({
            "checkout_root": checkout.to_string_lossy(),
            "euid": uid,
            "home": td.path().to_string_lossy(),
            "harness": "claude-code",
            "allow_guest_credentials": false,
            "oracle": false,
        }),
    )
    .unwrap_err();
    assert_eq!(cred_err.error_type, "PermissionError");
}

#[test]
fn wave_a_trajectory_redaction_and_atif() {
    let rootless_tok = format!("rootless:{}", "a".repeat(32));
    let secret_text = format!(
        "https://alice:topsecretpass@example.com Proxy-Authorization: Basic Zm9vOmJhcg== \
         Authorization: Bearer supersecret123456 sk-abcdefghijklmno {rootless_tok} \
         API_KEY=mysecretval123 PASSWORD=password123456"
    );
    let redacted = call(
        "rootless_vm_trajectory_redact_text",
        json!({ "value": secret_text, "answer_mode": false }),
    )
    .unwrap();
    let s = redacted.as_str().unwrap();
    assert!(!s.contains("topsecretpass"));
    assert!(!s.contains("Zm9vOmJhcg=="));
    assert!(!s.contains("supersecret123456"));
    assert!(!s.contains("sk-abcdefghijklmno"));
    assert!(!s.contains(&rootless_tok));
    assert!(!s.contains("mysecretval123"));
    assert!(!s.contains("password123456"));

    // Answer mode keeps PASSWORD=... allowlisted while still redacting Bearer and sk-...
    let ans = call(
        "rootless_vm_trajectory_redact_text",
        json!({
            "value": "PASSWORD=task_answer_42 sk-abcdefghijklmno Authorization: Bearer supersecret123456",
            "answer_mode": true,
        }),
    )
    .unwrap();
    let ans_s = ans.as_str().unwrap();
    assert!(ans_s.contains("PASSWORD=task_answer_42"));
    assert!(!ans_s.contains("sk-abcdefghijklmno"));
    assert!(!ans_s.contains("supersecret123456"));

    // Project host audit -> ATIF and write collected trajectory atomically
    let td = TempDir::new("wave-a-traj");
    let atif = call(
        "rootless_vm_trajectory_host_audit_to_atif",
        json!({
            "transcript": [
                {
                    "round": 0,
                    "assistant": { "role": "assistant", "content": "Done" },
                    "usage": { "prompt_tokens": 100, "completion_tokens": 25 }
                }
            ],
            "instruction": "Solve task",
            "system_prompt": "Be concise",
            "agent_name": "tofu-host",
            "agent_version": "0.8.4",
            "model_name": "deepseek-v4",
            "tool_definitions": [],
            "session_id": "sess-1",
            "credential_boundary": "host-only",
            "harness_profile": "tofu",
        }),
    )
    .unwrap();
    assert_eq!(atif["schema_version"], "ATIF-v1.7");
    call(
        "rootless_vm_trajectory_validate",
        json!({ "payload": atif }),
    )
    .unwrap();
    let out_path = td.path().join("trajectory.json");
    call(
        "rootless_vm_trajectory_write_collected",
        json!({ "path": out_path.to_string_lossy(), "payload": atif }),
    )
    .unwrap();
    let mode = fs::metadata(&out_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn wave_b_qemu_guest_agent_project_base_cache_session() {
    // QEMU parsers
    let ver = call(
        "rootless_vm_qemu_parse_version",
        json!({ "returncode": 0, "stdout": "QEMU emulator version 9.1.2 (Debian)\n", "stderr": "" }),
    )
    .unwrap();
    assert_eq!(ver["version"], json!([9, 1, 2]));
    let accels = call(
        "rootless_vm_qemu_parse_accelerators",
        json!({ "returncode": 0, "stdout": "Accelerators supported in QEMU binary:\ntcg\nkvm\n", "stderr": "" }),
    )
    .unwrap();
    assert_eq!(accels["accelerators"], json!(["tcg", "kvm"]));
    let no_tcg = call(
        "rootless_vm_qemu_parse_accelerators",
        json!({ "returncode": 0, "stdout": "Accelerators supported:\nkvm\n", "stderr": "" }),
    );
    assert_eq!(no_tcg.unwrap_err().error_type, "QemuUnavailableError");

    // Guest agent exec status decode (signal -> 128 + sig)
    let status = call(
        "rootless_vm_qga_decode_exec_status",
        json!({
            "status": {
                "exited": true,
                "signal": 9,
                "out-data": B64.encode(b"stdout-hi"),
                "err-data": B64.encode(b"stderr-hi"),
            }
        }),
    )
    .unwrap();
    assert_eq!(status["exited"], true);
    assert_eq!(status["return_code"], 137);
    assert_eq!(
        B64.decode(status["stdout_b64"].as_str().unwrap()).unwrap(),
        b"stdout-hi"
    );

    // Project guest path validation
    let parts = call(
        "rootless_vm_project_guest_path",
        json!({ "value": "/usr/bin/python3" }),
    )
    .unwrap();
    assert_eq!(parts["parts"], json!(["usr", "bin", "python3"]));
    assert!(call(
        "rootless_vm_project_guest_path",
        json!({ "value": "/a/../b" })
    )
    .is_err());

    // Image cache schema 4 vs 6 digest
    let id4 = call(
        "rootless_vm_cache_recipe_identity",
        json!({
            "schema": 4,
            "base_disk_sha256": "a".repeat(64),
            "payload_iso_sha256": "b".repeat(64),
            "task_image": "alpine:3.20",
            "python_runtime_image": null,
            "build_context_sha256": null,
            "runtime_backend": "runc",
        }),
    )
    .unwrap();
    let id6 = call(
        "rootless_vm_cache_recipe_identity",
        json!({
            "schema": 6,
            "base_disk_sha256": "a".repeat(64),
            "payload_iso_sha256": "b".repeat(64),
            "task_image": "alpine:3.20",
            "python_runtime_image": null,
            "build_context_sha256": "c".repeat(64),
            "runtime_backend": "runc",
        }),
    )
    .unwrap();
    assert_ne!(id4["digest"], id6["digest"]);
    assert!(id4["to_dict"].get("build_context_sha256").is_none());
    assert!(id6["to_dict"].get("build_context_sha256").is_some());

    // Session overlay no-shrink (keeps 20 GiB base size when 10 GiB requested) + command builder
    let no_shrink = call(
        "rootless_vm_session_plan_overlay",
        json!({
            "qemu_img": "/usr/bin/qemu-img",
            "stdout": r#"{"format":"qcow2","virtual-size":21474836480}"#,
            "confined": false,
            "base_disk_resolved": "/tmp/base.qcow2",
            "overlay_path": "/tmp/root.qcow2",
            "overlay_name": "root.qcow2",
            "disk_virtual_size_gib": 10,
        }),
    )
    .unwrap();
    assert_eq!(no_shrink["overlay_virtual_size_bytes"], 21474836480_i64);
    assert!(!no_shrink["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "10G"));

    let cmd = call(
        "rootless_vm_session_command",
        json!({
            "prlimit_which": "/usr/bin/prlimit",
            "launcher": "/opt/qemu_launcher.py",
            "parent_death_wrapper": "/opt/pdeath_exec.py",
            "egress_bridge_py": "/opt/egress_bridge.py",
            "egress_bridge": null,
            "python_executable": "/usr/bin/python3",
            "qemu": "/usr/bin/qemu-system-x86_64",
            "unshare": null,
            "jail_root": null,
            "memory_mib": 1024,
            "cpus": 2,
            "confined": false,
            "paused": true,
            "supports_sandbox": true,
            "virtual_time_shift": null,
            "overlay_virtual_size_bytes": null,
            "disk_virtual_size_gib": null,
            "serial_guest_path": "/tmp/serial.log",
            "qga_guest_path": "/tmp/qga.sock",
            "qmp_guest_path": "/tmp/qmp.sock",
            "bios_guest_path": null,
            "forwards": [],
            "overlay_guest_path": null,
            "kernel_guest_path": null,
            "initrd_guest_path": null,
            "has_kernel": false,
            "kernel_append": "console=ttyS0",
            "read_only_guest_paths": [],
        }),
    )
    .unwrap();
    let argv: Vec<String> = cmd["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(argv.contains(&"-S".to_string()));
    assert!(!argv.iter().any(|a| a.contains("netdev")));
}

#[test]
fn wave_c_harbor_env_agents_and_minimal_tools() {
    // Harbor environment OCI 1.2.0 config & verifier timeout
    let oci = call(
        "rootless_vm_harbor_env_oci_config",
        json!({
            "rootfs": "/opt/rootless-prepared/abc/rootfs",
            "env": ["PATH=/usr/bin:/bin"],
            "cwd": "/app",
            "cpus": 2,
            "memory_mb": 2048,
            "private_network_namespace": true,
        }),
    )
    .unwrap();
    assert_eq!(oci["ociVersion"], "1.2.0");
    assert_eq!(oci["process"]["cwd"], "/app");

    let net_verifier = call(
        "rootless_vm_harbor_env_network_env",
        json!({
            "proxy_url": "http://rootless:tok@10.0.2.100:3128",
            "declared_hosts": ["10.0.2.101"],
            "is_verifier": true,
        }),
    )
    .unwrap();
    assert_eq!(net_verifier["env"]["UV_CONCURRENT_DOWNLOADS"], "2");
    assert_eq!(net_verifier["env"]["UV_HTTP_TIMEOUT"], "60");
    assert!(net_verifier["env"]["NO_PROXY"]
        .as_str()
        .unwrap()
        .contains("10.0.2.101"));

    // DeepSeek minimal tools: bash reset preserves exact kill commands & editor str_replace
    let reset = call(
        "rootless_vm_minimal_bash_cmd",
        json!({ "action": "reset_cmd", "root": "/tmp/bash-test" }),
    )
    .unwrap();
    let reset_cmd = reset["command"].as_str().unwrap();
    assert!(reset_cmd.contains("kill -TERM -- \"-$pid\""));
    assert!(reset_cmd.contains("kill -KILL -- \"-$pid\""));

    let edited = call(
        "rootless_vm_minimal_editor_op",
        json!({
            "action": "str_replace",
            "path": "/app/foo.py",
            "before": "x = 1\ny = 2\n",
            "old_str": "y = 2",
            "new_str": "y = 42",
        }),
    )
    .unwrap();
    assert_eq!(edited["after"], "x = 1\ny = 42\n");

    // Tofu runtime agent v2 model routing
    let routing = call(
        "rootless_vm_runtime_agent_model_routing",
        json!({
            "spec": {
                "creator_id": "moonshot",
                "creator_name": "Moonshot AI",
                "model_id": "kimi-k3",
                "display_name": "Kimi K3",
                "wire_model_id": "kimi-k3",
                "context_window": 262144,
            },
            "official_context": 262144,
            "base_url": "http://127.0.0.1:9999/v1",
            "thinking_format": "kimi",
        }),
    )
    .unwrap();
    assert_eq!(
        routing["document"]["contract_version"],
        "tofu.model-routing/v2"
    );

    // DeepSeek output budget calculation
    let budget = call(
        "rootless_vm_deepseek_output_budget",
        json!({
            "estimated_input_tokens": 10000,
            "observed_input_ratio": 1.2,
            "context_window_tokens": 393216,
            "max_output_tokens": 256000,
        }),
    )
    .unwrap();
    assert!(budget["budget"].as_i64().unwrap() > 0);
    assert!(budget["budget"].as_i64().unwrap() <= 256000);

    // Tofu host agent no_tool_step + final_metadata
    let step = call(
        "rootless_vm_tofu_agent_turn_step",
        json!({
            "phase": "no_tool_step",
            "round_index": 1,
            "finish_reason": "stop",
            "ran_command": true,
            "completed_summary": "All checks passed",
        }),
    )
    .unwrap();
    assert_eq!(step["outcome"], "break");
    assert_eq!(step["exit_reason"], "completed");
}

#[test]
fn wave_d_egress_proxy_loopback_and_cli_format() {
    // Global IP validation (IPv4 + IPv6)
    for pub_ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
        assert_eq!(
            call(
                "rootless_vm_egress_is_global_address",
                json!({ "value": pub_ip })
            )
            .unwrap(),
            Value::Bool(true),
            "expected global: {pub_ip}"
        );
    }
    for priv_ip in [
        "127.0.0.1",
        "10.0.0.1",
        "100.64.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "192.168.1.1",
        "224.0.0.1",
        "::1",
        "fe80::1",
        "fc00::1",
        "::ffff:8.8.8.8",
        "2001:db8::1",
    ] {
        assert_eq!(
            call(
                "rootless_vm_egress_is_global_address",
                json!({ "value": priv_ip })
            )
            .unwrap(),
            Value::Bool(false),
            "expected non-global: {priv_ip}"
        );
    }

    // Hostname validation
    assert_eq!(
        call(
            "rootless_vm_egress_validated_hostname",
            json!({ "host": "PyPI.org." })
        )
        .unwrap(),
        json!("pypi.org")
    );
    for bad in ["localhost", "svc.local", "internal", "::1"] {
        let err = call(
            "rootless_vm_egress_validated_hostname",
            json!({ "host": bad }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "PermissionError");
    }

    // DoH parsing rejects mixed private+public answers (DNS rebinding guard)
    let rebind_err = call(
        "rootless_vm_egress_parse_doh",
        json!({
            "responses": [{
                "Status": 0,
                "Answer": [
                    { "type": 1, "data": "8.8.8.8" },
                    { "type": 1, "data": "10.0.0.1" },
                ]
            }]
        }),
    )
    .unwrap_err();
    assert_eq!(rebind_err.error_type, "PermissionError");

    // Client request parsing: auth failure (407), CONNECT 443 ok, CONNECT 25 PermissionError, HTTP 80 rewrite
    let tok = "a".repeat(48);
    let auth_hdr = format!("Basic {}", B64.encode(format!("rootless:{tok}")));
    let unauth = call(
        "rootless_vm_egress_parse_client_request",
        json!({
            "head_b64": B64.encode(b"CONNECT pypi.org:443 HTTP/1.1\r\nHost: pypi.org:443"),
            "token": tok,
        }),
    )
    .unwrap();
    assert_eq!(unauth["auth_ok"], false);
    assert!(B64
        .decode(unauth["reply_b64"].as_str().unwrap())
        .unwrap()
        .starts_with(b"HTTP/1.1 407"));

    let ok_conn = call(
        "rootless_vm_egress_parse_client_request",
        json!({
            "head_b64": B64.encode(format!("CONNECT pypi.org:443 HTTP/1.1\r\nProxy-Authorization: {auth_hdr}")),
            "token": tok,
        }),
    )
    .unwrap();
    assert_eq!(ok_conn["auth_ok"], true);
    assert_eq!(ok_conn["mode"], "connect");
    assert_eq!(ok_conn["port"], 443);

    let bad_port = call(
        "rootless_vm_egress_parse_client_request",
        json!({
            "head_b64": B64.encode(format!("CONNECT 8.8.8.8:25 HTTP/1.1\r\nProxy-Authorization: {auth_hdr}")),
            "token": tok,
        }),
    )
    .unwrap_err();
    assert_eq!(bad_port.error_type, "PermissionError");

    let http_req = call(
        "rootless_vm_egress_parse_client_request",
        json!({
            "head_b64": B64.encode(format!(
                "GET http://archive.ubuntu.com/ubuntu/Release?a=1 HTTP/1.1\r\nHost: archive.ubuntu.com\r\nProxy-Authorization: {auth_hdr}\r\nConnection: keep-alive"
            )),
            "token": tok,
        }),
    )
    .unwrap();
    assert_eq!(http_req["mode"], "http");
    let fwd = String::from_utf8(
        B64.decode(http_req["forwarded_head_b64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(fwd.starts_with("GET /ubuntu/Release?a=1 HTTP/1.1\r\n"));
    assert!(!fwd.contains("Proxy-Authorization"));
    assert!(fwd.ends_with("\r\nConnection: close\r\n\r\n"));

    // Loopback init plan & CLI format
    let td = TempDir::new("wave-d-lb");
    let lb = call(
        "rootless_vm_loopback_init_plan",
        json!({
            "socket_path": td.path().join("ctrl.sock").to_string_lossy(),
            "host_port": 8080,
            "maximum_bytes": 2 * 1024 * 1024,
            "maximum_connections": 4,
            "uid": current_uid(),
            "home": td.path().to_string_lossy(),
        }),
    )
    .unwrap();
    assert!(lb["socket_path"].as_str().unwrap().ends_with("/ctrl.sock"));

    let dry = call(
        "rootless_vm_cli_format_output",
        json!({ "kind": "dry_run", "argv": ["harbor", "run", "--model", "kimi k3"] }),
    )
    .unwrap();
    assert_eq!(dry["line"], "harbor run --model 'kimi k3'");
    assert_eq!(dry["exit_code"], 0);
}
