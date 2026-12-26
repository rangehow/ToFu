use super::*;
use serde_json::Map;
use tofu_contracts::generated_media_generation::{
    MediaExecutionProtocol, MediaProviderAdapter, MediaQuotaStatus, SubscriptionSource,
    SubscriptionSourceKind,
};

fn sample_job(owner: i64, id: &str, modality: MediaModality) -> MediaGenerationJob {
    MediaGenerationJob {
        generation_id: id.into(),
        owner_user_id: owner,
        tenant_id: "default".into(),
        conversation_id: Some("conv-1".into()),
        modality,
        status: MediaGenerationStatus::Queued,
        progress_percent: Some(0),
        stage_message: Some("Queued".into()),
        prompt: "warm ceramic teacup in morning light".into(),
        model_id: "gpt-image-2".into(),
        creator_id: "openai".into(),
        wire_model_id: "gpt-image-2".into(),
        provider_id: "openai".into(),
        provider_name: "OpenAI".into(),
        provider_adapter: MediaProviderAdapter::Openai,
        execution_protocol: MediaExecutionProtocol::Sync,
        subscription_source: SubscriptionSource {
            source_kind: SubscriptionSourceKind::ApiKey,
            provider_id: "openai".into(),
            provider_name: "OpenAI".into(),
            subscription_id: None,
            credential_id: Some("cred-1".into()),
            account_id: None,
            account_alias: None,
            channel_tier: 2,
            quota_status: MediaQuotaStatus::Ok,
            quota_remaining_percent: None,
            overflow_available: false,
            unlocked_modalities: vec![MediaModality::Image],
        },
        params: Map::new(),
        input_refs: Vec::new(),
        provider_task_id: None,
        assets: Vec::new(),
        revised_prompt: None,
        response_text: None,
        pricing_estimate: None,
        actual_cost_usd: None,
        currency: Some("USD".into()),
        error: None,
        error_code: None,
        created_at_ms: 1000,
        updated_at_ms: 1000,
        started_at_ms: None,
        finished_at_ms: None,
    }
}

#[test]
fn state_machine_enforces_lifecycle_and_terminal_fencing() {
    let mut job = sample_job(7, "mgen_1", MediaModality::Video);
    transition_job(
        &mut job,
        MediaGenerationStatus::Submitting,
        Some(10),
        None,
        1100,
    )
    .unwrap();
    assert_eq!(job.started_at_ms, Some(1100));
    transition_job(
        &mut job,
        MediaGenerationStatus::Rendering,
        Some(45),
        Some("Rendering frames".into()),
        1200,
    )
    .unwrap();
    transition_job(
        &mut job,
        MediaGenerationStatus::Rendering,
        Some(75),
        None,
        1300,
    )
    .unwrap();
    transition_job(
        &mut job,
        MediaGenerationStatus::Downloading,
        Some(90),
        None,
        1400,
    )
    .unwrap();
    transition_job(&mut job, MediaGenerationStatus::Ready, None, None, 1500).unwrap();
    assert_eq!(job.progress_percent, Some(100));
    assert_eq!(job.finished_at_ms, Some(1500));

    // Terminal fence rejects post-ready mutations.
    assert!(transition_job(&mut job, MediaGenerationStatus::Cancelled, None, None, 1600).is_err());
    assert!(transition_job(&mut job, MediaGenerationStatus::Failed, None, None, 1600).is_err());
}

#[test]
fn store_persists_jobs_assets_owner_isolation_and_recovery() {
    let tmp =
        std::env::temp_dir().join(format!("tofu_media_gen_store_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let store = GenerationStore::open(&tmp);

    let mut job1 = sample_job(42, "mgen_rec_1", MediaModality::Video);
    transition_job(
        &mut job1,
        MediaGenerationStatus::Submitting,
        Some(15),
        None,
        2000,
    )
    .unwrap();
    job1.provider_task_id = Some("upstream_task_99".into());
    transition_job(
        &mut job1,
        MediaGenerationStatus::Rendering,
        Some(40),
        None,
        2100,
    )
    .unwrap();
    store.save_job(&job1).unwrap();

    let job2 = sample_job(42, "mgen_orphan_2", MediaModality::Music);
    store.save_job(&job2).unwrap();

    // Owner isolation: owner 99 cannot see owner 42's job.
    assert!(store.get_job(99, "mgen_rec_1").unwrap().is_none());
    assert!(store.get_job(42, "mgen_rec_1").unwrap().is_some());

    // PNG magic + IHDR dimensions (16x8)
    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    fake_png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
    fake_png.extend_from_slice(&16u32.to_be_bytes());
    fake_png.extend_from_slice(&8u32.to_be_bytes());
    let asset = store
        .save_asset(
            42,
            "mgen_rec_1",
            MediaModality::Image,
            &fake_png,
            None,
            None,
            2200,
        )
        .unwrap();
    assert_eq!(asset.mime_type, "image/png");
    assert_eq!(asset.width, Some(16));
    assert_eq!(asset.height, Some(8));
    assert!(store.read_asset(99, &asset.asset_id).unwrap().is_none());
    let (loaded, blob) = store.read_asset(42, &asset.asset_id).unwrap().unwrap();
    assert_eq!(loaded.sha256, asset.sha256);
    assert_eq!(fs::read(blob).unwrap(), fake_png);

    // Recovery returns the job with provider_task_id and fails the unsubmitted orphan.
    let resumable = store.recover_inflight_jobs(3000).unwrap();
    assert_eq!(resumable.len(), 1);
    assert_eq!(resumable[0].generation_id, "mgen_rec_1");
    let orphan = store.get_job(42, "mgen_orphan_2").unwrap().unwrap();
    assert_eq!(orphan.status, MediaGenerationStatus::Failed);
    assert_eq!(
        orphan.error_code.as_deref(),
        Some("interrupted_before_submit")
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn commit_job_fences_terminal_transition_to_single_winner() {
    let tmp = std::env::temp_dir().join(format!(
        "tofu_media_gen_fence_test_{}_{}",
        std::process::id(),
        next_generation_id(1)
    ));
    let _ = fs::remove_dir_all(&tmp);
    let store = GenerationStore::open(&tmp);

    let mut job = sample_job(11, "mgen_fence_1", MediaModality::Video);
    transition_job(
        &mut job,
        MediaGenerationStatus::Submitting,
        Some(10),
        None,
        1000,
    )
    .unwrap();
    let non_term = store.commit_job(&job).unwrap();
    assert!(!non_term.transitioned_to_terminal);

    let first = store
        .update_job_if_non_terminal(11, "mgen_fence_1", |j| {
            let _ = transition_job(j, MediaGenerationStatus::Cancelled, Some(10), None, 1100);
        })
        .unwrap()
        .unwrap();
    assert!(first.transitioned_to_terminal);
    assert_eq!(first.job.status, MediaGenerationStatus::Cancelled);

    // Concurrent/late Ready commit cannot overwrite Cancelled or win settlement twice.
    let mut stale_ready = job.clone();
    transition_job(
        &mut stale_ready,
        MediaGenerationStatus::Ready,
        None,
        None,
        1200,
    )
    .unwrap();
    let second = store.commit_job(&stale_ready).unwrap();
    assert!(!second.transitioned_to_terminal);
    assert_eq!(second.job.status, MediaGenerationStatus::Cancelled);

    // Second cancel also reports transitioned_to_terminal = false.
    let third = store
        .update_job_if_non_terminal(11, "mgen_fence_1", |j| {
            let _ = transition_job(j, MediaGenerationStatus::Cancelled, Some(10), None, 1300);
        })
        .unwrap()
        .unwrap();
    assert!(!third.transitioned_to_terminal);
    assert_eq!(third.job.status, MediaGenerationStatus::Cancelled);

    let _ = fs::remove_dir_all(&tmp);
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "tofu_media_gen_{label}_{}_{}",
            std::process::id(),
            next_generation_id(1)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn save_sample_png(store: &GenerationStore, owner: i64, gen_id: &str) -> MediaAsset {
    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    fake_png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
    fake_png.extend_from_slice(&4u32.to_be_bytes());
    fake_png.extend_from_slice(&4u32.to_be_bytes());
    store
        .save_asset(
            owner,
            gen_id,
            MediaModality::Image,
            &fake_png,
            Some("image/png"),
            None,
            5000,
        )
        .unwrap()
}

#[cfg(unix)]
fn create_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("invoke mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[cfg(unix)]
#[test]
fn read_asset_rejects_symlinked_meta_blob_and_dir() {
    use std::os::unix::fs::symlink;

    let tmp = TestDir::new("asset_symlink");
    let outside = TestDir::new("asset_symlink_outside");
    let store = GenerationStore::open(tmp.path());
    let asset = save_sample_png(&store, 7, "mgen_sym_1");
    let assets_dir = store.assets_dir(7);
    let meta_path = assets_dir.join(format!("{}.meta.json", asset.asset_id));
    let blob_path = assets_dir.join(&asset.filename);

    let outside_blob = outside.path().join("secret.png");
    fs::write(&outside_blob, b"secret-blob").unwrap();
    let outside_meta = outside.path().join("secret.meta.json");
    fs::copy(&meta_path, &outside_meta).unwrap();

    // Symlinked blob.
    fs::remove_file(&blob_path).unwrap();
    symlink(&outside_blob, &blob_path).unwrap();
    let err = store
        .read_asset(7, &asset.asset_id)
        .expect_err("symlinked blob must be rejected");
    assert!(
        err.to_string().contains("symlink"),
        "unexpected blob symlink err: {err}"
    );

    // Restore real blob, replace .meta.json with symlink.
    fs::remove_file(&blob_path).unwrap();
    fs::write(&blob_path, b"real").unwrap();
    fs::remove_file(&meta_path).unwrap();
    symlink(&outside_meta, &meta_path).unwrap();
    let err = store
        .read_asset(7, &asset.asset_id)
        .expect_err("symlinked .meta.json must be rejected");
    assert!(
        err.to_string().contains("symlink"),
        "unexpected meta symlink err: {err}"
    );

    // Symlinked assets directory.
    let outside_assets = outside.path().join("assets");
    fs::create_dir_all(&outside_assets).unwrap();
    fs::copy(
        &outside_meta,
        outside_assets.join(format!("{}.meta.json", asset.asset_id)),
    )
    .unwrap();
    fs::write(outside_assets.join(&asset.filename), b"real").unwrap();
    fs::remove_dir_all(&assets_dir).unwrap();
    symlink(&outside_assets, &assets_dir).unwrap();
    let err = store
        .read_asset(7, &asset.asset_id)
        .expect_err("symlinked assets_dir must be rejected");
    assert!(
        err.to_string().contains("symlink"),
        "unexpected assets_dir symlink err: {err}"
    );

    // Symlinked owner directory.
    let outside_owner = outside.path().join("owner_7");
    fs::create_dir_all(outside_owner.join("assets")).unwrap();
    fs::copy(
        &outside_meta,
        outside_owner
            .join("assets")
            .join(format!("{}.meta.json", asset.asset_id)),
    )
    .unwrap();
    fs::write(outside_owner.join("assets").join(&asset.filename), b"real").unwrap();
    let owner_dir = store.owner_dir(7);
    fs::remove_dir_all(&owner_dir).unwrap();
    symlink(&outside_owner, &owner_dir).unwrap();
    let err = store
        .read_asset(7, &asset.asset_id)
        .expect_err("symlinked owner_dir must be rejected");
    assert!(
        err.to_string().contains("symlink"),
        "unexpected owner_dir symlink err: {err}"
    );
}

#[cfg(unix)]
#[test]
fn read_asset_rejects_fifo_without_blocking() {
    let tmp = TestDir::new("asset_fifo");
    let store = GenerationStore::open(tmp.path());
    let asset = save_sample_png(&store, 7, "mgen_fifo_1");
    let assets_dir = store.assets_dir(7);
    let meta_path = assets_dir.join(format!("{}.meta.json", asset.asset_id));
    let blob_path = assets_dir.join(&asset.filename);

    // FIFO at blob.
    fs::remove_file(&blob_path).unwrap();
    create_fifo(&blob_path);
    let err = store
        .read_asset(7, &asset.asset_id)
        .expect_err("FIFO blob must be rejected");
    assert!(
        err.to_string().contains("regular"),
        "unexpected blob FIFO err: {err}"
    );

    // FIFO at .meta.json.
    fs::remove_file(&meta_path).unwrap();
    create_fifo(&meta_path);
    let err = store
        .read_asset(7, &asset.asset_id)
        .expect_err("FIFO .meta.json must be rejected");
    assert!(
        err.to_string().contains("regular"),
        "unexpected meta FIFO err: {err}"
    );
}

#[test]
fn read_asset_rejects_filename_traversal_and_identity_mismatch() {
    let tmp = TestDir::new("asset_traversal");
    let store = GenerationStore::open(tmp.path());
    let asset = save_sample_png(&store, 7, "mgen_trav_1");
    let owner_dir = store.owner_dir(7);
    let assets_dir = store.assets_dir(7);
    let meta_path = assets_dir.join(format!("{}.meta.json", asset.asset_id));

    fs::write(owner_dir.join("escape.png"), b"escape").unwrap();
    let sub = assets_dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("file.png"), b"nested").unwrap();
    let abs_target = tmp.path().join("abs.png");
    fs::write(&abs_target, b"abs").unwrap();

    let bad_names = [
        "../escape.png",
        "/etc/passwd",
        abs_target.to_str().unwrap(),
        "sub/file.png",
        "sub\\file.png",
        ".",
        "..",
        "",
        "bad\0.png",
        "./escape.png",
        "sub/",
    ];
    for bad in bad_names {
        let mut tampered = asset.clone();
        tampered.filename = bad.to_owned();
        fs::write(&meta_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let res = store.read_asset(7, &asset.asset_id);
        assert!(
            res.is_err(),
            "expected Err for traversed filename {bad:?}, got {res:?}"
        );
    }

    // Mismatched asset_id.
    let mut wrong_id = asset.clone();
    wrong_id.asset_id = "masset_other".to_owned();
    fs::write(&meta_path, serde_json::to_vec(&wrong_id).unwrap()).unwrap();
    assert!(
        store.read_asset(7, &asset.asset_id).is_err(),
        "mismatched asset_id must be rejected"
    );

    // Mismatched owner_user_id.
    let mut wrong_owner = asset.clone();
    wrong_owner.owner_user_id = 999;
    fs::write(&meta_path, serde_json::to_vec(&wrong_owner).unwrap()).unwrap();
    assert!(
        store.read_asset(7, &asset.asset_id).unwrap().is_none(),
        "mismatched owner_user_id must be rejected"
    );
}

#[test]
fn read_asset_rejects_oversized_sparse_metadata() {
    let tmp = TestDir::new("asset_oversize");
    let store = GenerationStore::open(tmp.path());
    let assets_dir = store.assets_dir(7);
    fs::create_dir_all(&assets_dir).unwrap();
    let meta_path = assets_dir.join("masset_huge.meta.json");
    let file = fs::File::create(&meta_path).unwrap();
    file.set_len((tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64) + 1)
        .unwrap();
    drop(file);

    let err = store
        .read_asset(7, "masset_huge")
        .expect_err("oversized sparse .meta.json must be rejected");
    assert!(
        err.to_string().contains("exceeds"),
        "unexpected oversize meta err: {err}"
    );

    // Exact boundary passes, boundary + 1 fails.
    let handle = DirHandle::open(&assets_dir).unwrap();
    fs::write(assets_dir.join("exact.txt"), b"1234").unwrap();
    assert_eq!(
        handle
            .read_regular_bounded_if_exists("exact.txt", 4)
            .unwrap()
            .as_deref(),
        Some(b"1234".as_slice())
    );
    let err = handle
        .read_regular_bounded_if_exists("exact.txt", 3)
        .expect_err("file over bound must fail");
    assert!(err.to_string().contains("exceeds"));
}

#[cfg(unix)]
#[test]
fn lock_owner_jobs_rejects_symlink_and_fifo_and_atomic_write_cleans_temp() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let tmp = TestDir::new("lock_nofollow");
    let outside = TestDir::new("lock_outside");
    let store = GenerationStore::open(tmp.path());
    let jobs_dir = store.jobs_dir(7);
    fs::create_dir_all(&jobs_dir).unwrap();
    let lock_path = jobs_dir.join(".jobs.lock");
    let dangling_target = outside.path().join("must_not_exist");
    symlink(&dangling_target, &lock_path).unwrap();

    let err = store
        .lock_owner_jobs(7)
        .expect_err("symlinked .jobs.lock must be rejected");
    assert!(
        err.to_string().contains("symlink"),
        "unexpected lock symlink err: {err}"
    );
    assert!(
        !dangling_target.exists(),
        "dangling symlink target must not be created"
    );

    // FIFO at .jobs.lock must be rejected without blocking.
    fs::remove_file(&lock_path).unwrap();
    create_fifo(&lock_path);
    assert!(
        store.lock_owner_jobs(7).is_err(),
        "FIFO .jobs.lock must be rejected"
    );

    // Regular lock file is created with mode 0o600.
    fs::remove_file(&lock_path).unwrap();
    let guard = store.lock_owner_jobs(7).unwrap();
    let mode = guard.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "lock file mode must be 0o600");
    drop(guard);

    // Symlinked owner dir must also be rejected on writes and locks without touching target.
    let outside_owner = outside.path().join("owner_9");
    fs::create_dir_all(&outside_owner).unwrap();
    symlink(&outside_owner, store.owner_dir(9)).unwrap();
    let owner9_job = sample_job(9, "mgen_escape", MediaModality::Image);
    assert!(store.save_job(&owner9_job).is_err());
    assert!(store.lock_owner_jobs(9).is_err());
    assert!(!outside_owner.join("jobs").exists());

    // Atomic write creates 0o600 file and cleans temp file when rename fails (target is a dir).
    let jobs_handle = DirHandle::open(&jobs_dir).unwrap();
    let target_file = jobs_dir.join("mgen_mode.json");
    atomic_write_bytes(&jobs_handle, "mgen_mode.json", b"{}").unwrap();
    let file_mode = fs::metadata(&target_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600, "atomic write file mode must be 0o600");

    let dir_target = jobs_dir.join("mgen_is_dir.json");
    fs::create_dir(&dir_target).unwrap();
    assert!(atomic_write_bytes(&jobs_handle, "mgen_is_dir.json", b"{}").is_err());
    for entry in fs::read_dir(&jobs_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".tmp."),
            "leaked temp file after failed rename: {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn get_job_list_jobs_and_recover_reject_symlinks_oversize_and_owner_mismatch() {
    use std::os::unix::fs::symlink;

    let tmp = TestDir::new("jobs_nofollow");
    let outside = TestDir::new("jobs_outside");
    let store = GenerationStore::open(tmp.path());

    let mut real_job = sample_job(42, "mgen_real", MediaModality::Image);
    real_job.provider_task_id = Some("task_42".into());
    store.save_job(&real_job).unwrap();

    let jobs_dir = store.jobs_dir(42);
    let outside_job_path = outside.path().join("mgen_ext.json");
    let mut ext_job = sample_job(42, "mgen_ext", MediaModality::Image);
    ext_job.provider_task_id = Some("task_ext".into());
    fs::write(&outside_job_path, serde_json::to_vec(&ext_job).unwrap()).unwrap();

    // Symlinked job file.
    symlink(&outside_job_path, jobs_dir.join("mgen_ext.json")).unwrap();
    let err = store
        .get_job(42, "mgen_ext")
        .expect_err("symlinked job file must be rejected by get_job");
    assert!(
        err.to_string().contains("symlink"),
        "unexpected get_job symlink err: {err}"
    );

    // Oversized sparse job file.
    let huge_path = jobs_dir.join("mgen_huge.json");
    fs::File::create(&huge_path)
        .unwrap()
        .set_len((tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64) + 1)
        .unwrap();
    let err = store
        .get_job(42, "mgen_huge")
        .expect_err("oversized job file must be rejected by get_job");
    assert!(
        err.to_string().contains("exceeds"),
        "unexpected get_job oversize err: {err}"
    );

    // Mismatched owner_user_id inside owner_42/jobs (e.g. forged owner 77) and owner_bad dir.
    let mut forged = sample_job(77, "mgen_forged", MediaModality::Image);
    forged.provider_task_id = Some("task_forged".into());
    fs::write(
        jobs_dir.join("mgen_forged.json"),
        serde_json::to_vec(&forged).unwrap(),
    )
    .unwrap();

    // Symlinked owner dir.
    let outside_owner = outside.path().join("owner_88");
    fs::create_dir_all(outside_owner.join("jobs")).unwrap();
    let mut sym_owner_job = sample_job(88, "mgen_sym_owner", MediaModality::Image);
    sym_owner_job.provider_task_id = Some("task_88".into());
    fs::write(
        outside_owner.join("jobs/mgen_sym_owner.json"),
        serde_json::to_vec(&sym_owner_job).unwrap(),
    )
    .unwrap();
    symlink(&outside_owner, store.owner_dir(88)).unwrap();

    // Non-numeric owner dir name.
    let bad_owner = store.root.join("owner_abc/jobs");
    fs::create_dir_all(&bad_owner).unwrap();
    fs::write(
        bad_owner.join("mgen_forged.json"),
        serde_json::to_vec(&forged).unwrap(),
    )
    .unwrap();

    // Leading-zero owner dir name must not alias owner_42.
    let zero_owner = store.root.join("owner_042/jobs");
    fs::create_dir_all(&zero_owner).unwrap();
    let mut zero_job = sample_job(42, "mgen_zero", MediaModality::Image);
    zero_job.provider_task_id = Some("task_zero".into());
    fs::write(
        zero_owner.join("mgen_zero.json"),
        serde_json::to_vec(&zero_job).unwrap(),
    )
    .unwrap();

    // FIFO job entry must be rejected by get_job and skipped by list_jobs/recover without blocking.
    create_fifo(&jobs_dir.join("mgen_fifo.json"));
    assert!(store.get_job(42, "mgen_fifo").is_err());

    // Renamed/mismatched generation_id must be rejected by get_job and ignored by list/recover.
    let mut wrong_stem = sample_job(42, "mgen_other_id", MediaModality::Image);
    wrong_stem.provider_task_id = Some("task_wrong_stem".into());
    fs::write(
        jobs_dir.join("mgen_spoof.json"),
        serde_json::to_vec(&wrong_stem).unwrap(),
    )
    .unwrap();
    assert!(store.get_job(42, "mgen_spoof").is_err());

    // Symlinked jobs subdir inside a valid owner dir must be skipped by recover and rejected by list/get.
    let owner55 = store.owner_dir(55);
    fs::create_dir_all(&owner55).unwrap();
    symlink(outside_owner.join("jobs"), owner55.join("jobs")).unwrap();
    assert!(store.get_job(55, "mgen_sym_owner").is_err());
    assert!(store.list_jobs(55, None, None, None, 0).is_err());

    let (listed, total) = store.list_jobs(42, None, None, None, 0).unwrap();
    assert_eq!(total, 1);
    assert_eq!(listed[0].generation_id, "mgen_real");

    let resumable = store.recover_inflight_jobs(9000).unwrap();
    assert_eq!(resumable.len(), 1, "resumable: {resumable:?}");
    assert_eq!(resumable[0].generation_id, "mgen_real");
}

#[test]
fn save_job_enforces_lock_and_terminal_fence_and_atomic_write_retries_eexist() {
    let tmp = TestDir::new("save_job_fence_and_eexist");
    let store = GenerationStore::open(tmp.path());

    let mut job = sample_job(19, "mgen_term_1", MediaModality::Video);
    transition_job(
        &mut job,
        MediaGenerationStatus::Submitting,
        Some(15),
        None,
        1000,
    )
    .unwrap();
    store.save_job(&job).unwrap();

    // Transition to Cancelled terminally via commit_job.
    let mut cancelled = job.clone();
    transition_job(
        &mut cancelled,
        MediaGenerationStatus::Cancelled,
        Some(15),
        Some("Cancelled by user".into()),
        1100,
    )
    .unwrap();
    let outcome = store.commit_job(&cancelled).unwrap();
    assert!(outcome.transitioned_to_terminal);

    // Late progress save_job MUST NOT overwrite the terminal Cancelled record!
    let mut stale_rendering = job.clone();
    transition_job(
        &mut stale_rendering,
        MediaGenerationStatus::Rendering,
        Some(80),
        Some("Stale progress".into()),
        1200,
    )
    .unwrap();
    let err = store
        .save_job(&stale_rendering)
        .expect_err("save_job must refuse to overwrite terminal job");
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

    let persisted = store.get_job(19, "mgen_term_1").unwrap().unwrap();
    assert_eq!(persisted.status, MediaGenerationStatus::Cancelled);

    // Pre-existing temp file colliding with next ASSET_SEQ must be skipped via EEXIST retry
    // without touching the pre-existing file.
    let jobs_dir = store.jobs_dir(19);
    let jobs_handle = DirHandle::open(&jobs_dir).unwrap();
    let next_seq = ASSET_SEQ.load(Ordering::Relaxed);
    let colliding = jobs_dir.join(format!(
        "mgen_retry.json.tmp.{}.{next_seq}",
        std::process::id()
    ));
    fs::write(&colliding, b"do-not-clobber").unwrap();
    atomic_write_bytes(&jobs_handle, "mgen_retry.json", b"{\"ok\":true}").unwrap();
    assert_eq!(fs::read(&colliding).unwrap(), b"do-not-clobber");
    assert_eq!(
        fs::read(jobs_dir.join("mgen_retry.json")).unwrap(),
        b"{\"ok\":true}"
    );

    // open_asset returns an open file handle directly (zero TOCTOU).
    let asset = save_sample_png(&store, 19, "mgen_term_1");
    let (loaded_meta, mut file) = store.open_asset(19, &asset.asset_id).unwrap().unwrap();
    assert_eq!(loaded_meta.asset_id, asset.asset_id);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
}
