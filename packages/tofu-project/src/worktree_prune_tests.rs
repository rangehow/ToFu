use super::*;
use crate::git_landing_engine::publication::land;
use crate::git_lanes_engine::create_integration_writer;
use crate::tempdir_guard::TempDirGuard;

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Prune Test",
            "-c",
            "user.email=prune@test.local",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn init_repo() -> TempDirGuard {
    let dir = TempDirGuard::new("tofu-worktree-prune-").unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("README.md"), "base\n").unwrap();
    git(root, &["add", "README.md"]);
    git(root, &["commit", "-m", "initial"]);
    dir
}

/// Publish a loopback connection file whose storage peer answers every
/// `record.get` with a settled worker-assignment record.
fn write_settled_storage_connection(path: &Path) {
    use std::net::{TcpListener, TcpStream};

    use tofu_contracts::storage_protocol::{read_frame, write_frame, Message, Response};

    fn response(request: &tofu_contracts::storage_protocol::Request, payload: Vec<u8>) -> Message {
        Message::Response(Response {
            correlation_id: request.correlation_id,
            schema_id: request.schema_id,
            payload,
            status: 0,
            error_code: None,
            error_message: None,
            retryable: false,
        })
    }

    fn serve(stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
            return;
        };
        let ack = Message::Response(Response {
            correlation_id: hello.correlation_id,
            schema_id: hello.schema_ids[0],
            payload: Vec::new(),
            status: 0,
            error_code: None,
            error_message: None,
            retryable: false,
        });
        if write_frame(&mut writer, &ack).is_err() {
            return;
        }
        while let Ok(Message::Request(request)) = read_frame(&mut reader) {
            let payload = serde_json::to_vec(&json!({
                "value": {
                    "status": "completed",
                    "attempt_id": "att-settled",
                    "settled_attempt_id": "att-settled"
                }
            }))
            .unwrap();
            if write_frame(&mut writer, &response(&request, payload)).is_err() {
                return;
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    fs::write(
        path,
        serde_json::to_vec(&json!({
            "host": "127.0.0.1",
            "port": port,
            "owner_user_id": 1,
            "token": "0123456789abcdef0123456789abcdef"
        }))
        .unwrap(),
    )
    .unwrap();
}

#[cfg(unix)]
fn run_fs_probe_without_blocking<T, F>(label: &str, fifo: &Path, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    use std::sync::mpsc;
    use std::time::Duration;

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(value) => value,
        Err(_) => {
            let _ = fs::OpenOptions::new().write(true).open(fifo);
            panic!("{label} blocked on FIFO {}", fifo.display());
        }
    }
}

#[test]
fn prune_worktrees_dry_run_and_apply_preserve_dirty_unmerged_locked_and_leased_worktrees() {
    let repo = init_repo();
    let root = repo.path();
    let base_head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-worktree-prune-linked-").unwrap();

    // 1. Merged & clean worktree -> MUST be reclaimed.
    let merged_clean = wts.path().join("merged-clean");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "settled-topic",
            merged_clean.to_str().unwrap(),
            &base_head,
        ],
    );

    // 2. Missing directory worktree -> MUST be pruned from metadata.
    let missing_dir = wts.path().join("missing-dir");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            missing_dir.to_str().unwrap(),
            &base_head,
        ],
    );
    fs::remove_dir_all(&missing_dir).unwrap();

    // 3. Dirty (untracked file) merged worktree -> MUST be protected.
    let dirty_untracked = wts.path().join("dirty-untracked");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            dirty_untracked.to_str().unwrap(),
            &base_head,
        ],
    );
    fs::write(dirty_untracked.join("wip.txt"), "do not delete\n").unwrap();

    // 4. Dirty (modified tracked file) merged worktree -> MUST be protected.
    let dirty_modified = wts.path().join("dirty-modified");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            dirty_modified.to_str().unwrap(),
            &base_head,
        ],
    );
    fs::write(dirty_modified.join("README.md"), "modified\n").unwrap();

    // 5. Unmerged commit worktree -> MUST be protected.
    let unmerged_wt = wts.path().join("unmerged-wt");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "unmerged-feature",
            unmerged_wt.to_str().unwrap(),
            &base_head,
        ],
    );
    fs::write(unmerged_wt.join("feature.txt"), "unmerged work\n").unwrap();
    git(&unmerged_wt, &["add", "feature.txt"]);
    git(&unmerged_wt, &["commit", "-m", "unmerged commit"]);

    // 6. Locked merged clean worktree -> MUST be protected.
    let locked_wt = wts.path().join("locked-wt");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            locked_wt.to_str().unwrap(),
            &base_head,
        ],
    );
    git(root, &["worktree", "lock", locked_wt.to_str().unwrap()]);

    // 7. Active integration writer (unconfirmed intent + held exclusive lease) -> MUST be protected.
    let managed_root = root.join("data/integration/worktrees");
    let active_writer =
        create_integration_writer(root, &managed_root, 1, "active-lease-worker").unwrap();
    let active_writer_path = active_writer.checkout.clone();

    // Dry-run must report exact classifications without mutating anything.
    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(dry.mode, "dry-run");
    assert_eq!(dry.reclaimable, 2, "{dry:?}");
    assert_eq!(dry.removed, 0);
    assert_eq!(dry.pruned_metadata, 0);
    assert!(merged_clean.exists(), "dry-run must not delete directories");

    let reason_for = |report: &PruneWorktreesReport, target: &Path| -> String {
        let target_s = target.to_string_lossy();
        let target_canon = canonicalize_lossy(target).to_string_lossy().into_owned();
        report
            .entries
            .iter()
            .find(|e| e.path == target_s || e.path == target_canon)
            .map(|e| format!("{}:{}", e.status, e.reason))
            .unwrap_or_else(|| format!("missing entry for {}", target.display()))
    };
    assert_eq!(
        reason_for(&dry, &merged_clean),
        "reclaimable:merged_clean_settled"
    );
    assert_eq!(
        reason_for(&dry, &missing_dir),
        "reclaimable:missing_directory"
    );
    assert_eq!(
        reason_for(&dry, &dirty_untracked),
        "protected:dirty_working_tree"
    );
    assert_eq!(
        reason_for(&dry, &dirty_modified),
        "protected:dirty_working_tree"
    );
    assert_eq!(reason_for(&dry, &unmerged_wt), "protected:unmerged_commits");
    assert_eq!(reason_for(&dry, &locked_wt), "protected:locked");
    assert_eq!(
        reason_for(&dry, &active_writer_path),
        "protected:active_integration_intent"
    );

    // Apply must remove ONLY merged_clean and prune missing_dir metadata.
    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied.mode, "apply");
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(applied.removed, 1, "{applied:?}");
    assert_eq!(applied.pruned_metadata, 1, "{applied:?}");

    assert!(
        !merged_clean.exists(),
        "merged clean worktree must be removed"
    );
    assert!(dirty_untracked.join("wip.txt").is_file());
    assert_eq!(
        fs::read_to_string(dirty_modified.join("README.md")).unwrap(),
        "modified\n"
    );
    assert!(unmerged_wt.join("feature.txt").is_file());
    assert!(locked_wt.exists());
    assert!(active_writer_path.exists());

    let inventory = git(root, &["worktree", "list", "--porcelain"]);
    assert!(!inventory.contains(merged_clean.to_str().unwrap()));
    assert!(!inventory.contains(missing_dir.to_str().unwrap()));
    assert!(inventory.contains(dirty_untracked.to_str().unwrap()));
    assert!(inventory.contains(dirty_modified.to_str().unwrap()));
    assert!(inventory.contains(unmerged_wt.to_str().unwrap()));
    assert!(inventory.contains(locked_wt.to_str().unwrap()));
    assert!(inventory.contains(active_writer_path.to_str().unwrap()));

    drop(active_writer);
}

#[test]
fn landing_and_discard_reclaim_settled_integration_worktrees_without_touching_active_siblings() {
    let repo = init_repo();
    let root = repo.path();
    let managed_root = root.join("data/integration/worktrees");

    // Create two managed integration worktrees.
    let settled_writer = create_integration_writer(root, &managed_root, 1, "settled-task").unwrap();
    let settled_path = settled_writer.checkout.clone();
    settled_writer.confirm().unwrap();

    let sibling_writer =
        create_integration_writer(root, &managed_root, 1, "fresh-sibling").unwrap();
    let sibling_path = sibling_writer.checkout.clone();
    sibling_writer.confirm().unwrap();

    // Commit work on a branch inside settled_path, then land it into main.
    git(&settled_path, &["switch", "-c", "worker-settled-branch"]);
    fs::write(settled_path.join("shipped.txt"), "landed!\n").unwrap();
    git(&settled_path, &["add", "shipped.txt"]);
    git(&settled_path, &["commit", "-m", "worker deliverable"]);

    let env: HashMap<String, String> = std::env::vars().collect();
    let receipt = land(root, "worker-settled-branch", &env).unwrap();
    assert_eq!(receipt["status"], "landed", "{receipt}");

    // Settled worktree under data/integration/worktrees/ was automatically reclaimed!
    assert!(
        !settled_path.exists(),
        "landed managed integration worktree should be reclaimed"
    );
    // Fresh clean sibling sitting at previous HEAD was NOT touched!
    assert!(
        sibling_path.exists(),
        "unrelated fresh sibling integration worktree must be preserved"
    );

    // Discarding sibling_path reclaims it safely when clean & merged.
    assert!(reclaim_managed_integration_worktree(root, &managed_root, &sibling_path).unwrap());
    assert!(!sibling_path.exists());

    // Discarding a dirty managed integration worktree refuses to delete uncommitted edits.
    let dirty_writer = create_integration_writer(root, &managed_root, 1, "dirty-discard").unwrap();
    let dirty_path = dirty_writer.checkout.clone();
    dirty_writer.confirm().unwrap();
    fs::write(dirty_path.join("unsaved.txt"), "keep me\n").unwrap();
    assert!(!reclaim_managed_integration_worktree(root, &managed_root, &dirty_path).unwrap());
    assert!(dirty_path.join("unsaved.txt").is_file());
}

#[test]
fn corrupt_zero_byte_refs_and_subworktree_target_cache_are_detected_and_repaired_safely() {
    let repo = init_repo();
    let root = repo.path();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-m", "ignore target"]);
    let head = git(root, &["rev-parse", "HEAD"]);

    // Create a settled linked worktree containing a gitignored target/ build cache
    // (including a read-only artifact to prove resilient cleanup).
    let wts = TempDirGuard::new("tofu-wt-target-").unwrap();
    let settled = wts.path().join("settled-with-target");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            settled.to_str().unwrap(),
            &head,
        ],
    );
    let target_cache = settled.join("target/debug/deps");
    fs::create_dir_all(&target_cache).unwrap();
    let artifact = target_cache.join("libexample.rlib");
    fs::write(&artifact, vec![b'a'; 4096]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o444)).unwrap();
    }

    // Plant a 0-byte corrupt loose ref (like `.git/refs/heads/worker/asgn-*`),
    // a locked 0-byte ref (must NOT be touched), and a 0-byte orphan reflog.
    let git_common = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let corrupt_ref = git_common.join("refs/heads/worker/asgn-corrupt-zero");
    fs::create_dir_all(corrupt_ref.parent().unwrap()).unwrap();
    fs::write(&corrupt_ref, b"").unwrap();

    let locked_ref = git_common.join("refs/heads/worker/asgn-in-flight");
    fs::write(&locked_ref, b"").unwrap();
    let locked_ref_lock = git_common.join("refs/heads/worker/asgn-in-flight.lock");
    fs::write(&locked_ref_lock, b"").unwrap();

    let orphan_log = git_common.join("logs/refs/heads/worker/asgn-orphan-log");
    fs::create_dir_all(orphan_log.parent().unwrap()).unwrap();
    fs::write(&orphan_log, b"").unwrap();

    // Dry-run reports corrupt refs + reclaimable worktree without mutating anything.
    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(dry.errors, 0, "{dry:?}");
    assert_eq!(dry.reclaimable, 1, "{dry:?}");
    assert_eq!(dry.corrupt_refs_found, 2, "{dry:?}");
    assert_eq!(dry.repaired_corrupt_refs, 0, "{dry:?}");
    assert!(corrupt_ref.exists());
    assert!(locked_ref.exists());
    assert!(orphan_log.exists());
    assert!(artifact.exists());

    // Apply removes settled worktree + target cache, repairs unlocked 0-byte refs,
    // and preserves the actively locked ref so `git gc` is unblocked.
    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(applied.removed, 1, "{applied:?}");
    assert!(applied.reclaimed_target_bytes >= 4096, "{applied:?}");
    assert_eq!(applied.corrupt_refs_found, 2, "{applied:?}");
    assert_eq!(applied.repaired_corrupt_refs, 2, "{applied:?}");
    assert!(!settled.exists());
    assert!(!corrupt_ref.exists());
    assert!(!orphan_log.exists());
    assert!(
        locked_ref.exists(),
        "ref with active .lock must be preserved"
    );
    // Remove the synthetic lock + locked ref and verify `git gc` succeeds cleanly.
    fs::remove_file(&locked_ref_lock).unwrap();
    let applied2 = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied2.repaired_corrupt_refs, 1, "{applied2:?}");
    assert!(!locked_ref.exists());
    git(root, &["gc", "--prune=now"]);
}

#[test]
fn prune_worktrees_reconciles_orphan_merge_queue_pins_and_is_reentrant() {
    let repo = init_repo();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let git_common = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let keep_branch = "worker/keep-pin";
    let keep_key = crate::radar_queue_core::mq_fingerprint("", keep_branch, "");
    fs::write(
        git_common.join("tofu-merge-queue.json"),
        json!({
            "version": 1,
            "targetRef": "refs/heads/main",
            "records": { keep_branch: { "branch": keep_branch, "sourceTip": head } }
        })
        .to_string(),
    )
    .unwrap();
    let live_ref = git_common.join(format!("refs/tofu/merge-queue/{keep_key}/{head}"));
    fs::create_dir_all(live_ref.parent().unwrap()).unwrap();
    fs::write(&live_ref, format!("{head}\n")).unwrap();
    let orphan_ref = git_common.join(format!("refs/tofu/merge-queue/{}/{head}", "9".repeat(64)));
    fs::create_dir_all(orphan_ref.parent().unwrap()).unwrap();
    fs::write(&orphan_ref, format!("{head}\n")).unwrap();
    let zero_ref = git_common.join(format!("refs/tofu/merge-queue/{}/{head}", "8".repeat(64)));
    fs::create_dir_all(zero_ref.parent().unwrap()).unwrap();
    fs::write(&zero_ref, b"").unwrap();

    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(dry.errors, 0, "{dry:?}");
    assert_eq!(dry.corrupt_refs_found, 2, "{dry:?}");
    assert_eq!(dry.repaired_corrupt_refs, 0, "{dry:?}");
    assert!(zero_ref.exists() && orphan_ref.exists() && live_ref.exists());

    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(applied.corrupt_refs_found, 2, "{applied:?}");
    assert_eq!(applied.repaired_corrupt_refs, 2, "{applied:?}");
    assert!(!zero_ref.exists());
    assert!(!orphan_ref.exists());
    assert!(
        live_ref.exists(),
        "live pin from queue records must be preserved"
    );
    assert_eq!(fs::metadata(&live_ref).unwrap().len(), 41);

    let again = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(again.errors, 0, "{again:?}");
    assert_eq!(again.repaired_corrupt_refs, 0, "{again:?}");
    assert!(live_ref.exists());
}

#[test]
fn discover_worktree_parent_repos_finds_multiple_repos_across_managed_trees() {
    let main_repo = init_repo();
    let repo_b = init_repo();
    let repo_c = init_repo();
    let repo_d = init_repo();
    let data_root = main_repo.path().join("data");
    fs::create_dir_all(data_root.join("worktrees")).unwrap();
    fs::create_dir_all(data_root.join("worktrees/swarm/u1/session-1")).unwrap();
    fs::create_dir_all(data_root.join("integration/worktrees/abcd/u1")).unwrap();

    let wt_b1 = data_root.join("worktrees/asgn-b1");
    let wt_b2 = data_root.join("worktrees/asgn-b2");
    let wt_c = data_root.join("worktrees/swarm/u1/session-1/worker-c");
    let wt_d = data_root.join("integration/worktrees/abcd/u1/worker-d");
    git(
        repo_b.path(),
        &[
            "worktree",
            "add",
            "--detach",
            wt_b1.to_str().unwrap(),
            "HEAD",
        ],
    );
    git(
        repo_b.path(),
        &[
            "worktree",
            "add",
            "--detach",
            wt_b2.to_str().unwrap(),
            "HEAD",
        ],
    );
    git(
        repo_c.path(),
        &[
            "worktree",
            "add",
            "--detach",
            wt_c.to_str().unwrap(),
            "HEAD",
        ],
    );
    git(
        repo_d.path(),
        &[
            "worktree",
            "add",
            "--detach",
            wt_d.to_str().unwrap(),
            "HEAD",
        ],
    );

    let found = discover_worktree_parent_repos(&data_root, main_repo.path());
    assert_eq!(found[0], canonicalize_lossy(main_repo.path()));
    let mut expected_rest = vec![
        canonicalize_lossy(repo_b.path()),
        canonicalize_lossy(repo_c.path()),
        canonicalize_lossy(repo_d.path()),
    ];
    expected_rest.sort();
    assert_eq!(&found[1..], expected_rest.as_slice(), "{found:?}");

    // Also discovers repos from sibling `<main_parent>/.tofu-worktrees/<repo_hash>/asgn-*`.
    let repo_ext = init_repo();
    let ext_root = canonicalize_lossy(main_repo.path())
        .parent()
        .unwrap()
        .join(".tofu-worktrees")
        .join("0123456789abcdef");
    fs::create_dir_all(&ext_root).unwrap();
    let wt_ext = ext_root.join("asgn-ext1");
    git(
        repo_ext.path(),
        &[
            "worktree",
            "add",
            "--detach",
            wt_ext.to_str().unwrap(),
            "HEAD",
        ],
    );
    let found_with_ext = discover_worktree_parent_repos(&data_root, main_repo.path());
    assert!(
        found_with_ext.contains(&canonicalize_lossy(repo_ext.path())),
        "external .tofu-worktrees repo must be discovered: {found_with_ext:?}"
    );
    let _ = fs::remove_dir_all(
        canonicalize_lossy(main_repo.path())
            .parent()
            .unwrap()
            .join(".tofu-worktrees"),
    );
}

#[test]
fn reclaim_on_land_covers_data_worktrees_and_deletes_merged_worker_branch_only() {
    let repo = init_repo();
    let root = repo.path();
    let shared_data = TempDirGuard::new("tofu-shared-data-").unwrap();
    let data_dir = shared_data.path().join("data");
    let wt_root = data_dir.join("worktrees");
    fs::create_dir_all(&wt_root).unwrap();

    let branch_exists = |name: &str| -> bool {
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ])
            .status()
            .unwrap()
            .success()
    };

    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert(
        "TOFU_DATA_DIR".into(),
        data_dir.to_string_lossy().into_owned(),
    );
    write_settled_storage_connection(&data_dir.join("native-storage-connection.json"));

    // 1. Clean worker/asgn-* under TOFU_DATA_DIR/worktrees -> removed + branch deleted on land.
    let clean_wt = wt_root.join("asgn-clean");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-clean",
            clean_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    fs::write(clean_wt.join("clean.txt"), "ok\n").unwrap();
    git(&clean_wt, &["add", "clean.txt"]);
    git(&clean_wt, &["commit", "-m", "clean"]);
    assert_eq!(
        land(root, "worker/asgn-clean", &env).unwrap()["status"],
        "landed"
    );
    assert!(!clean_wt.exists());
    assert!(!branch_exists("worker/asgn-clean"));

    // 2. Dirty worker/asgn-* -> preserved + branch preserved on land.
    let dirty_wt = wt_root.join("asgn-dirty");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-dirty",
            dirty_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    fs::write(dirty_wt.join("dirty.txt"), "ok\n").unwrap();
    git(&dirty_wt, &["add", "dirty.txt"]);
    git(&dirty_wt, &["commit", "-m", "dirty"]);
    fs::write(dirty_wt.join("wip.txt"), "uncommitted\n").unwrap();
    assert_eq!(
        land(root, "worker/asgn-dirty", &env).unwrap()["status"],
        "landed"
    );
    assert!(dirty_wt.join("wip.txt").is_file());
    assert!(branch_exists("worker/asgn-dirty"));

    // 3. Unmerged worker/asgn-* sibling -> preserved.
    let unmerged_wt = wt_root.join("asgn-unmerged");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-unmerged",
            unmerged_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    fs::write(unmerged_wt.join("unmerged.txt"), "keep\n").unwrap();
    git(&unmerged_wt, &["add", "unmerged.txt"]);
    git(&unmerged_wt, &["commit", "-m", "unmerged"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    assert_eq!(
        reclaim_settled_integration_worktrees_on_land(
            root,
            Some("worker/asgn-unmerged"),
            None,
            Some(&head),
            &env
        ),
        0
    );
    assert!(unmerged_wt.is_dir());
    assert!(branch_exists("worker/asgn-unmerged"));

    // 4. Non-worker branch -> worktree removed, branch preserved.
    let feat_wt = wt_root.join("feat-wt");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "feat/keep-branch",
            feat_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    fs::write(feat_wt.join("feat.txt"), "ok\n").unwrap();
    git(&feat_wt, &["add", "feat.txt"]);
    git(&feat_wt, &["commit", "-m", "feat"]);
    assert_eq!(
        land(root, "feat/keep-branch", &env).unwrap()["status"],
        "landed"
    );
    assert!(!feat_wt.exists());
    assert!(branch_exists("feat/keep-branch"));
}

#[test]
fn prune_worktrees_sweeps_orphaned_removing_dirs_and_preserves_unsafe_or_locked() {
    let repo = init_repo();
    let other_repo = init_repo();
    let root = repo.path();
    let wt_root = root.join("data/worktrees");
    fs::create_dir_all(&wt_root).unwrap();

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    let orphan = wt_root.join(".removing-asgn-1-1700000000000");
    let future = wt_root.join(format!(".removing-asgn-2-{}", now_ms + 3_600_000));
    let malformed = wt_root.join(".removing-asgn-3-notats");
    let locked = wt_root.join(".removing-asgn-4-1700000000001");
    let foreign = wt_root.join(".removing-asgn-5-1700000000002");
    for d in [&orphan, &future, &malformed, &locked, &foreign] {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("payload"), b"x").unwrap();
    }
    fs::write(wt_root.join(".removing-asgn-4-1700000000001.lock"), b"").unwrap();
    let other_common = git(
        other_repo.path(),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    fs::write(
        foreign.join(".git"),
        format!("gitdir: {other_common}/worktrees/asgn-5\n"),
    )
    .unwrap();

    #[cfg(target_os = "linux")]
    let (_open_fd, busy) = {
        let busy = wt_root.join(".removing-asgn-6-1700000000003");
        fs::create_dir_all(&busy).unwrap();
        let f = File::create(busy.join("held")).unwrap();
        (f, busy)
    };

    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(dry.reclaimable, 1, "{dry:?}");
    assert!(orphan.is_dir());

    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(applied.removed, 1, "{applied:?}");
    assert!(!orphan.exists());
    assert!(future.is_dir());
    assert!(malformed.is_dir());
    assert!(locked.is_dir());
    assert!(foreign.is_dir());
    #[cfg(target_os = "linux")]
    assert!(busy.is_dir());
}

fn init_repo_ignoring_target() -> TempDirGuard {
    let repo = init_repo();
    let root = repo.path();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-m", "ignore target"]);
    repo
}

fn seed_target_artifact(wt: &Path) -> PathBuf {
    let artifact = wt.join("target/debug/marker.rlib");
    fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    fs::write(&artifact, vec![b'k'; 4096]).unwrap();
    artifact
}

fn decision_for(report: &PruneWorktreesReport, target: &Path) -> String {
    let target_s = target.to_string_lossy();
    let target_canon = canonicalize_lossy(target).to_string_lossy().into_owned();
    report
        .entries
        .iter()
        .find(|e| e.path == target_s || e.path == target_canon)
        .map(|e| format!("{}:{}:{}", e.status, e.reason, e.action))
        .unwrap_or_else(|| format!("missing entry for {}", target.display()))
}

fn integration_key_for(path: &Path) -> String {
    format!("{:x}", Sha256::digest(path.to_str().unwrap().as_bytes()))
}

#[test]
fn toctou_active_process_cwd_after_snapshot_protects_prune_land_and_managed_reclaim() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-toctou-cwd-").unwrap();

    // 1. `prune_worktrees --apply`: cwd appears after the initial snapshot.
    let prune_wt = wts.path().join("prune-cwd-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            prune_wt.to_str().unwrap(),
            &head,
        ],
    );
    let prune_artifact = seed_target_artifact(&prune_wt);
    let prune_wt_canon = canonicalize_lossy(&prune_wt);
    let calls = AtomicUsize::new(0);
    let report = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Vec::new())
            } else {
                Ok(vec![prune_wt_canon.clone()])
            }
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
    assert_eq!(report.removed, 0, "{report:?}");
    assert_eq!(report.reclaimable, 0, "{report:?}");
    assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
    assert_eq!(
        decision_for(&report, &prune_wt),
        "protected:active_process:keep"
    );
    assert!(prune_wt.is_dir(), "worktree must survive cwd TOCTOU");
    assert!(
        prune_artifact.is_file(),
        "target/ cache must survive cwd TOCTOU"
    );

    // 2. `reclaim_settled_integration_worktrees_on_land`: cwd in subdir appears after snapshot.
    let managed_root = root.join("data/integration/worktrees");
    fs::create_dir_all(&managed_root).unwrap();
    let land_wt = managed_root.join("land-cwd-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-land-cwd",
            land_wt.to_str().unwrap(),
            &head,
        ],
    );
    fs::write(land_wt.join("done.txt"), "ok\n").unwrap();
    git(&land_wt, &["add", "done.txt"]);
    git(&land_wt, &["commit", "-m", "done"]);
    let env: HashMap<String, String> = std::env::vars().collect();
    let landed_head = git(&land_wt, &["rev-parse", "HEAD"]);
    git(root, &["merge", "--ff-only", "worker/asgn-land-cwd"]);
    let land_artifact = seed_target_artifact(&land_wt);
    let land_wt_canon = canonicalize_lossy(&land_wt);
    let land_calls = AtomicUsize::new(0);
    let reclaimed = reclaim_settled_integration_worktrees_on_land_with_hooks(
        root,
        Some("worker/asgn-land-cwd"),
        Some(&landed_head),
        Some(&head),
        &env,
        || {
            if land_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Vec::new())
            } else {
                Ok(vec![land_wt_canon.join("nested")])
            }
        },
        |_| {},
    );
    assert_eq!(reclaimed, 0);
    assert!(land_wt.is_dir(), "landed worktree must survive cwd TOCTOU");
    assert!(
        land_artifact.is_file(),
        "landed worktree target/ must survive cwd TOCTOU"
    );

    // 3. `reclaim_managed_integration_worktree`: cwd appears after classification.
    let managed_wt = managed_root.join("managed-cwd-race");
    let cur_head = git(root, &["rev-parse", "HEAD"]);
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            managed_wt.to_str().unwrap(),
            &cur_head,
        ],
    );
    let managed_artifact = seed_target_artifact(&managed_wt);
    let managed_wt_canon = canonicalize_lossy(&managed_wt);
    let entered = AtomicBool::new(false);
    let removed = reclaim_managed_integration_worktree_with_hooks(
        root,
        &managed_root,
        &managed_wt,
        || {
            if entered.load(Ordering::SeqCst) {
                Ok(vec![managed_wt_canon.clone()])
            } else {
                Ok(Vec::new())
            }
        },
        |_| {
            entered.store(true, Ordering::SeqCst);
        },
    )
    .unwrap();
    assert!(!removed);
    assert!(managed_wt.is_dir());
    assert!(managed_artifact.is_file());
}

#[test]
fn toctou_lock_after_snapshot_protects_worktree_and_target() {
    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-toctou-lock-").unwrap();
    let wt = wts.path().join("locked-race");
    git(
        root,
        &["worktree", "add", "--detach", wt.to_str().unwrap(), &head],
    );
    let artifact = seed_target_artifact(&wt);

    let report = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(Vec::new()),
        |candidate| {
            git(root, &["worktree", "lock", candidate.to_str().unwrap()]);
        },
    )
    .unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
    assert_eq!(report.removed, 0, "{report:?}");
    assert_eq!(report.reclaimable, 0, "{report:?}");
    assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
    assert_eq!(decision_for(&report, &wt), "protected:locked:keep");
    assert!(wt.is_dir());
    assert!(artifact.is_file());
}

#[test]
fn toctou_clean_unmerged_commit_after_snapshot_protects_worktree_and_target() {
    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-toctou-commit-").unwrap();
    let wt = wts.path().join("commit-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "late-commit",
            wt.to_str().unwrap(),
            &head,
        ],
    );
    let artifact = seed_target_artifact(&wt);

    let report = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(Vec::new()),
        |candidate| {
            fs::write(candidate.join("new_work.txt"), "valuable\n").unwrap();
            git(candidate, &["add", "new_work.txt"]);
            git(candidate, &["commit", "-m", "late clean commit"]);
        },
    )
    .unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
    assert_eq!(report.removed, 0, "{report:?}");
    assert_eq!(report.reclaimable, 0, "{report:?}");
    assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
    assert_eq!(
        decision_for(&report, &wt),
        "protected:unmerged_commits:keep"
    );
    assert!(wt.join("new_work.txt").is_file());
    assert!(artifact.is_file());
}

#[test]
fn toctou_integration_intent_and_lease_after_snapshot_protect_worktree_and_target() {
    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let git_common = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let meta_dir = git_common.join("tofu-integration");
    let wts = TempDirGuard::new("tofu-wt-toctou-lease-").unwrap();

    let intent_wt = wts.path().join("intent-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            intent_wt.to_str().unwrap(),
            &head,
        ],
    );
    let intent_artifact = seed_target_artifact(&intent_wt);
    let intent_canon = canonicalize_lossy(&intent_wt);

    let lease_wt = wts.path().join("lease-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            lease_wt.to_str().unwrap(),
            &head,
        ],
    );
    let lease_artifact = seed_target_artifact(&lease_wt);
    let lease_canon = canonicalize_lossy(&lease_wt);

    let mut held_locks: Vec<File> = Vec::new();
    let report = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(Vec::new()),
        |candidate| {
            fs::create_dir_all(&meta_dir).unwrap();
            let key = integration_key_for(candidate);
            if candidate == intent_canon {
                fs::write(meta_dir.join(format!("{key}.create.json")), "{}\n").unwrap();
            } else if candidate == lease_canon {
                let lock = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(meta_dir.join(format!("{key}.lock")))
                    .unwrap();
                lock.try_lock_exclusive().unwrap();
                held_locks.push(lock);
            }
        },
    )
    .unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
    assert_eq!(report.removed, 0, "{report:?}");
    assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
    assert_eq!(
        decision_for(&report, &intent_wt),
        "protected:active_integration_intent:keep"
    );
    assert_eq!(
        decision_for(&report, &lease_wt),
        "protected:active_integration_lease:keep"
    );
    assert!(intent_artifact.is_file());
    assert!(lease_artifact.is_file());
    drop(held_locks);
}

#[test]
fn toctou_in_progress_git_op_and_dirty_and_land_target_drift_are_protected() {
    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let base_head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-toctou-op-").unwrap();

    // 1. In-progress MERGE_HEAD appears mid-sweep.
    let merge_wt = wts.path().join("merge-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            merge_wt.to_str().unwrap(),
            &base_head,
        ],
    );
    let merge_artifact = seed_target_artifact(&merge_wt);
    let merge_git_dir = PathBuf::from(git(&merge_wt, &["rev-parse", "--git-dir"]));
    let report = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(Vec::new()),
        |_| {
            fs::write(merge_git_dir.join("MERGE_HEAD"), format!("{base_head}\n")).unwrap();
        },
    )
    .unwrap();
    assert_eq!(report.removed, 0, "{report:?}");
    assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
    assert_eq!(
        decision_for(&report, &merge_wt),
        "protected:in_progress_git_operation:keep"
    );
    assert!(merge_artifact.is_file());

    // 2. Land reclaim: worktree switches to another (still-merged) branch or becomes dirty,
    //    or detached worktree switches to a different (still-merged) commit.
    let managed_root = root.join("data/integration/worktrees");
    fs::create_dir_all(&managed_root).unwrap();
    let env: HashMap<String, String> = std::env::vars().collect();

    let branch_wt = managed_root.join("branch-drift");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-drift",
            branch_wt.to_str().unwrap(),
            &base_head,
        ],
    );
    fs::write(branch_wt.join("b.txt"), "b\n").unwrap();
    git(&branch_wt, &["add", "b.txt"]);
    git(&branch_wt, &["commit", "-m", "b"]);
    let landed_oid = git(&branch_wt, &["rev-parse", "HEAD"]);
    git(root, &["merge", "--ff-only", "worker/asgn-drift"]);
    git(root, &["branch", "other-merged", &landed_oid]);
    let branch_artifact = seed_target_artifact(&branch_wt);
    let reclaimed = reclaim_settled_integration_worktrees_on_land_with_hooks(
        root,
        Some("worker/asgn-drift"),
        Some(&landed_oid),
        Some(&base_head),
        &env,
        || Ok(Vec::new()),
        |candidate| {
            git(candidate, &["switch", "other-merged"]);
        },
    );
    assert_eq!(reclaimed, 0);
    assert!(branch_wt.is_dir());
    assert!(branch_artifact.is_file());

    let detached_wt = managed_root.join("detached-drift");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            detached_wt.to_str().unwrap(),
            &landed_oid,
        ],
    );
    let detached_artifact = seed_target_artifact(&detached_wt);
    let reclaimed_det = reclaim_settled_integration_worktrees_on_land_with_hooks(
        root,
        None,
        Some(&landed_oid),
        Some(&base_head),
        &env,
        || Ok(Vec::new()),
        |candidate| {
            git(candidate, &["checkout", "--detach", &base_head]);
        },
    );
    assert_eq!(reclaimed_det, 0);
    assert!(detached_wt.is_dir());
    assert!(detached_artifact.is_file());

    let dirty_land_wt = managed_root.join("dirty-land-race");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-dirty-land",
            dirty_land_wt.to_str().unwrap(),
            &landed_oid,
        ],
    );
    let dirty_artifact = seed_target_artifact(&dirty_land_wt);
    let reclaimed_dirty = reclaim_settled_integration_worktrees_on_land_with_hooks(
        root,
        Some("worker/asgn-dirty-land"),
        Some(&landed_oid),
        Some(&base_head),
        &env,
        || Ok(Vec::new()),
        |candidate| {
            fs::write(candidate.join("late.txt"), "unsaved\n").unwrap();
        },
    );
    assert_eq!(reclaimed_dirty, 0);
    assert!(dirty_land_wt.is_dir());
    assert!(dirty_artifact.is_file());
}

#[test]
fn toctou_settled_worktree_removed_and_cwd_matching_and_probe_error_fail_closed() {
    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-toctou-ok-").unwrap();

    let settled = wts.path().join("wt");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            settled.to_str().unwrap(),
            &head,
        ],
    );
    seed_target_artifact(&settled);
    let settled_canon = canonicalize_lossy(&settled);

    let sub_deleted = wts.path().join("wt-sub-del");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            sub_deleted.to_str().unwrap(),
            &head,
        ],
    );
    let sub_deleted_canon = canonicalize_lossy(&sub_deleted);

    // Sibling prefix (`wt-other`) and unlinked root name (`wt (deleted)`) must NOT block `wt`,
    // while a deleted subdirectory (`wt-sub-del/sub (deleted)`) MUST block `wt-sub-del`.
    let sibling_prefix = wts.path().join("wt-other");
    let deleted_root_name = wts.path().join("wt (deleted)");
    let cwds = vec![
        sibling_prefix,
        deleted_root_name,
        sub_deleted_canon.join("sub (deleted)"),
    ];
    let report = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(cwds.clone()),
        |_| {},
    )
    .unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
    assert_eq!(report.removed, 1, "{report:?}");
    assert!(report.reclaimed_target_bytes >= 4096, "{report:?}");
    assert!(!settled.exists(), "{settled_canon:?} should be removed");
    assert_eq!(
        decision_for(&report, &sub_deleted),
        "protected:active_process:keep"
    );
    assert!(sub_deleted.is_dir());

    // Probe error on `/proc` scan after snapshot must fail closed.
    let probe_wt = wts.path().join("probe-err");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            probe_wt.to_str().unwrap(),
            &head,
        ],
    );
    let probe_artifact = seed_target_artifact(&probe_wt);
    let mut called = false;
    let report_err = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || {
            if !called {
                called = true;
                Ok(Vec::new())
            } else {
                Err("active_process_probe_failed")
            }
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(report_err.removed, 0, "{report_err:?}");
    assert_eq!(report_err.reclaimed_target_bytes, 0, "{report_err:?}");
    assert_eq!(
        decision_for(&report_err, &probe_wt),
        "protected:active_process_probe_failed:keep"
    );
    assert!(probe_wt.is_dir());
    assert!(probe_artifact.is_file());
}

#[test]
fn toctou_caller_cwd_symlink_parent_missing_gitfile_mid_target_and_removing_dir() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let repo = init_repo_ignoring_target();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let root_canon = canonicalize_lossy(root);
    let git_common = canonicalize_lossy(Path::new(&git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )));

    // 1. Path containment checks both raw symlinked parent and canonical path
    //    on whole path components without matching sibling prefixes.
    let raw = Path::new("/mnt/link/wt");
    let canon = Path::new("/mnt/real/wt");
    assert!(path_is_within_worktree(
        Path::new("/mnt/link/wt"),
        raw,
        canon
    ));
    assert!(path_is_within_worktree(
        Path::new("/mnt/link/wt/src"),
        raw,
        canon
    ));
    assert!(path_is_within_worktree(
        Path::new("/mnt/real/wt/src"),
        raw,
        canon
    ));
    assert!(!path_is_within_worktree(
        Path::new("/mnt/link/wt-2"),
        raw,
        canon
    ));
    assert!(!path_is_within_worktree(
        Path::new("/mnt/real/wt (deleted)"),
        raw,
        canon
    ));

    // 2. `caller_cwd` inside the candidate fails closed with `current_working_directory`,
    //    and removing `.git` on a nested worktree fails closed with `git_dir_probe_failed`
    //    instead of walking up into the parent repo's `.git`.
    let nested_root = root.join("data/worktrees");
    fs::create_dir_all(&nested_root).unwrap();
    let nested_wt = nested_root.join("nested-guard");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            nested_wt.to_str().unwrap(),
            &head,
        ],
    );
    let nested_canon = canonicalize_lossy(&nested_wt);
    let ctx = PreRemovalContext {
        raw_path: &nested_wt,
        wt_real: &nested_canon,
        main_checkout: &root_canon,
        git_common_dir: &git_common,
        required_root: None,
        also_accept_candidate_ref: false,
        expected_target: None,
        env: None,
    };
    let mut empty_cwds = || Ok(Vec::new());
    let err = verify_worktree_before_removal(&ctx, false, Some(&nested_canon), &mut empty_cwds)
        .err()
        .expect("caller cwd inside worktree must be rejected");
    assert_eq!(err, "current_working_directory");

    let nested_artifact = seed_target_artifact(&nested_wt);
    let report_no_git = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(Vec::new()),
        |candidate| {
            fs::remove_file(candidate.join(".git")).unwrap();
        },
    )
    .unwrap();
    assert_eq!(report_no_git.removed, 0, "{report_no_git:?}");
    assert_eq!(report_no_git.reclaimed_target_bytes, 0, "{report_no_git:?}");
    assert_eq!(
        decision_for(&report_no_git, &nested_wt),
        "protected:git_dir_probe_failed:keep"
    );
    assert!(nested_artifact.is_file());

    // 3. A process entering `wt` while `target/` is being reclaimed stops `git worktree remove`.
    let mid_repo = init_repo_ignoring_target();
    let mid_root = mid_repo.path();
    let mid_head = git(mid_root, &["rev-parse", "HEAD"]);
    let mid_wts = TempDirGuard::new("tofu-wt-toctou-mid-").unwrap();
    let mid_wt = mid_wts.path().join("mid-target");
    git(
        mid_root,
        &[
            "worktree",
            "add",
            "--detach",
            mid_wt.to_str().unwrap(),
            &mid_head,
        ],
    );
    let mid_artifact = seed_target_artifact(&mid_wt);
    let mid_canon = canonicalize_lossy(&mid_wt);
    let mid_report = prune_worktrees_with_hooks(
        mid_root,
        PruneWorktreesOptions { apply: true },
        None,
        || {
            if mid_artifact.exists() {
                Ok(Vec::new())
            } else {
                Ok(vec![mid_canon.clone()])
            }
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(mid_report.errors, 0, "{mid_report:?}");
    assert_eq!(mid_report.removed, 0, "{mid_report:?}");
    assert!(mid_report.reclaimed_target_bytes >= 4096, "{mid_report:?}");
    assert_eq!(
        decision_for(&mid_report, &mid_wt),
        "protected:active_process:keep"
    );
    assert!(mid_wt.is_dir());

    // 4. Orphaned `.removing-*` sweep refreshes `proc_cwds` after the initial snapshot.
    let rem_repo = init_repo();
    let rem_root = rem_repo.path();
    let rem_parent = rem_root.join("data/worktrees");
    fs::create_dir_all(&rem_parent).unwrap();
    let rem_dir = rem_parent.join(".removing-asgn-race-1700000000000");
    fs::create_dir_all(&rem_dir).unwrap();
    let rem_canon = canonicalize_lossy(&rem_dir);
    let rem_calls = AtomicUsize::new(0);
    let rem_report = prune_worktrees_with_hooks(
        rem_root,
        PruneWorktreesOptions { apply: true },
        None,
        || {
            if rem_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Vec::new())
            } else {
                Ok(vec![rem_canon.clone()])
            }
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(rem_report.removed, 0, "{rem_report:?}");
    assert_eq!(
        decision_for(&rem_report, &rem_dir),
        "protected:active_process:keep"
    );
    assert!(rem_dir.is_dir());

    assert!(live_process_cwds().is_ok());
}

#[test]
fn batch_unmerged_commits_deduplicates_and_fails_closed_on_invalid_oid() {
    let repo = init_repo();
    let root = repo.path();
    let base = git(root, &["rev-parse", "HEAD"]);
    git(root, &["checkout", "-qb", "topic"]);
    fs::write(root.join("topic.txt"), "change\n").unwrap();
    git(root, &["add", "topic.txt"]);
    git(root, &["commit", "-qm", "topic"]);
    let tip = git(root, &["rev-parse", "HEAD"]);
    git(root, &["checkout", "-q", "main"]);

    let unmerged = batch_unmerged_commits(root, &[&tip, &tip, &base, &base], None)
        .expect("batch_unmerged_commits");
    assert_eq!(unmerged, HashSet::from([tip]));

    assert_eq!(
        batch_unmerged_commits(root, &["not-a-valid-oid"], None),
        None
    );
}

#[test]
fn prune_worktrees_preserves_worker_worktree_until_assignment_record_settles() {
    let repo = init_repo();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wt_root = root.join("data/worktrees");
    fs::create_dir_all(&wt_root).unwrap();
    let active_wt = wt_root.join("asgn-active");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-active",
            active_wt.to_str().unwrap(),
            &head,
        ],
    );
    let entry = WorktreeEntry {
        path: active_wt.clone(),
        head: Some(head.clone()),
        branch: Some("refs/heads/worker/asgn-active".into()),
        bare: false,
        detached: false,
        locked: false,
        prunable: false,
    };
    assert_eq!(worker_assignment_id(&entry).as_deref(), Some("asgn-active"));
    let active_states = HashMap::from([("asgn-active".to_owned(), WorkerAssignmentState::Active)]);
    assert_eq!(
        active_assignment_reason(&entry, &active_states),
        Some("active_worker_assignment")
    );
    let settled_states =
        HashMap::from([("asgn-active".to_owned(), WorkerAssignmentState::Settled)]);
    assert_eq!(active_assignment_reason(&entry, &settled_states), None);
    assert!(
        tofu_contracts::worker_assignment::assignment_record_is_active(&json!({
            "status": "running",
            "attempt_id": "att-1"
        }))
    );
    assert!(
        tofu_contracts::worker_assignment::assignment_record_is_active(&json!({
            "status": "completed",
            "attempt_id": "att-2",
            "settled_attempt_id": "att-1"
        }))
    );
    assert!(
        !tofu_contracts::worker_assignment::assignment_record_is_active(&json!({
            "status": "completed",
            "attempt_id": "att-2",
            "settled_attempt_id": "att-2"
        }))
    );

    // An unreadable authoritative storage connection fails closed: the
    // clean worker worktree (HEAD is an ancestor of main) is NOT reclaimed.
    fs::write(
        root.join("data/native-storage-connection.json"),
        b"{ not-a-valid-storage-connection",
    )
    .unwrap();
    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(
        decision_for(&dry, &active_wt),
        "protected:worker_assignment_liveness_unavailable:keep"
    );
    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied.removed, 0, "{applied:?}");
    assert_eq!(
        decision_for(&applied, &active_wt),
        "protected:worker_assignment_liveness_unavailable:keep"
    );
    assert!(active_wt.is_dir());
}

#[test]
fn prune_worktrees_without_storage_connection_fails_closed_protecting_worker_worktree() {
    let repo = init_repo();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wt_root = root.join("data/worktrees");
    fs::create_dir_all(&wt_root).unwrap();
    let worker_wt = wt_root.join("asgn-no-connection");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "worker/asgn-no-connection",
            worker_wt.to_str().unwrap(),
            &head,
        ],
    );
    assert!(!root.join("data/native-storage-connection.json").exists());
    assert!(!root.join("data/storage-connection.json").exists());

    // No connection file anywhere -> assignment liveness is Unavailable, so
    // the clean merged worker worktree must be Protected, never reclaimed.
    let env = HashMap::new();
    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, Some(&env)).unwrap();
    assert_eq!(
        decision_for(&dry, &worker_wt),
        "protected:worker_assignment_liveness_unavailable:keep"
    );
    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, Some(&env)).unwrap();
    assert_eq!(applied.removed, 0, "{applied:?}");
    assert_eq!(
        decision_for(&applied, &worker_wt),
        "protected:worker_assignment_liveness_unavailable:keep"
    );
    assert!(worker_wt.is_dir());
}

#[test]
fn storage_connection_file_prefers_explicit_env_over_data_roots() {
    let repo = init_repo();
    let root = repo.path();
    let explicit = root.join("external/native-connection.json");
    fs::create_dir_all(explicit.parent().unwrap()).unwrap();
    fs::write(&explicit, b"{}").unwrap();
    let mut env = HashMap::new();
    env.insert(
        "TOFU_STORAGE_CONNECTION_FILE".into(),
        explicit.to_string_lossy().into_owned(),
    );
    assert_eq!(
        storage_connection_file(root, Some(&env)),
        Some(explicit.clone())
    );
    fs::create_dir_all(root.join("data")).unwrap();
    fs::write(root.join("data/native-storage-connection.json"), b"{}").unwrap();
    assert_eq!(storage_connection_file(root, Some(&env)), Some(explicit));
}

#[test]
fn prune_protects_nested_untracked_files_and_reclaims_empty_untracked_dirs() {
    let repo = init_repo();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-untracked-shape-").unwrap();
    let nested = wts.path().join("nested-untracked");
    let empty = wts.path().join("empty-untracked-dir");
    for path in [&nested, &empty] {
        git(
            root,
            &["worktree", "add", "--detach", path.to_str().unwrap(), &head],
        );
    }
    fs::create_dir_all(nested.join("sub")).unwrap();
    fs::write(nested.join("sub/nested.txt"), "keep\n").unwrap();
    fs::create_dir_all(empty.join("empty-dir")).unwrap();

    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(
        decision_for(&dry, &nested),
        "protected:dirty_working_tree:keep"
    );
    assert_eq!(
        decision_for(&dry, &empty),
        "reclaimable:merged_clean_settled:would_remove"
    );

    let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(
        decision_for(&applied, &nested),
        "protected:dirty_working_tree:keep"
    );
    assert_eq!(
        decision_for(&applied, &empty),
        "removed:merged_clean_settled:removed"
    );
    assert!(nested.join("sub/nested.txt").is_file());
    assert!(!empty.exists());
}

#[cfg(unix)]
#[test]
fn prune_rejects_linked_git_metadata_and_fifo_pointers_without_blocking() {
    use std::os::unix::fs::symlink;

    let repo = init_repo();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-nofollow-git-").unwrap();

    let sym_wt = wts.path().join("sym-dotgit");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            sym_wt.to_str().unwrap(),
            &head,
        ],
    );
    let pointer_copy = wts.path().join("valid-dotgit-pointer");
    fs::write(&pointer_copy, fs::read(sym_wt.join(".git")).unwrap()).unwrap();
    fs::remove_file(sym_wt.join(".git")).unwrap();
    symlink(&pointer_copy, sym_wt.join(".git")).unwrap();

    let back_wt = wts.path().join("sym-admin-gitdir");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            back_wt.to_str().unwrap(),
            &head,
        ],
    );
    let admin = PathBuf::from(git(&back_wt, &["rev-parse", "--absolute-git-dir"]));
    let backlink = admin.join("gitdir");
    let backlink_copy = wts.path().join("saved-admin-gitdir");
    fs::rename(&backlink, &backlink_copy).unwrap();
    symlink(&backlink_copy, &backlink).unwrap();

    let fifo_wt = wts.path().join("fifo-dotgit");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            fifo_wt.to_str().unwrap(),
            &head,
        ],
    );
    let fifo_git = fifo_wt.join(".git");
    fs::remove_file(&fifo_git).unwrap();
    crate::fs_compat::make_fifo(&fifo_git);

    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    for (path, label) in [
        (&sym_wt, "symlinked .git"),
        (&back_wt, "symlinked admin gitdir"),
        (&fifo_wt, "FIFO .git"),
    ] {
        assert_eq!(
            decision_for(&dry, path),
            "protected:git_dir_probe_failed:keep",
            "{label}"
        );
    }
}

#[cfg(unix)]
#[test]
fn packed_refs_rejects_symlink_and_fifo_and_streams_large_regular_files() {
    use std::os::unix::fs::symlink;

    let repo = init_repo();
    let root = repo.path();
    let common = canonicalize_lossy(Path::new(&git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )));
    let wts = TempDirGuard::new("tofu-wt-packed-refs-").unwrap();
    let oid = "0123456789abcdef0123456789abcdef01234567";
    let target = wts.path().join("packed-target");
    fs::write(&target, format!("{oid} refs/heads/from-symlink\n")).unwrap();
    let packed = common.join("packed-refs");
    symlink(&target, &packed).unwrap();
    assert!(
        read_packed_ref_names(&common).is_empty(),
        "symlinked packed-refs must be rejected"
    );
    fs::remove_file(&packed).unwrap();

    crate::fs_compat::make_fifo(&packed);
    let common_for_fifo = common.clone();
    let packed_for_fifo = packed.clone();
    let names = run_fs_probe_without_blocking("packed-refs FIFO", &packed_for_fifo, move || {
        read_packed_ref_names(&common_for_fifo)
    });
    assert!(names.is_empty());
    fs::remove_file(&packed).unwrap();

    let mut large = vec![b'#'; tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1];
    large.push(b'\n');
    large.extend_from_slice(format!("{oid} refs/heads/after-large\n").as_bytes());
    fs::write(&packed, &large).unwrap();
    assert!(
        read_packed_ref_names(&common).contains("refs/heads/after-large"),
        "packed-refs must stream without a size clamp"
    );
}

#[test]
fn prune_parallel_scan_preserves_entry_order_and_catches_late_integration_locks() {
    let repo = init_repo();
    let root = repo.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    let wts = TempDirGuard::new("tofu-wt-parallel-order-").unwrap();
    let paths: Vec<PathBuf> = ["wt-a-intent", "wt-b-dirty", "wt-c-lock", "wt-d-remove"]
        .into_iter()
        .map(|name| wts.path().join(name))
        .collect();
    for path in &paths {
        git(
            root,
            &["worktree", "add", "--detach", path.to_str().unwrap(), &head],
        );
    }
    fs::create_dir_all(paths[1].join("nested")).unwrap();
    fs::write(paths[1].join("nested/dirty.txt"), "keep\n").unwrap();

    let (_main, common, entries) = resolve_repo_roots(root, None).unwrap();
    let expected_paths: Vec<String> = entries
        .iter()
        .map(|entry| entry.path.to_string_lossy().into_owned())
        .collect();
    let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
    assert_eq!(
        dry.entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>(),
        expected_paths,
        "dry-run entries must preserve worktree list order"
    );
    assert_eq!(
        decision_for(&dry, &paths[0]),
        "reclaimable:merged_clean_settled:would_remove"
    );
    assert_eq!(
        decision_for(&dry, &paths[1]),
        "protected:dirty_working_tree:keep"
    );
    assert_eq!(
        decision_for(&dry, &paths[2]),
        "reclaimable:merged_clean_settled:would_remove"
    );
    assert_eq!(
        decision_for(&dry, &paths[3]),
        "reclaimable:merged_clean_settled:would_remove"
    );

    let intent_canon = canonicalize_lossy(&paths[0]);
    let lock_canon = canonicalize_lossy(&paths[2]);
    let meta_dir = common.join("tofu-integration");
    let mut held_locks: Vec<File> = Vec::new();
    let applied = prune_worktrees_with_hooks(
        root,
        PruneWorktreesOptions { apply: true },
        None,
        || Ok(Vec::new()),
        |candidate| {
            fs::create_dir_all(&meta_dir).unwrap();
            let key = integration_key_for(candidate);
            if candidate == intent_canon {
                fs::write(meta_dir.join(format!("{key}.create.json")), "{}\n").unwrap();
            } else if candidate == lock_canon {
                let lock = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(meta_dir.join(format!("{key}.lock")))
                    .unwrap();
                lock.try_lock_exclusive().unwrap();
                held_locks.push(lock);
            }
        },
    )
    .unwrap();
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(
        applied
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>(),
        expected_paths,
        "apply entries must preserve worktree list order"
    );
    assert_eq!(
        decision_for(&applied, &paths[0]),
        "protected:active_integration_intent:keep"
    );
    assert_eq!(
        decision_for(&applied, &paths[1]),
        "protected:dirty_working_tree:keep"
    );
    assert_eq!(
        decision_for(&applied, &paths[2]),
        "protected:active_integration_lease:keep"
    );
    assert_eq!(
        decision_for(&applied, &paths[3]),
        "removed:merged_clean_settled:removed"
    );
    assert!(paths[0].is_dir());
    assert!(paths[1].join("nested/dirty.txt").is_file());
    assert!(paths[2].is_dir());
    assert!(!paths[3].exists());
    drop(held_locks);
}
