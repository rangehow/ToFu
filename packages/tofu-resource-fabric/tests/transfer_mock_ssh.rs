#![cfg(unix)]
#![forbid(unsafe_code)]
//! Hermetic mock-SSH integration tests for `migration/transfer.rs`.
//!
//! Exercises `endpoint_version`, `transfer_verified` across all transport directions
//! (local->local, local->SSH, SSH->local, SSH->SSH), idempotent replay, target conflict
//! preservation, source drift refusal, `stream_workspace_from`/`stream_workspace_to`, and
//! `tofu-fabric workspace-transport-v1` exit codes using an isolated child-process `PATH`
//! containing a tiny mock `ssh` shim (zero network, zero sshd, zero parent env mutation).

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tofu_resource_fabric::access::SshAccess;
use tofu_resource_fabric::migration::{
    endpoint_version, stream_workspace_from, stream_workspace_to, transfer_verified,
    SshWorkspaceConnection, TreeVersion, WORKSPACE_TRANSPORT,
};
use tofu_resource_fabric::workspace_file::{FileRead, WorkspaceReadOperation};

const CHILD_ENV: &str = "TOFU_FABRIC_MOCK_SSH_CHILD";
const FABRIC_BIN: &str = env!("CARGO_BIN_EXE_tofu-fabric");
const SAMPLE_PUBKEY_B64: &str =
    "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn pinned_ssh_access(known_hosts: &Path) -> SshAccess {
    let raw_key = STANDARD.decode(SAMPLE_PUBKEY_B64).expect("valid key b64");
    let fp = format!(
        "SHA256:{}",
        STANDARD_NO_PAD.encode(Sha256::digest(&raw_key))
    );
    fs::write(
        known_hosts,
        format!("mock-ssh.test ssh-ed25519 {SAMPLE_PUBKEY_B64}\n"),
    )
    .expect("write known_hosts");
    SshAccess {
        host: "mock-ssh.test".into(),
        port: 22,
        user: "dev".into(),
        known_hosts: known_hosts.to_string_lossy().into_owned(),
        identity: None,
        host_key_sha256: fp,
        connect_timeout_s: 15,
        proxy_jump: None,
        control_persist_s: None,
    }
}

fn write_sample_tree(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("README.md"), b"hello fabric\n").unwrap();
    fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();
}

#[test]
fn local_transfer_verified_idempotent_replay_conflict_preservation_and_streams() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("src-ws");
    let dst = temp.path().join("dst-ws");
    write_sample_tree(&src);

    let expected = endpoint_version(&src, None).expect("local endpoint_version");
    assert_eq!(expected.files, 2);
    assert_eq!(expected.directories, 1);

    // First verified transfer populates target identically.
    let installed = transfer_verified(&src, None, &dst, None, &expected).expect("local transfer");
    assert_eq!(installed, expected);
    assert_eq!(endpoint_version(&dst, None).unwrap(), expected);

    // Idempotent replay succeeds when target already matches expected.
    let replayed = transfer_verified(&src, None, &dst, None, &expected).expect("idempotent replay");
    assert_eq!(replayed, expected);

    // Target with different files fails AND preserves existing target files intact.
    let conflict_dst = temp.path().join("conflict-dst");
    fs::create_dir_all(&conflict_dst).unwrap();
    fs::write(conflict_dst.join("precious.txt"), b"do-not-overwrite").unwrap();
    let conflict_err = transfer_verified(&src, None, &conflict_dst, None, &expected)
        .expect_err("non-empty conflicting target must be refused");
    assert!(
        matches!(
            conflict_err.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::InvalidData
        ),
        "unexpected conflict error kind: {conflict_err:?}"
    );
    assert_eq!(
        fs::read(conflict_dst.join("precious.txt")).unwrap(),
        b"do-not-overwrite"
    );

    // Source drift before transfer fails cleanly without touching a fresh target.
    let drifted_dst = temp.path().join("drifted-dst");
    fs::write(src.join("README.md"), b"mutated after snapshot\n").unwrap();
    let drift_err = transfer_verified(&src, None, &drifted_dst, None, &expected)
        .expect_err("source drift must fail verified transfer");
    assert_eq!(drift_err.kind(), io::ErrorKind::InvalidData);
    assert!(!drifted_dst.exists());

    // Stream export/import roundtrip over in-memory bytes.
    let new_ver = endpoint_version(&src, None).unwrap();
    let mut wire = Vec::new();
    stream_workspace_from(&src, None, &new_ver, &mut wire).unwrap();
    let stream_dst = temp.path().join("stream-dst");
    let imported = stream_workspace_to(&stream_dst, None, &new_ver, wire.as_slice()).unwrap();
    assert_eq!(imported, new_ver);
    assert_eq!(
        fs::read(stream_dst.join("README.md")).unwrap(),
        b"mutated after snapshot\n"
    );
}

#[test]
fn ssh_workspace_connection_pins_host_key_and_refuses_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    let known = temp.path().join("known_hosts");
    let mut access = pinned_ssh_access(&known);

    let conn = SshWorkspaceConnection::prepare(&access).expect("matching fingerprint pins");
    let cmd = conn
        .command(
            Path::new("/srv/project"),
            &WorkspaceReadOperation::File(FileRead {
                relative: "src/lib.rs".into(),
                max_bytes: 1024,
            }),
        )
        .expect("build read command");
    assert_eq!(cmd.get_program(), "ssh");

    // Wrong fingerprint is rejected with PermissionDenied before spawning ssh.
    access.host_key_sha256 = "SHA256:wrongfingerprintvalue".into();
    let mismatch = SshWorkspaceConnection::prepare(&access)
        .err()
        .expect("mismatched fingerprint must be refused");
    assert_eq!(mismatch.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn fabric_cli_workspace_transport_returns_typed_exit_codes_for_version_and_errors() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("ws");
    write_sample_tree(&src);

    let out = Command::new(FABRIC_BIN)
        .args([
            WORKSPACE_TRANSPORT,
            &STANDARD.encode("version"),
            &STANDARD.encode(src.to_string_lossy().as_bytes()),
        ])
        .output()
        .expect("run tofu-fabric workspace-transport-v1 version");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ver: TreeVersion = serde_json::from_slice(&out.stdout).expect("parse TreeVersion");
    assert_eq!(ver, endpoint_version(&src, None).unwrap());

    // Missing directory returns exit code 44 (NotFound).
    let missing = Command::new(FABRIC_BIN)
        .args([
            WORKSPACE_TRANSPORT,
            &STANDARD.encode("version"),
            &STANDARD.encode(temp.path().join("nope").to_string_lossy().as_bytes()),
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(44));

    // Relative path or unknown operation returns exit code 42 (InvalidData / conflict).
    let bad_path = Command::new(FABRIC_BIN)
        .args([
            WORKSPACE_TRANSPORT,
            &STANDARD.encode("version"),
            &STANDARD.encode("relative/path"),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_path.status.code(), Some(42));
}

/// Child entrypoint invoked with a private PATH containing a mock `ssh` shim.
/// Returns immediately during ordinary test runs when `CHILD_ENV` is unset.
#[test]
fn mock_ssh_transfer_child_entrypoint() {
    if env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let known = temp.path().join("known_hosts");
    let ssh = pinned_ssh_access(&known);

    let src = temp.path().join("src");
    write_sample_tree(&src);

    // 1. Remote endpoint_version over mock SSH matches local tree_version exactly.
    let expected = endpoint_version(&src, None).unwrap();
    let remote_ver = endpoint_version(&src, Some(&ssh)).expect("SSH endpoint_version");
    assert_eq!(remote_ver, expected);

    // 2. Local -> SSH transfer_verified succeeds and replays idempotently.
    let dst_l2r = temp.path().join("dst-local-to-remote");
    assert_eq!(
        transfer_verified(&src, None, &dst_l2r, Some(&ssh), &expected).expect("local->ssh"),
        expected
    );
    assert_eq!(
        transfer_verified(&src, None, &dst_l2r, Some(&ssh), &expected).expect("local->ssh replay"),
        expected
    );

    // 3. SSH -> Local transfer_verified succeeds.
    let dst_r2l = temp.path().join("dst-remote-to-local");
    assert_eq!(
        transfer_verified(&src, Some(&ssh), &dst_r2l, None, &expected).expect("ssh->local"),
        expected
    );

    // 4. SSH -> SSH transfer_verified succeeds.
    let dst_r2r = temp.path().join("dst-remote-to-remote");
    assert_eq!(
        transfer_verified(&src, Some(&ssh), &dst_r2r, Some(&ssh), &expected).expect("ssh->ssh"),
        expected
    );

    // 5. Conflict preservation over SSH: non-empty conflicting target is refused and preserved!
    let conflict = temp.path().join("dst-conflict");
    fs::create_dir_all(&conflict).unwrap();
    fs::write(conflict.join("keep.txt"), b"preserved").unwrap();
    let err = transfer_verified(&src, None, &conflict, Some(&ssh), &expected)
        .expect_err("conflicting remote target must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("different files"));
    assert_eq!(fs::read(conflict.join("keep.txt")).unwrap(), b"preserved");

    // 6. Source drift before cutover on an already-synced target fails with conflict!
    fs::write(src.join("README.md"), b"changed before cutover\n").unwrap();
    let drift_err = transfer_verified(&src, Some(&ssh), &dst_l2r, Some(&ssh), &expected)
        .expect_err("source drift before cutover must fail");
    assert_eq!(drift_err.kind(), io::ErrorKind::InvalidData);
    assert!(drift_err.to_string().contains("source workspace changed"));
}

#[test]
fn mock_ssh_transfer_verified_covers_all_remote_directions_conflict_and_idempotency() {
    let shim_dir = tempfile::tempdir().unwrap();
    let shim_ssh = shim_dir.path().join("ssh");
    fs::write(
        &shim_ssh,
        "#!/bin/sh\neval \"last=\\${$#}\"\nexec sh -c \"$last\"\n",
    )
    .expect("write mock ssh shim");
    fs::set_permissions(&shim_ssh, fs::Permissions::from_mode(0o700)).unwrap();

    let mut path_entries = vec![
        shim_dir.path().to_path_buf(),
        Path::new(FABRIC_BIN).parent().unwrap().to_path_buf(),
    ];
    path_entries.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));

    let output = Command::new(env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "mock_ssh_transfer_child_entrypoint",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("PATH", env::join_paths(path_entries).unwrap())
        .output()
        .expect("spawn mock ssh child test");
    assert!(
        output.status.success(),
        "mock SSH transfer child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
