#![cfg(unix)]
//! Offline synthetic freshness spec for SSH discovery: a PATH-local `ssh`
//! shim sleeps before answering, and the manifest must be stamped when the
//! probe completes rather than before it starts. No network or host is used.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::access::SshAccess;
use tofu_resource_fabric::adapters::ssh::discover_host;
use tofu_resource_fabric::NodeId;

const CHILD_ENV: &str = "TOFU_TEST_SSH_DISCOVER_CLOCK_CHILD";
const SAMPLE_PUBKEY_B64: &str =
    "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

#[test]
fn assignment_completion_timestamp_follows_the_probe() {
    if std::env::var_os(CHILD_ENV).is_none() {
        let bin = tempfile::tempdir().unwrap();
        let ssh = bin.path().join("ssh");
        fs::write(
            &ssh,
            "#!/bin/sh\nsleep 0.5\nprintf 'os=linux\\narch=x86_64\\ncpus=4\\nmem_kb=4194304\\ntool=git\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = std::env::var("PATH").unwrap_or_default();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "assignment_completion_timestamp_follows_the_probe",
                "--nocapture",
            ])
            .env("PATH", format!("{}:{original_path}", bin.path().display()))
            .env(CHILD_ENV, "1")
            .status()
            .unwrap();
        assert!(status.success(), "child freshness spec failed");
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
        format!("ssh-clock.test ssh-ed25519 {SAMPLE_PUBKEY_B64}\n"),
    )
    .unwrap();
    let access = SshAccess {
        host: "ssh-clock.test".into(),
        port: 22,
        user: "dev".into(),
        known_hosts: known_hosts.to_string_lossy().into_owned(),
        identity: None,
        host_key_sha256: fingerprint,
        connect_timeout_s: 5,
        proxy_jump: None,
        control_persist_s: Some(0),
    };

    let before = now_seconds();
    let manifest = discover_host(access, NodeId::parse("ssh-clock").unwrap(), "SSH Clock").unwrap();
    let after = now_seconds();
    let collected_at = manifest.inventory.collected_at;
    assert!(
        collected_at >= before + 0.35,
        "discovery stamped before the 0.5s probe finished: before={before}, collected_at={collected_at}"
    );
    assert!(
        collected_at <= after,
        "discovery timestamp must be taken during the probe: collected_at={collected_at}, after={after}"
    );
}
