//! Exercise the CLI, Bash bootstrap, and underlying rootless validators without a host QEMU install.

#![cfg(target_os = "linux")]

use serde_json::json;
use std::env;
use std::path::Path;
use std::process::Command;
use tofu_runtime_ops::rootless_vm::host_paths::{validate_host_path_inner, HostPathContext};
use tofu_runtime_ops::rootless_vm::qemu::op_qemu_resolve_executable;

const CLI: &str = env!("CARGO_BIN_EXE_tofu-runtime-ops-cli");

fn checkout() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

fn running_as_host_root() -> bool {
    rustix::process::getuid().is_root() || rustix::process::geteuid().is_root()
}

#[test]
fn bootstrap_refuses_a_parent_component_before_creating_the_prefix() {
    let prefix = env::temp_dir().join(format!("tofu-bootstrap-refused-{}", std::process::id()));
    assert!(!prefix.exists());
    let alias = prefix.join("missing").join("..");
    let mut path = vec![Path::new(CLI).parent().unwrap().to_path_buf()];
    path.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let output = Command::new("bash")
        .arg(checkout().join("scripts/bootstrap_rootless_qemu.sh"))
        .arg("--prefix")
        .arg(&alias)
        .env("PATH", env::join_paths(path).unwrap())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    if running_as_host_root() {
        assert!(
            error.contains("Host root execution is forbidden"),
            "root execution must be explicitly refused: {error}"
        );
    } else {
        assert!(
            error.contains("Bootstrap prefix must not contain '..'"),
            "non-root bootstrap must refuse '..' traversal: {error}"
        );
    }
    assert!(!prefix.exists());
}

#[test]
fn doctor_refuses_an_explicit_missing_executable_without_a_success_receipt() {
    let output = Command::new(CLI)
        .args(["rootless-vm", "doctor", "--checkout"])
        .arg(checkout())
        .args(["--qemu", "/.tofu-fixture-missing-qemu", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    if running_as_host_root() {
        assert!(
            error.contains("Host root execution is forbidden"),
            "root execution must be explicitly refused: {error}"
        );
    } else {
        assert!(
            error.contains("executable not found"),
            "non-root doctor must refuse missing executable: {error}"
        );
    }
}

#[test]
fn validators_deterministically_reject_parent_traversal_and_missing_qemu_regardless_of_euid() {
    let ctx = HostPathContext {
        checkout_root: checkout().to_path_buf(),
        euid: 1000,
        home: "/home/unprivileged".into(),
        allow_private_local_roots: "1".into(),
        local_scratch: String::new(),
        tmpdir_set: false,
        tmpdir: String::new(),
        eval_root_set: false,
        eval_root: String::new(),
    };
    let traversal_err = validate_host_path_inner("/home/unprivileged/prefix/../escape", &ctx)
        .expect_err("path with '..' must fail host path validation");
    assert_eq!(traversal_err.error_type, "ValueError");
    assert!(
        traversal_err
            .message
            .contains("host path must be absolute without '..'"),
        "unexpected error: {traversal_err}"
    );

    let missing_err = op_qemu_resolve_executable(&json!({
        "candidate": "/.tofu-fixture-missing-qemu",
        "env_name": "ROOTLESS_VM_QEMU",
    }))
    .expect_err("missing executable must fail QEMU resolution");
    assert_eq!(missing_err.error_type, "QemuUnavailableError");
    assert_eq!(
        missing_err.message,
        "executable not found; pass it explicitly or set ROOTLESS_VM_QEMU"
    );
}
