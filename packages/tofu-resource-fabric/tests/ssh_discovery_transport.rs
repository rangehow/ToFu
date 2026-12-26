#![cfg(unix)]
//! Offline pinned-SSH discovery spec: a PATH-local `ssh` shim returns the
//! all-empty recognized headers the real script can emit, and discovery must
//! fail closed instead of producing a fresh manifest. No network or host is used.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use tofu_resource_fabric::access::SshAccess;
use tofu_resource_fabric::adapters::ssh::discover_host;
use tofu_resource_fabric::NodeId;

const CHILD_ENV: &str = "TOFU_TEST_SSH_DISCOVER_EMPTY_CHILD";
const SAMPLE_PUBKEY_B64: &str =
    "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[test]
fn empty_probe_headers_fail_closed_through_pinned_discovery() {
    if std::env::var_os(CHILD_ENV).is_none() {
        let bin = tempfile::tempdir().unwrap();
        let ssh = bin.path().join("ssh");
        fs::write(
            &ssh,
            "#!/bin/sh\nprintf 'os=\\narch=\\ncpus=\\nmem_kb=\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = std::env::var("PATH").unwrap_or_default();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "empty_probe_headers_fail_closed_through_pinned_discovery",
                "--nocapture",
            ])
            .env("PATH", format!("{}:{original_path}", bin.path().display()))
            .env(CHILD_ENV, "1")
            .status()
            .unwrap();
        assert!(status.success(), "child empty-probe spec failed");
        return;
    }

    let scratch = tempfile::tempdir().unwrap();
    let known_hosts = scratch.path().join("known_hosts");
    let raw_key = STANDARD.decode(SAMPLE_PUBKEY_B64).unwrap();
    let fingerprint = format!(
        "SHA256:{}",
        STANDARD_NO_PAD.encode(Sha256::digest(&raw_key))
    );
    fs::write(
        &known_hosts,
        format!("ssh-empty.test ssh-ed25519 {SAMPLE_PUBKEY_B64}\n"),
    )
    .unwrap();
    let access = SshAccess {
        host: "ssh-empty.test".into(),
        port: 22,
        user: "dev".into(),
        known_hosts: known_hosts.to_string_lossy().into_owned(),
        identity: None,
        host_key_sha256: fingerprint,
        connect_timeout_s: 5,
        proxy_jump: None,
        control_persist_s: Some(0),
    };

    let result = discover_host(access, NodeId::parse("ssh-empty").unwrap(), "SSH Empty");
    assert!(
        result.is_err(),
        "all-empty recognized headers must not be persisted as fresh: {result:?}"
    );
}
