//! Exercises the on-disk mover against an operator-started loopback OpenSSH
//! fixture with an ephemeral key and the newly built tofu-fabric on its PATH.
#![cfg(unix)]

use std::{fs, io, os::unix::fs::symlink};
use tofu_resource_fabric::{
    access::SshAccess,
    migration::{endpoint_version, transfer_verified, tree_version},
};

#[test]
#[ignore = "requires the loopback fixture and TOFU_TEST_WORKSPACE_SSH_ACCESS"]
fn copies_workspace_to_from_and_between_registered_ssh_roots() {
    let access: SshAccess = serde_json::from_slice(
        &fs::read(std::env::var_os("TOFU_TEST_WORKSPACE_SSH_ACCESS").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(access.host, "127.0.0.1");
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    let remote = scratch.path().join("remote with space");
    let other_remote = scratch.path().join("other-remote");
    let brought_home = scratch.path().join("returned");
    fs::create_dir_all(home.join("empty")).unwrap();
    fs::write(home.join("binary"), [0, 1, 0x80, 0xff]).unwrap();
    symlink("binary", home.join("link")).unwrap();
    let expected = tree_version(&home).unwrap();
    assert_eq!(
        transfer_verified(&home, None, &remote, Some(&access), &expected).unwrap(),
        expected
    );
    assert_eq!(
        transfer_verified(&home, None, &remote, Some(&access), &expected).unwrap(),
        expected
    );
    assert_eq!(endpoint_version(&remote, Some(&access)).unwrap(), expected);
    assert_eq!(
        transfer_verified(
            &remote,
            Some(&access),
            &other_remote,
            Some(&access),
            &expected
        )
        .unwrap(),
        expected
    );
    assert_eq!(
        transfer_verified(&other_remote, Some(&access), &brought_home, None, &expected).unwrap(),
        expected
    );
    assert_eq!(tree_version(&brought_home).unwrap(), expected);
    fs::write(remote.join("newer"), b"do not replace").unwrap();
    let error = transfer_verified(&home, None, &remote, Some(&access), &expected).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(remote.join("newer")).unwrap(), b"do not replace");
    assert_eq!(tree_version(&home).unwrap(), expected);
}

#[test]
#[ignore = "requires the loopback fixture and TOFU_TEST_WORKSPACE_SSH_ACCESS"]
fn probes_registered_ssh_storage_in_one_pinned_session() {
    use tofu_resource_fabric::{
        adapters::ssh::discover_configured_host, inventory::SshHostProjection,
    };

    let access: SshAccess = serde_json::from_slice(
        &fs::read(std::env::var_os("TOFU_TEST_WORKSPACE_SSH_ACCESS").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(access.host, "127.0.0.1");
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("authorized folder");
    std::fs::create_dir(&root).unwrap();
    let projection: SshHostProjection = serde_json::from_value(serde_json::json!({
        "node_id":"ssh-fixture","name":"SSH fixture","ssh":access,"online":false,
        "roots":[
            {"resource_id":"my-root","name":"Project","path":root,"read_only":true},
            {"resource_id":"missing-root","name":"Absent","path":scratch.path().join("missing")}
        ]
    }))
    .unwrap();
    let manifest = discover_configured_host(projection).unwrap();
    let storage = manifest.storage.unwrap();
    assert_eq!(storage.roots.len(), 1);
    assert_eq!(storage.roots[0].id.as_str(), "my-root");
    assert_eq!(storage.roots[0].path, root.to_str().unwrap());
    assert!(
        storage.disk_total_gib.is_some_and(|gib| gib > 0.0),
        "{storage:?}"
    );
    assert!(storage.disk_free_gib.is_some());
}
