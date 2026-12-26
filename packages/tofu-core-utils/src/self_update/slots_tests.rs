use super::*;
use crate::self_update::archive::pack_directory_tar;
use crate::self_update::manifest::{
    ArchiveCompression, ReleaseSigningKeypair, RELEASE_MANIFEST_SCHEMA,
};
use tempfile::TempDir;

fn make_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn build_release_fixture(
    root: &Path,
    version: &str,
    tofu_db_body: &str,
    frontend_js_body: &str,
) -> (
    PathBuf,
    String,
    u64,
    PathBuf,
    String,
    u64,
    BTreeMap<String, BinaryDigest>,
) {
    let tree = root.join(format!("tree-{version}"));
    fs::create_dir_all(tree.join("static/vite/assets")).unwrap();
    fs::create_dir_all(tree.join("contracts")).unwrap();
    fs::write(tree.join("VERSION"), format!("{version}\n")).unwrap();
    fs::write(tree.join("contracts/storage_v2.json"), "{}\n").unwrap();
    fs::write(
        tree.join("static/vite/manifest.json"),
        r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
    )
    .unwrap();
    fs::write(tree.join("static/vite/assets/main.js"), frontend_js_body).unwrap();
    make_executable(
        &tree.join("bin/tofu"),
        &format!("#!/bin/sh\necho tofu {version}\n"),
    );
    make_executable(&tree.join("bin/tofu-server"), "#!/bin/sh\necho server\n");
    make_executable(&tree.join("bin/tofu-db"), tofu_db_body);

    let mut binaries = BTreeMap::new();
    for name in ["tofu", "tofu-server", "tofu-db"] {
        let (sha, size) = sha256_file_with_len(&tree.join("bin").join(name)).unwrap();
        binaries.insert(name.to_owned(), BinaryDigest { sha256: sha, size });
    }

    let full_archive = root.join(format!("tofu-{version}.tar.zst"));
    let (full_sha, full_size) =
        pack_directory_tar(&tree, &full_archive, ArchiveCompression::Zstd).unwrap();

    let fe_tree = root.join(format!("fe-{version}"));
    fs::create_dir_all(fe_tree.join("static/vite/assets")).unwrap();
    fs::write(
        fe_tree.join("static/vite/manifest.json"),
        r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
    )
    .unwrap();
    fs::write(fe_tree.join("static/vite/assets/main.js"), frontend_js_body).unwrap();
    let fe_archive = root.join(format!("tofu-frontend-{version}.tar.zst"));
    let (fe_sha, fe_size) =
        pack_directory_tar(&fe_tree, &fe_archive, ArchiveCompression::Zstd).unwrap();

    (
        full_archive,
        full_sha,
        full_size,
        fe_archive,
        fe_sha,
        fe_size,
        binaries,
    )
}

fn manifest_for(
    version: &str,
    full_file: &str,
    full_sha: &str,
    full_size: u64,
    fe_file: &str,
    fe_sha: &str,
    fe_size: u64,
    binaries: BTreeMap<String, BinaryDigest>,
) -> ReleaseManifest {
    ReleaseManifest {
        schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
        version: version.to_owned(),
        tag: format!("v{version}"),
        channel: ReleaseChannel::Stable,
        published_at: "2026-12-12T05:00:00Z".to_owned(),
        git_commit: None,
        min_supported_version: None,
        rollout_percent: 100,
        notes_url: None,
        mirrors: vec!["file:///tmp/unused".to_owned()],
        components: BTreeMap::from([(
            "frontend".to_owned(),
            ArchiveArtifact {
                file: fe_file.to_owned(),
                sha256: fe_sha.to_owned(),
                size: fe_size,
                compression: ArchiveCompression::Zstd,
                fallback_file: None,
                fallback_sha256: None,
                fallback_size: None,
                fallback_compression: None,
            },
        )]),
        platforms: BTreeMap::from([(
            "linux-x86_64-musl".to_owned(),
            PlatformArtifact {
                file: full_file.to_owned(),
                sha256: full_sha.to_owned(),
                size: full_size,
                compression: ArchiveCompression::Zstd,
                fallback_file: None,
                fallback_sha256: None,
                fallback_size: None,
                fallback_compression: None,
                min_glibc: None,
                binaries,
            },
        )]),
    }
}

#[test]
fn full_install_delta_frontend_upgrade_storage_backup_and_rollback_cycle() {
    let tmp = TempDir::new().unwrap();
    let install_root = tmp.path().join("install");
    let store = ReleaseSlotStore::new(&install_root);
    let host = HostPlatform {
        os: "linux".into(),
        arch: "x86_64".into(),
        is_musl: false,
        glibc_version: Some((2, 35)),
    };
    let key = ReleaseSigningKeypair::generate().unwrap();

    // Seed existing TofuDB data that must never be destroyed across updates.
    fs::create_dir_all(install_root.join("data/tofudb-authority")).unwrap();
    fs::write(install_root.join("data/tofudb-authority/CONTROL"), b"db-v1").unwrap();

    // 1. Initial full release 0.20.0.
    let (a1, s1, sz1, _fe1, fes1, fesz1, bins1) = build_release_fixture(
        tmp.path(),
        "0.20.0",
        "#!/bin/sh\necho db-1\n",
        "console.log('ui-1');",
    );
    let m1 = manifest_for(
        "0.20.0",
        "tofu-0.20.0.tar.zst",
        &s1,
        sz1,
        "tofu-frontend-0.20.0.tar.zst",
        &fes1,
        fesz1,
        bins1.clone(),
    );
    let _lock = store.lock_exclusive().unwrap();
    let slot1 = store
        .stage_full_release_from_archive(
            &m1,
            "linux-x86_64-musl",
            &m1.platforms["linux-x86_64-musl"],
            &a1,
            &s1,
            ArchiveCompression::Zstd,
            Some(&key.key_id()),
            true,
        )
        .unwrap();
    assert!(slot1.join("bin/tofu").is_file());
    let st1 = store.activate_slot("0.20.0").unwrap();
    assert_eq!(st1.active_version.as_deref(), Some("0.20.0"));
    assert!(install_root.join("bin/tofu").exists());

    // 2. Frontend-only release 0.20.1 (identical binaries, changed frontend).
    let (_a2, s2, sz2, fe2, fes2, fesz2, _bins2) = build_release_fixture(
        tmp.path(),
        "0.20.1",
        "#!/bin/sh\necho db-1\n",
        "console.log('ui-2');",
    );
    let m2 = manifest_for(
        "0.20.1",
        "tofu-0.20.1.tar.zst",
        &s2,
        sz2,
        "tofu-frontend-0.20.1.tar.zst",
        &fes2,
        fesz2,
        bins1,
    );
    let plan2 = store
        .plan_update(&m2, &host, "0.20.0", &st1.machine_id, false, false)
        .unwrap();
    assert_eq!(plan2.strategy_name(), "frontend_only");
    assert!(!plan2.requires_restart());
    let base_slot = match plan2 {
        UpdatePlan::FrontendOnly { base_slot, .. } => base_slot,
        other => panic!("expected FrontendOnly, got {other:?}"),
    };
    store
        .stage_frontend_only_from_archive(
            &m2,
            "linux-x86_64-musl",
            &base_slot,
            &fe2,
            &fes2,
            ArchiveCompression::Zstd,
            Some(&key.key_id()),
        )
        .unwrap();
    let st2 = store.activate_slot("0.20.1").unwrap();
    assert_eq!(st2.active_version.as_deref(), Some("0.20.1"));
    assert_eq!(st2.previous_version.as_deref(), Some("0.20.0"));
    assert_eq!(
        fs::read_to_string(
            store
                .active_slot_dir()
                .unwrap()
                .join("static/vite/assets/main.js")
        )
        .unwrap(),
        "console.log('ui-2');"
    );

    // 3. Full release 0.21.0 with changed tofu-db -> triggers storage backup + rollback test.
    let (a3, s3, sz3, _fe3, fes3, fesz3, bins3) = build_release_fixture(
        tmp.path(),
        "0.21.0",
        "#!/bin/sh\necho db-2\n",
        "console.log('ui-3');",
    );
    let m3 = manifest_for(
        "0.21.0",
        "tofu-0.21.0.tar.zst",
        &s3,
        sz3,
        "tofu-frontend-0.21.0.tar.zst",
        &fes3,
        fesz3,
        bins3,
    );
    let plan3 = store
        .plan_update(&m3, &host, "0.20.1", &st2.machine_id, false, false)
        .unwrap();
    match &plan3 {
        UpdatePlan::FullRelease {
            storage_engine_changed,
            ..
        } => assert!(storage_engine_changed),
        other => panic!("expected FullRelease, got {other:?}"),
    }
    let backup = store
        .backup_tofudb_before_upgrade("0.20.1", "0.21.0")
        .unwrap()
        .expect("backup created");
    assert_eq!(fs::read(backup.join("CONTROL")).unwrap(), b"db-v1");

    store
        .stage_full_release_from_archive(
            &m3,
            "linux-x86_64-musl",
            &m3.platforms["linux-x86_64-musl"],
            &a3,
            &s3,
            ArchiveCompression::Zstd,
            Some(&key.key_id()),
            true,
        )
        .unwrap();
    let st3 = store.activate_slot("0.21.0").unwrap();
    assert_eq!(st3.active_version.as_deref(), Some("0.21.0"));
    assert_eq!(st3.previous_version.as_deref(), Some("0.20.1"));

    // Simulate post-activation health failure -> instant rollback to 0.20.1.
    let rolled = store.rollback_to_previous("health probe timeout").unwrap();
    assert_eq!(rolled.active_version.as_deref(), Some("0.20.1"));
    assert_eq!(
        rolled.last_rollback.as_ref().unwrap().from_version,
        "0.21.0"
    );
    assert_eq!(
        fs::read_to_string(store.active_slot_dir().unwrap().join("VERSION")).unwrap(),
        "0.20.1\n"
    );
    // Persistent user data stays untouched throughout.
    assert_eq!(
        fs::read(install_root.join("data/tofudb-authority/CONTROL")).unwrap(),
        b"db-v1"
    );
}

#[test]
fn corrupt_binary_or_missing_vite_asset_fails_preflight_without_touching_current() {
    let tmp = TempDir::new().unwrap();
    let install_root = tmp.path().join("install");
    let store = ReleaseSlotStore::new(&install_root);

    let bad_tree = tmp.path().join("bad-tree");
    fs::create_dir_all(bad_tree.join("static/vite")).unwrap();
    fs::write(bad_tree.join("VERSION"), "0.99.0\n").unwrap();
    fs::write(
        bad_tree.join("static/vite/manifest.json"),
        r#"{"frontend/src/main.ts":{"file":"assets/missing.js","isEntry":true}}"#,
    )
    .unwrap();
    make_executable(&bad_tree.join("bin/tofu"), "#!/bin/sh\nexit 1\n");
    make_executable(&bad_tree.join("bin/tofu-server"), "#!/bin/sh\nexit 0\n");
    make_executable(&bad_tree.join("bin/tofu-db"), "#!/bin/sh\nexit 0\n");

    let archive = tmp.path().join("bad.tar.zst");
    let (sha, size) = pack_directory_tar(&bad_tree, &archive, ArchiveCompression::Zstd).unwrap();
    let m = manifest_for(
        "0.99.0",
        "bad.tar.zst",
        &sha,
        size,
        "fe.tar.zst",
        &"f".repeat(64),
        10,
        BTreeMap::new(),
    );
    let err = store
        .stage_full_release_from_archive(
            &m,
            "linux-x86_64-musl",
            &m.platforms["linux-x86_64-musl"],
            &archive,
            &sha,
            ArchiveCompression::Zstd,
            None,
            true,
        )
        .unwrap_err();
    assert!(matches!(err, ReleaseError::Slot(_)));
    assert!(store.active_slot_dir().is_none());
    assert!(store.installed_versions().is_empty());
}

#[test]
fn frontend_only_delta_works_without_slot_metadata_and_never_mutates_base_index() {
    let tmp = TempDir::new().unwrap();
    let install_root = tmp.path().join("install");
    let store = ReleaseSlotStore::new(&install_root);
    let host = HostPlatform {
        os: "linux".into(),
        arch: "x86_64".into(),
        is_musl: false,
        glibc_version: Some((2, 35)),
    };

    let (a1, s1, sz1, _fe1, fes1, fesz1, bins1) = build_release_fixture(
        tmp.path(),
        "0.30.0",
        "#!/bin/sh\necho db-1\n",
        "console.log('ui-1');",
    );
    let m1 = manifest_for(
        "0.30.0",
        "tofu-0.30.0.tar.zst",
        &s1,
        sz1,
        "tofu-frontend-0.30.0.tar.zst",
        &fes1,
        fesz1,
        bins1.clone(),
    );
    store
        .stage_full_release_from_archive(
            &m1,
            "linux-x86_64-musl",
            &m1.platforms["linux-x86_64-musl"],
            &a1,
            &s1,
            ArchiveCompression::Zstd,
            None,
            true,
        )
        .unwrap();
    let st1 = store.activate_slot("0.30.0").unwrap();
    let slot1 = store.slot_dir("0.30.0").unwrap();
    fs::write(slot1.join("index.html"), "<html>v0.30.0</html>").unwrap();
    // Remove release-slot.json to simulate a legacy/manual slot without metadata.
    fs::remove_file(slot1.join(RELEASE_SLOT_FILE)).unwrap();

    let fe_tree = tmp.path().join("fe-v2");
    fs::create_dir_all(fe_tree.join("static/vite/assets")).unwrap();
    fs::write(
        fe_tree.join("static/vite/manifest.json"),
        r#"{"frontend/src/main.ts":{"file":"assets/app-v2.js","isEntry":true}}"#,
    )
    .unwrap();
    fs::write(fe_tree.join("static/vite/assets/app-v2.js"), "/* ui-v2 */").unwrap();
    fs::write(fe_tree.join("index.html"), "<html>v0.30.1-delta</html>").unwrap();
    let fe_archive = tmp.path().join("fe2.tar.zst");
    let (fe_sha, fe_sz) =
        pack_directory_tar(&fe_tree, &fe_archive, ArchiveCompression::Zstd).unwrap();

    let m2 = manifest_for(
        "0.30.1",
        "unused-v2.tar.zst",
        &"2".repeat(64),
        999,
        "fe2.tar.zst",
        &fe_sha,
        fe_sz,
        bins1,
    );
    let plan = store
        .plan_update(&m2, &host, "0.30.0", &st1.machine_id, false, false)
        .unwrap();
    let UpdatePlan::FrontendOnly {
        base_slot,
        platform_key,
        ..
    } = plan
    else {
        panic!("expected FrontendOnly fallback via on-disk binary digest hashing, got {plan:?}");
    };

    store
        .stage_frontend_only_from_archive(
            &m2,
            &platform_key,
            &base_slot,
            &fe_archive,
            &fe_sha,
            ArchiveCompression::Zstd,
            None,
        )
        .unwrap();
    store.activate_slot("0.30.1").unwrap();

    assert_eq!(
        fs::read_to_string(install_root.join("index.html")).unwrap(),
        "<html>v0.30.1-delta</html>"
    );
    // Base slot index.html must remain completely untouched for clean rollback!
    assert_eq!(
        fs::read_to_string(slot1.join("index.html")).unwrap(),
        "<html>v0.30.0</html>"
    );
}

#[cfg(unix)]
#[test]
fn bounded_probe_command_drains_caps_kills_and_closes_stdin() {
    let cap = crate::network_auth::sync_http::MAX_HEADER_BYTES;

    // 1. `cat` gets immediate EOF on stdin even if caller asked for `Stdio::piped()`.
    let mut cat_cmd = Command::new("/bin/sh");
    cat_cmd.args(["-c", "cat"]).stdin(Stdio::piped());
    let cat_out = run_bounded_probe_command(&mut cat_cmd, Duration::from_secs(2))
        .expect("cat must receive immediate EOF on stdin");
    assert!(cat_out.status.success());
    assert!(cat_out.stdout.is_empty());
    assert!(cat_out.stderr.is_empty());

    // 2. Child emitting >256 KiB on both stdout and stderr neither deadlocks nor exceeds cap.
    let mut chatty = Command::new("/bin/sh");
    chatty.args([
        "-c",
        "dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'o'; \
         dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'e' >&2",
    ]);
    let chatty_out = run_bounded_probe_command(&mut chatty, Duration::from_secs(10))
        .expect("chatty probe must not deadlock");
    assert!(chatty_out.status.success());
    assert_eq!(chatty_out.stdout.len(), cap);
    assert_eq!(chatty_out.stderr.len(), cap);
    assert!(chatty_out.stdout.iter().all(|&b| b == b'o'));
    assert!(chatty_out.stderr.iter().all(|&b| b == b'e'));

    // 3. Failing `run_bounded_version_probe` emitting >256 KiB does not deadlock and caps stderr.
    let tmp = TempDir::new().unwrap();
    let noisy_bin = tmp.path().join("noisy-tofu");
    make_executable(
        &noisy_bin,
        "#!/bin/sh\n\
         dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'o'\n\
         dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'e' >&2\n\
         exit 1\n",
    );
    let probe_err = run_bounded_version_probe(&noisy_bin, tmp.path())
        .expect_err("non-zero version probe must fail");
    let msg = probe_err.to_string();
    assert!(
        msg.contains("exited") && msg.len() <= cap + 256,
        "unexpected version probe error length {}: {}",
        msg.len(),
        &msg[..msg.len().min(120)]
    );

    // 4. Hung child (including a leaked grandchild holding pipe fds) is killed promptly.
    let mut hung = Command::new("/bin/sh");
    hung.args(["-c", "sleep 5 & sleep 5"]);
    let start = Instant::now();
    let err = run_bounded_probe_command(&mut hung, Duration::from_millis(100))
        .expect_err("hung child must time out");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "hung child/grandchild blocked timeout return for {:?}",
        start.elapsed()
    );

    // 4b. Normal-exit child leaving a leaked grandchild holding pipe fds stays bounded by timeout.
    let mut leaked = Command::new("/bin/sh");
    leaked.args(["-c", "sleep 5 & exit 0"]);
    let leaked_start = Instant::now();
    let leaked_out = run_bounded_probe_command(&mut leaked, Duration::from_millis(100))
        .expect("exited child with leaked grandchild must still return");
    assert!(leaked_out.status.success());
    assert!(
        leaked_start.elapsed() < Duration::from_secs(3),
        "leaked grandchild blocked pipe drain for {:?}",
        leaked_start.elapsed()
    );

    // 5. Overflowing timeout is rejected without panicking.
    let mut noop = Command::new("/bin/sh");
    noop.args(["-c", "true"]);
    let overflow_err = run_bounded_probe_command(&mut noop, Duration::MAX)
        .expect_err("Duration::MAX timeout must be rejected");
    assert_eq!(overflow_err.kind(), io::ErrorKind::InvalidInput);
}

#[cfg(unix)]
#[test]
fn w32_slots_reject_symlinks_fifos_and_oversized_metadata() {
    use crate::json_store::{test_make_fifo, test_run_nonblocking};
    use std::os::unix::fs::symlink;
    use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

    let tmp = TempDir::new().unwrap();
    let oversize = (MAX_FRAME_BODY_BYTES + 1) as u64;
    let make_sparse = |p: &Path| {
        File::create(p).unwrap().set_len(oversize).unwrap();
    };

    // 1 & 2. load_or_init_state and active_slot_dir.
    let root = tmp.path().join("install");
    fs::create_dir_all(root.join("releases/1.2.3")).unwrap();
    let store = ReleaseSlotStore::new(&root);
    let mut valid_state = ReleaseInstallState::fresh();
    valid_state.machine_id = "victim-machine".into();
    valid_state.active_version = Some("1.2.3".into());
    let state_target = tmp.path().join("state-target.json");
    fs::write(&state_target, serde_json::to_vec(&valid_state).unwrap()).unwrap();
    symlink(&state_target, store.state_path()).unwrap();
    assert!(matches!(
        store.load_or_init_state(),
        Err(ReleaseError::Io(_))
    ));
    assert_eq!(store.active_slot_dir(), None);

    fs::remove_file(store.state_path()).unwrap();
    let state_fifo = store.state_path();
    test_make_fifo(&state_fifo);
    let root_bg = root.clone();
    let fifo_res = test_run_nonblocking(&state_fifo, "load_or_init_state", move || {
        let s = ReleaseSlotStore::new(&root_bg);
        (s.load_or_init_state(), s.active_slot_dir())
    });
    assert!(matches!(fifo_res.0, Err(ReleaseError::Io(_))));
    assert_eq!(fifo_res.1, None);

    fs::remove_file(store.state_path()).unwrap();
    make_sparse(&store.state_path());
    match store.load_or_init_state() {
        Err(ReleaseError::Io(msg)) => assert!(msg.contains("exceeds maximum size"), "{msg}"),
        other => panic!("expected oversize Io error, got {other:?}"),
    }
    let mut big_state = serde_json::to_vec(&valid_state).unwrap();
    let suffix = big_state.pop().unwrap();
    big_state.resize(MAX_FRAME_BODY_BYTES, b' ');
    big_state.push(suffix);
    fs::write(store.state_path(), &big_state).unwrap();
    assert_eq!(store.active_slot_dir(), None);

    // 3. preflight_slot VERSION.
    let slot = tmp.path().join("slot");
    fs::create_dir(&slot).unwrap();
    let ver_target = tmp.path().join("ver-target");
    fs::write(&ver_target, "1.2.3\n").unwrap();
    symlink(&ver_target, slot.join("VERSION")).unwrap();
    match preflight_slot(&slot, "1.2.3", false) {
        Err(ReleaseError::Slot(msg)) => assert!(msg.contains("VERSION"), "{msg}"),
        other => panic!("expected VERSION rejection, got {other:?}"),
    }
    fs::remove_file(slot.join("VERSION")).unwrap();
    let ver_fifo = slot.join("VERSION");
    test_make_fifo(&ver_fifo);
    let slot_bg = slot.clone();
    let ver_res = test_run_nonblocking(&ver_fifo, "preflight_slot VERSION", move || {
        preflight_slot(&slot_bg, "1.2.3", false)
    });
    assert!(matches!(ver_res, Err(ReleaseError::Slot(m)) if m.contains("VERSION")));
    fs::remove_file(&ver_fifo).unwrap();
    make_sparse(&slot.join("VERSION"));
    match preflight_slot(&slot, "1.2.3", false) {
        Err(ReleaseError::Slot(msg)) => {
            assert!(msg.contains("exceeds maximum size"), "{msg}");
        }
        other => panic!("expected oversize VERSION error, got {other:?}"),
    }

    // 4. validate_packaged_vite_manifest.
    let vite_dir = slot.join("static/vite");
    fs::create_dir_all(vite_dir.join("assets")).unwrap();
    fs::write(vite_dir.join("assets/main.js"), "ok").unwrap();
    let manifest_target = tmp.path().join("manifest-target.json");
    fs::write(
        &manifest_target,
        r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
    )
    .unwrap();
    let manifest_path = vite_dir.join("manifest.json");
    symlink(&manifest_target, &manifest_path).unwrap();
    assert!(validate_packaged_vite_manifest(&slot).is_err());
    fs::remove_file(&manifest_path).unwrap();
    test_make_fifo(&manifest_path);
    let slot_bg = slot.clone();
    let man_res = test_run_nonblocking(
        &manifest_path,
        "validate_packaged_vite_manifest",
        move || validate_packaged_vite_manifest(&slot_bg),
    );
    assert!(man_res.is_err());
    fs::remove_file(&manifest_path).unwrap();
    make_sparse(&manifest_path);
    match validate_packaged_vite_manifest(&slot) {
        Err(ReleaseError::Slot(msg)) => {
            assert!(msg.contains("exceeds maximum size"), "{msg}");
        }
        other => panic!("expected oversize manifest error, got {other:?}"),
    }

    // 5. read_slot_metadata.
    let meta = ReleaseSlotMetadata {
        schema: RELEASE_SLOT_SCHEMA.into(),
        version: "1.2.3".into(),
        tag: "v1.2.3".into(),
        channel: ReleaseChannel::Stable,
        platform: "linux-x86_64".into(),
        git_commit: None,
        frontend_sha256: None,
        verified_key_id: None,
        installed_at_unix: 1,
        binaries: BTreeMap::new(),
    };
    let meta_target = tmp.path().join("meta-target.json");
    fs::write(&meta_target, serde_json::to_vec(&meta).unwrap()).unwrap();
    let meta_path = slot.join(RELEASE_SLOT_FILE);
    symlink(&meta_target, &meta_path).unwrap();
    assert!(matches!(
        read_slot_metadata(&slot),
        Err(ReleaseError::Io(_))
    ));
    fs::remove_file(&meta_path).unwrap();
    test_make_fifo(&meta_path);
    let slot_bg = slot.clone();
    let meta_res = test_run_nonblocking(&meta_path, "read_slot_metadata", move || {
        read_slot_metadata(&slot_bg)
    });
    assert!(matches!(meta_res, Err(ReleaseError::Io(_))));
    fs::remove_file(&meta_path).unwrap();
    make_sparse(&meta_path);
    match read_slot_metadata(&slot) {
        Err(ReleaseError::Io(msg)) => assert!(msg.contains("exceeds maximum size"), "{msg}"),
        other => panic!("expected oversize metadata error, got {other:?}"),
    }

    // 6. write_file_atomic refuses symlink targets.
    let victim = tmp.path().join("victim");
    fs::write(&victim, b"keep").unwrap();
    let write_link = tmp.path().join("write-link");
    symlink(&victim, &write_link).unwrap();
    assert!(matches!(
        write_file_atomic(&write_link, b"clobber"),
        Err(ReleaseError::Io(_))
    ));
    assert!(fs::symlink_metadata(&write_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&victim).unwrap(), b"keep");
}
