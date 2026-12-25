use super::*;
use std::os::unix::fs::PermissionsExt;

fn scratch(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "tofu-runtime-binaries-{label}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn make_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn git(root: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn repository(label: &str) -> PathBuf {
    let root = scratch(label);
    for package in ["tofu-server", "tofu-core-rs", "tofu-sql-authority"] {
        fs::create_dir_all(root.join("packages").join(package)).unwrap();
        fs::write(
            root.join("packages").join(package).join("Cargo.toml"),
            format!("[package]\nname = \"{package}\"\n"),
        )
        .unwrap();
    }
    fs::write(root.join(ROOT_MANIFEST), "[workspace]\nmembers = []\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(
        &root,
        &[
            "-c",
            "user.name=Tofu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    root
}

fn fake_cargo(root: &Path) {
    let cargo = root.join("tools/cargo");
    make_exec(
        &cargo,
        r#"#!/bin/sh
set -eu
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
mkdir -p "$target/release"
printf '%s' "${TOFU_SERVER_SOURCE_REVISION:-}" > "$target/release/build-env.txt"
for bin in tofu-server tofu-engine tofu-sql-authority; do
  printf '%s committed\n' "$bin" > "$target/release/$bin"
  chmod 700 "$target/release/$bin"
done
"#,
    );
}

fn env_with_cargo(root: &Path) -> Env {
    Env::from([(
        "PATH".into(),
        format!("{}:/usr/bin:/bin", root.join("tools").display()),
    )])
}

#[test]
fn a_source_generation_builds_every_long_lived_binary_from_the_commit() {
    let root = repository("source");
    fake_cargo(&root);
    let environment = env_with_cargo(&root);
    let revision = git(&root, &["rev-parse", "HEAD"]);
    fs::write(root.join("README.md"), "concurrent local edit\n").unwrap();

    let runtime = prepare(&root, &root, &environment).unwrap();
    assert_eq!(runtime.source_revision.as_deref(), Some(revision.as_str()));
    assert_eq!(
        fs::read_to_string(root.join("target/tofu-managed-server/build/release/build-env.txt"))
            .unwrap(),
        revision,
        "the build must embed the committed revision for the update check"
    );
    assert_eq!(
        fs::read_to_string(&runtime.server.binary).unwrap(),
        "tofu-server committed\n"
    );
    // `tofu-engine` is hardlinked to the multicall `tofu-server` image.
    assert_eq!(
        fs::read_to_string(&runtime.engine.binary).unwrap(),
        "tofu-server committed\n"
    );
    assert_eq!(runtime.engine.sha256, runtime.server.sha256);
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&runtime.engine.binary).unwrap().ino(),
            fs::metadata(&runtime.server.binary).unwrap().ino(),
            "staged tofu-engine must share inode with multicall tofu-server"
        );
    }
    assert!(runtime
        .server
        .binary
        .starts_with(root.join("target/tofu-managed-server")));
    assert!(runtime
        .engine
        .binary
        .starts_with(root.join("target/tofu-managed-server")));
    assert!(runtime.verify().is_ok());

    // A cached generation survives a broken cargo; nothing is rebuilt.
    fs::write(root.join("tools/cargo"), "#!/bin/sh\nexit 1\n").unwrap();
    let cached = prepare(&root, &root, &environment).unwrap();
    assert_eq!(cached.generation, runtime.generation);
    assert_eq!(
        fs::read_to_string(&cached.engine.binary).unwrap(),
        "tofu-server committed\n"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_release_from_another_revision_does_not_win_over_the_commit() {
    let root = repository("release-stale");
    fake_cargo(&root);
    let release = root.join("data/releases/current");
    make_exec(&release.join("tofu-server"), "#!/bin/sh\n# stale release\n");
    fs::write(
        release.join("manifest.json"),
        r#"{"sourceRevision":"0000000000000000000000000000000000000000"}"#,
    )
    .unwrap();
    let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
    assert_ne!(runtime.server.binary, release.join("tofu-server"));
    assert!(runtime
        .server
        .binary
        .starts_with(root.join("target/tofu-managed-server")));
    assert_eq!(
        fs::read_to_string(&runtime.server.binary).unwrap(),
        "tofu-server committed\n"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_release_at_head_is_paired_with_a_fresh_resident_generation() {
    let root = repository("release-current");
    fake_cargo(&root);
    let revision = git(&root, &["rev-parse", "HEAD"]);
    let release = root.join("data/releases/current");
    make_exec(&release.join("tofu-server"), "#!/bin/sh\n# published\n");
    fs::write(
        release.join("manifest.json"),
        format!(r#"{{"sourceRevision":"{revision}"}}"#),
    )
    .unwrap();
    let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
    assert_eq!(runtime.server.binary, release.join("tofu-server"));
    assert!(runtime
        .engine
        .binary
        .starts_with(root.join("target/tofu-managed-server")));
    assert!(runtime.verify().is_ok());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explicit_pins_skip_the_source_build() {
    let root = repository("pinned");
    fake_cargo(&root);
    fs::remove_dir_all(root.join("tools")).unwrap();
    let server = root.join("pins/tofu-server");
    let engine = root.join("pins/tofu-engine");
    make_exec(&server, "#!/bin/sh\n# pinned server\n");
    make_exec(&engine, "#!/bin/sh\n# pinned engine\n");
    let mut environment = Env::new();
    environment.insert(
        server_binary::EXPLICIT_ENV.into(),
        server.to_string_lossy().into_owned(),
    );
    environment.insert(
        resident::EXECUTION_ENGINE_BIN_ENV.into(),
        engine.to_string_lossy().into_owned(),
    );
    environment.insert(SQL_AUTHORITY_ENV.into(), "/pins/sql-authority".into());
    let runtime = prepare(&root, &root, &environment).unwrap();
    assert_eq!(runtime.server.binary, server);
    assert_eq!(runtime.engine.binary, engine);
    assert!(runtime.source_revision.is_none());
    assert!(!root.join("target/tofu-managed-server").exists());
    // A pinned/packaged runtime has no SQL generation; it must not erase
    // the operator's own SQL authority selection.
    assert_eq!(
        runtime
            .apply(&environment)
            .get(SQL_AUTHORITY_ENV)
            .map(String::as_str),
        Some("/pins/sql-authority")
    );
    let _ = fs::remove_dir_all(root);
}

fn write_toolchain_stubs(bin_dir: &Path) {
    make_exec(
        &bin_dir.join("rustc"),
        "#!/bin/sh\nprintf 'rustc-from-prepended-path\\n'\n",
    );
    make_exec(
        &bin_dir.join("cargo"),
        r#"#!/bin/sh
set -eu
rustc_out="$(rustc --version)"
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
printf '%s' "$rustc_out" > "$target/release/rustc-probe.txt"
"#,
    );
}

#[test]
fn run_cargo_resolves_cargo_home_bin_and_prepends_path_when_path_is_stripped() {
    let root = scratch("cargo-home");
    let empty_bin = root.join("empty-bin");
    let cargo_home = root.join("cargo-home");
    let cargo_bin = cargo_home.join("bin");
    let target = root.join("target");
    fs::create_dir_all(&empty_bin).unwrap();
    fs::create_dir_all(target.join("release")).unwrap();
    write_toolchain_stubs(&cargo_bin);

    let mut env = Env::from([
        ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
        (
            "CARGO_HOME".into(),
            cargo_home.to_string_lossy().into_owned(),
        ),
    ]);
    let mut resolved_env = env.clone();
    let resolved = resolve_cargo_for_build(&mut resolved_env).unwrap();
    assert_eq!(PathBuf::from(&resolved), cargo_bin.join("cargo"));
    let path_entries: Vec<PathBuf> =
        std::env::split_paths(resolved_env.get("PATH").unwrap()).collect();
    assert_eq!(path_entries.first(), Some(&cargo_bin));
    assert!(path_entries.contains(&empty_bin));

    // Running `run_cargo` directly with the stripped PATH must find both
    // `cargo` and sibling `rustc` via the prepended PATH entry.
    run_cargo(&root, &env, &target, None).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("release/rustc-probe.txt")).unwrap(),
        "rustc-from-prepended-path"
    );

    // If PATH already contains cargo_bin, resolve_cargo_for_build does not
    // duplicate it.
    env.insert(
        "PATH".into(),
        format!("{}:{}", cargo_bin.display(), empty_bin.display()),
    );
    let before_path = env.get("PATH").cloned().unwrap();
    let resolved_again = resolve_cargo_for_build(&mut env).unwrap();
    assert_eq!(PathBuf::from(resolved_again), cargo_bin.join("cargo"));
    assert_eq!(env.get("PATH").unwrap(), &before_path);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn run_cargo_resolves_home_dot_cargo_bin_and_falls_back_cleanly() {
    let root = scratch("home-cargo");
    let empty_bin = root.join("empty-bin");
    let fake_home = root.join("fake-home");
    let cargo_bin = fake_home.join(".cargo/bin");
    let target = root.join("target");
    fs::create_dir_all(&empty_bin).unwrap();
    fs::create_dir_all(target.join("release")).unwrap();
    write_toolchain_stubs(&cargo_bin);

    let env = Env::from([
        ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
        ("HOME".into(), fake_home.to_string_lossy().into_owned()),
    ]);
    let mut resolved_env = env.clone();
    let resolved = resolve_cargo_for_build(&mut resolved_env).unwrap();
    assert_eq!(PathBuf::from(&resolved), cargo_bin.join("cargo"));
    assert_eq!(
        std::env::split_paths(resolved_env.get("PATH").unwrap()).next(),
        Some(cargo_bin.clone())
    );

    run_cargo(&root, &env, &target, None).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("release/rustc-probe.txt")).unwrap(),
        "rustc-from-prepended-path"
    );

    // When no cargo executable exists anywhere, fail naming the
    // searched locations, without mutating PATH.
    let mut bare_env = Env::from([
        ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
        (
            "HOME".into(),
            root.join("missing-home").to_string_lossy().into_owned(),
        ),
    ]);
    let error = resolve_cargo_for_build(&mut bare_env).unwrap_err();
    assert!(error.contains("cargo executable not found"), "{error}");
    assert!(error.contains("missing-home"), "{error}");
    assert_eq!(
        bare_env.get("PATH").unwrap(),
        &empty_bin.to_string_lossy().into_owned()
    );

    let _ = fs::remove_dir_all(root);
}

fn commit_all(root: &Path, message: &str) -> String {
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Tofu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            message,
        ],
    );
    git(root, &["rev-parse", "HEAD"])
}

#[test]
fn non_runtime_commit_reuses_immutable_generation_without_rebuilding() {
    let root = repository("reuse-doc-commit");
    fake_cargo(&root);
    let environment = env_with_cargo(&root);
    let first_rev = git(&root, &["rev-parse", "HEAD"]);
    let first = prepare(&root, &root, &environment).unwrap();
    assert_eq!(first.source_revision.as_deref(), Some(first_rev.as_str()));
    assert!(
        first
            .server
            .binary
            .starts_with(root.join("target/tofu-managed-server/generations")),
        "staged binaries must live in an immutable generation slot: {}",
        first.server.binary.display()
    );

    // Overwriting mutable build/release must NOT invalidate the staged generation.
    fs::write(
        root.join("target/tofu-managed-server/build/release/tofu-server"),
        "corrupted in-place build output\n",
    )
    .unwrap();
    assert!(first.verify().is_ok());

    // Break cargo and commit a docs-only change: runtime must reuse the
    // existing staged binaries and advance sourceRevision without cargo.
    make_exec(&root.join("tools/cargo"), "#!/bin/sh\nexit 1\n");
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("docs/notes.md"), "docs change\n").unwrap();
    let second_rev = commit_all(&root, "docs only");
    assert_ne!(second_rev, first_rev);

    let second = prepare(&root, &root, &environment).unwrap();
    assert_eq!(second.source_revision.as_deref(), Some(second_rev.as_str()));
    assert_eq!(second.server.binary, first.server.binary);
    assert_eq!(second.server.sha256, first.server.sha256);
    assert_ne!(second.generation, first.generation);
    assert!(second.verify().is_ok());

    // A tofu-db-only commit refreshes the committed snapshot for native_engine
    // while still reusing the staged server/engine/sql binaries without cargo.
    fs::create_dir_all(root.join("packages/tofu-db/src")).unwrap();
    fs::write(
        root.join("packages/tofu-db/Cargo.toml"),
        "[package]\nname = \"tofu-db\"\n",
    )
    .unwrap();
    fs::write(root.join("packages/tofu-db/src/lib.rs"), "pub fn v1() {}\n").unwrap();
    let third_rev = commit_all(&root, "tofu-db only");
    let third = prepare(&root, &root, &environment).unwrap();
    assert_eq!(third.source_revision.as_deref(), Some(third_rev.as_str()));
    assert_eq!(third.server.sha256, first.server.sha256);
    assert_eq!(
        fs::read_to_string(
            third
                .source_root
                .as_ref()
                .unwrap()
                .join("packages/tofu-db/src/lib.rs")
        )
        .unwrap(),
        "pub fn v1() {}\n"
    );

    // Editing a runtime crate MUST trigger cargo (which now fails because cargo exits 1).
    fs::write(
        root.join("packages/tofu-server/lib.rs"),
        "pub fn changed() {}\n",
    )
    .unwrap();
    let _fourth_rev = commit_all(&root, "runtime crate change");
    assert!(prepare(&root, &root, &environment).is_err());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn stale_snapshot_index_lock_is_cleaned_automatically_under_build_lock() {
    let root = repository("stale-index-lock");
    fake_cargo(&root);
    let environment = env_with_cargo(&root);
    let managed = root.join("target/tofu-managed-server");
    fs::create_dir_all(&managed).unwrap();
    fs::write(managed.join("source.index.lock"), "leftover from SIGKILL\n").unwrap();

    let runtime = prepare(&root, &root, &environment).unwrap();
    assert!(runtime.verify().is_ok());
    assert!(!managed.join("source.index.lock").exists());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn clean_audited_build_receipt_is_reused_without_running_cargo() {
    let root = repository("audited-receipt");
    // Cargo would fail if invoked.
    make_exec(&root.join("tools/cargo"), "#!/bin/sh\nexit 1\n");
    let environment = env_with_cargo(&root);
    let revision = git(&root, &["rev-parse", "HEAD"]);
    let release_dir = root.join("target/release");
    make_exec(
        &release_dir.join("tofu-server"),
        "#!/bin/sh\necho audited-server\n",
    );
    make_exec(
        &release_dir.join("tofu-engine"),
        "#!/bin/sh\necho audited-engine\n",
    );
    make_exec(
        &release_dir.join("tofu-sql-authority"),
        "#!/bin/sh\necho audited-sql\n",
    );
    let s_sha = sha256_file(&release_dir.join("tofu-server")).unwrap();
    let e_sha = sha256_file(&release_dir.join("tofu-engine")).unwrap();
    let q_sha = sha256_file(&release_dir.join("tofu-sql-authority")).unwrap();
    let receipt_path = root.join(format!(
        "data/releases/build-{}-{}.json",
        &revision[..12],
        &s_sha[..12]
    ));
    fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
    fs::write(
        &receipt_path,
        serde_json::to_string_pretty(&json!({
            "schema": BUILD_RECEIPT_SCHEMA,
            "sourceRevision": revision,
            "sourceClean": true,
            "profile": "release",
            "locked": true,
            "artifacts": [
                { "role": "server", "path": "target/release/tofu-server", "kind": "file", "sha256": s_sha },
                { "role": "engine", "path": "target/release/tofu-engine", "kind": "file", "sha256": e_sha },
                { "role": "sql-authority", "path": "target/release/tofu-sql-authority", "kind": "file", "sha256": q_sha }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let runtime = prepare(&root, &root, &environment).unwrap();
    assert_eq!(runtime.server.sha256, s_sha);
    assert_eq!(runtime.engine.sha256, e_sha);
    assert_eq!(runtime.sql_authority.as_ref().unwrap().sha256, q_sha);
    assert!(runtime
        .server
        .binary
        .starts_with(root.join("target/tofu-managed-server/generations")));
    assert!(runtime.verify().is_ok());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn corrupted_incremental_cache_triggers_clean_single_retry() {
    let root = repository("incremental-recovery");
    let cargo = root.join("tools/cargo");
    make_exec(
        &cargo,
        r#"#!/bin/sh
set -eu
while [ "$1" != '--target-dir' ]; do shift; done
target="$2"
if [ -d "$target/release/incremental" ]; then
  echo "error: failed to load dep-graph from incremental cache" >&2
  exit 101
fi
mkdir -p "$target/release"
for bin in tofu-server tofu-engine tofu-sql-authority; do
  printf '%s recovered\n' "$bin" > "$target/release/$bin"
  chmod 700 "$target/release/$bin"
done
"#,
    );
    let corrupted = root.join("target/tofu-managed-server/build/release/incremental/bad");
    fs::create_dir_all(&corrupted).unwrap();
    fs::write(corrupted.join("dep-graph.bin"), "corrupt").unwrap();

    let runtime = prepare(&root, &root, &env_with_cargo(&root)).unwrap();
    assert!(runtime.verify().is_ok());
    assert_eq!(
        fs::read_to_string(&runtime.server.binary).unwrap(),
        "tofu-server recovered\n"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn acquire_build_lock_rejects_symlink_and_fifo_without_blocking() {
    let root = scratch("build-lock-special");

    let target = root.join("target-lock");
    fs::write(&target, b"real").unwrap();
    let sym_dir = root.join("sym");
    fs::create_dir_all(&sym_dir).unwrap();
    std::os::unix::fs::symlink(&target, sym_dir.join(BUILD_LOCK_FILE)).unwrap();
    let sym_err = match acquire_build_lock(&sym_dir, None) {
        Ok(_) => panic!("acquire_build_lock must reject a symlink lockfile"),
        Err(err) => err,
    };
    assert!(!sym_err.is_empty());

    let dangling_target = root.join("dangling-target");
    let dangling_dir = root.join("dangling");
    fs::create_dir_all(&dangling_dir).unwrap();
    std::os::unix::fs::symlink(&dangling_target, dangling_dir.join(BUILD_LOCK_FILE)).unwrap();
    assert!(acquire_build_lock(&dangling_dir, None).is_err());
    assert!(
        !dangling_target.exists(),
        "acquire_build_lock must not create a dangling symlink target"
    );

    let clean_dir = root.join("clean");
    let lease = acquire_build_lock(&clean_dir, None).unwrap();
    let mode = fs::symlink_metadata(clean_dir.join(BUILD_LOCK_FILE))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    drop(lease);

    let fifo_dir = root.join("fifo");
    fs::create_dir_all(&fifo_dir).unwrap();
    let fifo = fifo_dir.join(BUILD_LOCK_FILE);
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");
    let fifo_dir_clone = fifo_dir.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let result = acquire_build_lock(&fifo_dir_clone, None).map(|_| ());
        let _ = tx.send(result);
    });
    let outcome = rx.recv_timeout(Duration::from_secs(2));
    if outcome.is_err() {
        let _ = OpenOptions::new().write(true).open(&fifo);
    }
    handle.join().unwrap();
    let result = outcome.expect("acquire_build_lock blocked on FIFO");
    assert!(
        result.is_err(),
        "acquire_build_lock must reject FIFO lockfile"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn git_read_blobs_batch_reads_binary_and_respects_cancel() {
    let root = repository("blob-batch");
    let binary_bytes: &[u8] = b"\xff\xfe\x00not-utf8\nline2";
    fs::write(root.join("bin.dat"), binary_bytes).unwrap();
    fs::write(root.join("after.txt"), "hello after binary\n").unwrap();
    let revision = commit_all(&root, "add binary and text blobs");
    let git_env = clean_git_env(&env_with_cargo(&root));

    let paths = vec![
        "bin.dat".to_owned(),
        "missing.txt".to_owned(),
        "after.txt".to_owned(),
    ];
    let blobs = git_read_blobs_batch(&root, &git_env, &revision, &paths, None).unwrap();
    assert_eq!(blobs.len(), 3);
    assert_eq!(
        blobs[0].as_deref(),
        Some(String::from_utf8_lossy(binary_bytes).as_ref())
    );
    assert_eq!(blobs[1], None);
    assert_eq!(blobs[2].as_deref(), Some("hello after binary\n"));

    let cancel = AtomicBool::new(true);
    let err = git_read_blobs_batch(&root, &git_env, &revision, &paths, Some(&cancel)).unwrap_err();
    assert!(
        err.to_ascii_lowercase().contains("cancel"),
        "expected cancellation error, got: {err}"
    );

    let _ = fs::remove_dir_all(root);
}

fn pinned_release_fixture(root: &Path, revision: &str) -> (PathBuf, String) {
    let slot = root.join("data/releases/slot-old");
    make_exec(
        &slot.join("tofu-server"),
        "#!/bin/sh\n# pinned old server\n",
    );
    make_exec(
        &slot.join("tofu-engine"),
        "#!/bin/sh\n# pinned old engine\n",
    );
    make_exec(
        &slot.join("tofu-sql-authority"),
        "#!/bin/sh\n# pinned old sql\n",
    );
    let server_sha = sha256_file(&slot.join("tofu-server")).unwrap();
    fs::write(
        slot.join("manifest.json"),
        format!(r#"{{"sourceRevision":"{revision}","sha256":"{server_sha}"}}"#),
    )
    .unwrap();
    let releases = root.join("data/releases");
    fs::create_dir_all(&releases).unwrap();
    std::os::unix::fs::symlink("slot-old", releases.join("current")).unwrap();
    (slot, server_sha)
}

#[test]
fn prepare_pinned_release_reuses_the_older_slot_when_head_has_moved() {
    let root = repository("pinned-release-older");
    let old_revision = git(&root, &["rev-parse", "HEAD"]);
    let (slot, server_sha) = pinned_release_fixture(&root, &old_revision);
    let new_revision = commit_all(&root, "advance HEAD past the release");
    assert_ne!(new_revision, old_revision);
    let marker = root.join("cargo-invoked");
    make_exec(
        &root.join("tools/cargo"),
        &format!(
            "#!/bin/sh\nprintf invoked > '{}'\nexit 1\n",
            marker.display()
        ),
    );
    let environment = env_with_cargo(&root);
    assert_eq!(
        git_revision(&root, &environment).unwrap().as_deref(),
        Some(new_revision.as_str()),
        "the checkout HEAD must have advanced before pinning"
    );

    let runtime = prepare_pinned_release(&root, &server_sha).unwrap();
    let canonical_slot = fs::canonicalize(&slot).unwrap();
    assert_eq!(runtime.server.binary, canonical_slot.join("tofu-server"));
    assert_eq!(runtime.server.sha256, server_sha);
    assert_eq!(
        runtime.source_revision.as_deref(),
        Some(old_revision.as_str())
    );
    assert_eq!(runtime.engine.binary, canonical_slot.join("tofu-engine"));
    assert_eq!(
        runtime
            .sql_authority
            .as_ref()
            .map(|sql| sql.binary.as_path()),
        Some(canonical_slot.join("tofu-sql-authority").as_path())
    );
    assert!(runtime.source_root.is_none());
    assert!(runtime.verify().is_ok());
    assert!(!marker.exists(), "pinned release must never invoke cargo");
    assert!(!root.join("target/tofu-managed-server").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn prepare_pinned_release_fails_closed_on_digest_or_manifest_mismatch() {
    let root = repository("pinned-release-mismatch");
    let revision = git(&root, &["rev-parse", "HEAD"]);
    let (slot, server_sha) = pinned_release_fixture(&root, &revision);
    let marker = root.join("cargo-invoked");
    make_exec(
        &root.join("tools/cargo"),
        &format!(
            "#!/bin/sh\nprintf invoked > '{}'\nexit 1\n",
            marker.display()
        ),
    );

    let wrong = "f".repeat(64);
    let error = prepare_pinned_release(&root, &wrong).unwrap_err();
    assert!(
        error.contains("hashes to") || error.contains(&wrong),
        "{error}"
    );

    // The binary matches expected_sha, but the slot manifest declares another digest.
    fs::write(
        slot.join("manifest.json"),
        format!(r#"{{"sourceRevision":"{revision}","sha256":"{wrong}"}}"#),
    )
    .unwrap();
    let error = prepare_pinned_release(&root, &server_sha).unwrap_err();
    assert!(error.contains("manifest"), "{error}");
    assert!(!marker.exists(), "pinned release must never invoke cargo");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn prepare_pinned_release_fails_closed_when_sibling_binaries_are_missing() {
    let root = repository("pinned-release-siblings");
    let revision = git(&root, &["rev-parse", "HEAD"]);
    let (slot, server_sha) = pinned_release_fixture(&root, &revision);

    fs::remove_file(slot.join("tofu-engine")).unwrap();
    let error = prepare_pinned_release(&root, &server_sha).unwrap_err();
    assert!(
        error.contains(ENGINE_BIN) || error.contains("tofu-engine"),
        "{error}"
    );

    make_exec(
        &slot.join("tofu-engine"),
        "#!/bin/sh\n# pinned old engine\n",
    );
    fs::remove_file(slot.join("tofu-sql-authority")).unwrap();
    let error = prepare_pinned_release(&root, &server_sha).unwrap_err();
    assert!(
        error.contains(SQL_AUTHORITY_BIN) || error.contains("tofu-sql-authority"),
        "{error}"
    );
    let _ = fs::remove_dir_all(root);
}
