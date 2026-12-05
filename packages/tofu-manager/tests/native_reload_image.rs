#![cfg(target_os = "linux")]

use std::{fs::File, os::fd::AsRawFd, process::Command};

#[test]
fn runs_the_manager_generation_from_its_pinned_descriptor() {
    let image = File::open(env!("CARGO_BIN_EXE_tofu-manager")).unwrap();
    let executable = format!("/proc/self/fd/{}", image.as_raw_fd());
    let output = Command::new(executable)
        .arg("source-fingerprint")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        tofu_manager::fingerprint::installed_source_fingerprint(),
    );
}
