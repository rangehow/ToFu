#![cfg(target_os = "linux")]

// Own the test process so a sibling test cannot fork with this lease open.
use rustix::fs::{flock, FlockOperation};
use std::os::unix::net::UnixStream;
use tofu_resource_fabric::migration::open_workspace_directory;
use tofu_resource_fabric::network::relay_socket::{
    receive_workspace_dispatch, HomeWorkspaceCommand, WorkspaceDispatch,
};

#[test]
fn a_transferred_workspace_lease_survives_the_home_connection() {
    let root = tempfile::tempdir().unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let lease = file.reopen().unwrap();
    let competitor = file.reopen().unwrap();
    flock(&lease, FlockOperation::NonBlockingLockShared).unwrap();
    let directory = open_workspace_directory(root.path(), "").unwrap();
    let (sender, receiver) = UnixStream::pair().unwrap();
    HomeWorkspaceCommand::new(directory, lease.into())
        .send(&sender)
        .unwrap();
    drop(sender);
    let WorkspaceDispatch::Local(command) = receive_workspace_dispatch(receiver).unwrap() else {
        panic!("The runner received a remote reply.");
    };
    assert_eq!(
        command.directory_path().canonicalize().unwrap(),
        root.path()
    );
    assert_eq!(
        flock(&competitor, FlockOperation::NonBlockingLockExclusive).unwrap_err(),
        rustix::io::Errno::WOULDBLOCK,
    );
    drop(command);
    flock(&competitor, FlockOperation::NonBlockingLockExclusive).unwrap();
}
