//! Exercise the CLI and Bash bootstrap boundary without a host QEMU install.

#![cfg(target_os = "linux")]

use std::env;
use std::path::Path;
use std::process::Command;

const CLI: &str = env!("CARGO_BIN_EXE_tofu-runtime-ops-cli");

fn checkout() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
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
        .arg(alias)
        .env("PATH", env::join_paths(path).unwrap())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("Bootstrap prefix must not contain '..'")
            || error.contains("Host root execution is forbidden"),
        "{error}"
    );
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
    assert!(
        error.contains("executable not found")
            || error.contains("Host root execution is forbidden"),
        "{error}"
    );
}
