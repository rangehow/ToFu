//! W3A regression tests (and relocated bounded shadow-git test) for `checkpoint_git`.

use super::*;

#[test]
fn w30_shadow_git_bounded_rejects_oversize_and_timeout_while_normal_succeeds() {
    let ws = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("a.txt"), "hello\n").unwrap();
    let git_dir = ensure_shadow_repo(ws.path(), store.path()).unwrap();
    let empty = scratch.path().join("empty");

    let big = scratch.path().join("big-config");
    let big_file = fs::File::create(&big).unwrap();
    big_file.set_len((MAX_FRAME_BODY_BYTES as u64) + 1).unwrap();
    let err = read_regular_file_bounded(&big, "shadow git config")
        .expect_err("oversized metadata file must fail");
    assert!(err.contains("exceeds maximum size"), "{err}");

    assert!(staging_inputs(&git_dir, ws.path(), &empty).is_some());
    let idx = scratch.path().join("idx");
    run_shadow_git(
        &git_dir,
        Some(ws.path()),
        Some(&idx),
        &["add", "-A", "--", "."],
    )
    .unwrap();
    let tree_out =
        run_shadow_git_bounded(&git_dir, Some(ws.path()), Some(&idx), &["write-tree"]).unwrap();
    let oid = String::from_utf8_lossy(&tree_out).trim().to_owned();
    assert_eq!(oid.len(), 40, "unexpected tree oid: {oid}");

    let err = shadow_git_input_with_limits(
        &git_dir,
        Some(ws.path()),
        Some(&idx),
        &["write-tree"],
        None,
        Duration::from_secs(10),
        8,
    )
    .expect_err("oversized stdout must be rejected");
    assert!(err.contains("exceeded"), "unexpected error: {err}");

    #[cfg(unix)]
    {
        let started = std::time::Instant::now();
        let err = shadow_git_input_with_limits(
            &git_dir,
            None,
            None,
            &["-c", "alias.slow=!sleep 10", "slow"],
            None,
            Duration::from_millis(120),
            4096,
        )
        .expect_err("timed-out git subprocess must be rejected");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "timeout took too long: {:?}",
            started.elapsed()
        );
    }
}

#[cfg(unix)]
#[test]
fn workspace_rewind_removes_and_replaces_symlinks_without_touching_targets() {
    use std::os::unix::fs::symlink;

    let ws = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let mutex = FileEditMutex::new();

    // Baseline checkpoint: `bar.txt` is regular, `foo.txt` is regular.
    fs::write(ws.path().join("bar.txt"), "bar-original\n").unwrap();
    fs::write(ws.path().join("foo.txt"), "foo-original\n").unwrap();
    let (cp_out, cp_err) = tool_workspace_checkpoint(
        ws.path(),
        Some(store.path()),
        None,
        &json!({"label": "baseline"}),
    );
    assert!(!cp_err, "{cp_out}");
    let cp_id = serde_json::from_str::<Value>(&cp_out).unwrap()["checkpoint"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Mutate workspace:
    // 1. Add a new symlink `extra_link -> bar.txt` (should be removed on rewind, leaving `bar.txt` intact).
    // 2. Replace `foo.txt` with a symlink `foo.txt -> bar.txt` (should replace symlink with regular file, NOT overwrite `bar.txt`).
    symlink("bar.txt", ws.path().join("extra_link")).unwrap();
    fs::remove_file(ws.path().join("foo.txt")).unwrap();
    symlink("bar.txt", ws.path().join("foo.txt")).unwrap();

    let (rw_out, rw_err) = tool_workspace_rewind(
        ws.path(),
        Some(store.path()),
        &mutex,
        &json!({"checkpoint_id": cp_id}),
    );
    assert!(!rw_err, "{rw_out}");

    assert!(
        fs::symlink_metadata(ws.path().join("extra_link")).is_err(),
        "extra_link symlink must be removed"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("bar.txt")).unwrap(),
        "bar-original\n",
        "symlink target bar.txt must never be deleted or overwritten"
    );
    let foo_meta = fs::symlink_metadata(ws.path().join("foo.txt")).unwrap();
    assert!(
        !foo_meta.file_type().is_symlink(),
        "foo.txt must be restored as regular file, not left as symlink"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("foo.txt")).unwrap(),
        "foo-original\n"
    );
}

#[test]
fn workspace_rewind_handles_file_to_directory_and_directory_to_file_replacements() {
    let ws = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let mutex = FileEditMutex::new();

    // Checkpoint 1: `item` is a regular file, `folder/child.txt` is inside a directory.
    fs::write(ws.path().join("item"), "file-v1\n").unwrap();
    fs::create_dir_all(ws.path().join("folder")).unwrap();
    fs::write(ws.path().join("folder/child.txt"), "nested-v1\n").unwrap();
    let (cp1_out, cp1_err) = tool_workspace_checkpoint(
        ws.path(),
        Some(store.path()),
        None,
        &json!({"label": "cp1"}),
    );
    assert!(!cp1_err, "{cp1_out}");
    let cp1_id = serde_json::from_str::<Value>(&cp1_out).unwrap()["checkpoint"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Mutate: replace file `item` with directory `item/sub/leaf.txt`, and replace directory `folder/` with regular file `folder`.
    fs::remove_file(ws.path().join("item")).unwrap();
    fs::create_dir_all(ws.path().join("item/sub")).unwrap();
    fs::write(ws.path().join("item/sub/leaf.txt"), "inside-dir\n").unwrap();
    fs::remove_dir_all(ws.path().join("folder")).unwrap();
    fs::write(ws.path().join("folder"), "now-a-file\n").unwrap();

    // Rewind back to cp1 must cleanly remove `item/sub/leaf.txt` + prune `item/` and remove file `folder` before restoring `item` and `folder/child.txt`.
    let (rw_out, rw_err) = tool_workspace_rewind(
        ws.path(),
        Some(store.path()),
        &mutex,
        &json!({"checkpoint_id": cp1_id}),
    );
    assert!(!rw_err, "file<->dir rewind failed: {rw_out}");
    assert!(ws.path().join("item").is_file());
    assert_eq!(
        fs::read_to_string(ws.path().join("item")).unwrap(),
        "file-v1\n"
    );
    assert!(ws.path().join("folder").is_dir());
    assert_eq!(
        fs::read_to_string(ws.path().join("folder/child.txt")).unwrap(),
        "nested-v1\n"
    );
}
