use std::fs;
use std::path::Path;
use std::process::Command;

use git2::{Oid, Repository, Signature};
use tempfile::TempDir;
use tofu_workspace::green_spine;

use tofu_workspace::landing_preview::{preview_landing, PathDisposition};

#[test]
fn landing_preview_distinguishes_mergeable_edits_from_real_overlap() {
    let (dir, repo) = init_repo();
    let baseline = "first\n2\n3\n4\n5\n6\nlast\n";
    for name in ["carry", "overlap", "staged", "clean"] {
        fs::write(dir.path().join(name), baseline).unwrap();
    }
    let mut index = repo.index().unwrap();
    for name in ["carry", "overlap", "staged", "clean"] {
        index.add_path(Path::new(name)).unwrap();
    }
    index.write().unwrap();
    let parent = repo.head().unwrap().peel_to_commit().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let base = repo
        .commit(Some("HEAD"), &sig(), &sig(), "base", &tree, &[&parent])
        .unwrap();
    let base_commit = repo.find_commit(base).unwrap();
    let mut builder = repo.treebuilder(Some(&tree)).unwrap();
    for name in ["carry", "overlap", "staged", "clean"] {
        let blob = repo.blob(b"topic\n2\n3\n4\n5\n6\nlast\n").unwrap();
        builder.insert(name, blob, 0o100644).unwrap();
    }
    let topic_tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let topic = repo
        .commit(None, &sig(), &sig(), "topic", &topic_tree, &[&base_commit])
        .unwrap();

    let carry = "first\n2\n3\n4\n5\n6\nlocal end\n";
    fs::write(dir.path().join("carry"), carry).unwrap();
    fs::write(dir.path().join("overlap"), "local\n2\n3\n4\n5\n6\nlast\n").unwrap();
    fs::write(dir.path().join("staged"), "staged").unwrap();
    index.add_path(Path::new("staged")).unwrap();
    index.write().unwrap();
    let before_index = fs::read(repo.path().join("index")).unwrap();
    let dirty_blob = Oid::hash_object(git2::ObjectType::Blob, carry.as_bytes()).unwrap();
    let plan = preview_landing(dir.path(), &topic.to_string()).unwrap();
    let dispositions: Vec<_> = plan
        .paths
        .iter()
        .map(|p| (p.path.as_str(), p.disposition))
        .collect();
    assert_eq!(
        dispositions,
        vec![
            ("carry", PathDisposition::CarryForward),
            ("clean", PathDisposition::Clean),
            ("overlap", PathDisposition::Overlap),
            ("staged", PathDisposition::Staged),
        ]
    );
    assert!(!plan.no_observed_blockers);
    assert_eq!(repo.head().unwrap().target(), Some(base));
    assert_eq!(fs::read(repo.path().join("index")).unwrap(), before_index);
    assert_eq!(fs::read_to_string(dir.path().join("carry")).unwrap(), carry);
    assert!(repo.find_blob(dirty_blob).is_err());
}

fn sig() -> Signature<'static> {
    Signature::now("Test Author", "test@tofu.local").unwrap()
}

fn init_repo() -> (TempDir, Repository) {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    {
        let mut index = repo.index().unwrap();
        fs::write(dir.path().join("README.md"), "init\n").unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let s = sig();
        repo.commit(Some("HEAD"), &s, &s, "initial commit", &tree, &[])
            .unwrap();
    }
    (dir, repo)
}

fn commit_branch_and_merge(
    repo: &Repository,
    branch: &str,
    owner: &str,
    user_id: i64,
    file: &str,
    content: &str,
) -> (Oid, Oid) {
    let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
    let base_tree = head_commit.tree().unwrap();
    let blob_id = repo.blob(content.as_bytes()).unwrap();
    let mut tb = repo.treebuilder(Some(&base_tree)).unwrap();
    tb.insert(file, blob_id, 0o100644).unwrap();
    let branch_tree_id = tb.write().unwrap();
    let branch_tree = repo.find_tree(branch_tree_id).unwrap();
    let s = sig();
    let tip_oid = repo
        .commit(
            None,
            &s,
            &s,
            &format!("work on {branch}"),
            &branch_tree,
            &[&head_commit],
        )
        .unwrap();
    let tip_commit = repo.find_commit(tip_oid).unwrap();
    let merge_msg = format!(
        "Merge branch '{branch}' into main\n\nTofu-Lane-Branch: {branch}\nTofu-Lane-Owner: {owner}\nTofu-Lane-User-Id: {user_id}\n"
    );
    let head_ref_name = repo.head().unwrap().name().unwrap().to_string();
    let merge_oid = repo
        .commit(
            Some(&head_ref_name),
            &s,
            &s,
            &merge_msg,
            &branch_tree,
            &[&head_commit, &tip_commit],
        )
        .unwrap();
    (tip_oid, merge_oid)
}

#[test]
fn plan_batch_bootstraps_tracks_provenance_and_cas_advances() {
    let (dir, repo) = init_repo();
    let base_oid = repo.head().unwrap().peel_to_commit().unwrap().id();

    // First plan bootstraps refs/tofu/verified at HEAD.
    let first = green_spine::plan_batch(dir.path(), None, false).unwrap();
    assert!(first.bootstrapped);
    assert!(first.up_to_date);
    assert_eq!(first.base_sha, base_oid.to_string());

    // Land 3 branches.
    let (_t1, m1) = commit_branch_and_merge(&repo, "feat/a", "conv-a", 1, "a.txt", "alpha\n");
    let (_t2, m2) = commit_branch_and_merge(&repo, "feat/b", "conv-b", 2, "b.txt", "beta\n");
    let (_t3, m3) = commit_branch_and_merge(&repo, "feat/c", "conv-c", 3, "c.txt", "gamma\n");

    let batch = green_spine::plan_batch(dir.path(), None, true).unwrap();
    assert!(!batch.up_to_date);
    assert!(!batch.bootstrapped);
    assert_eq!(batch.base_sha, base_oid.to_string());
    assert_eq!(batch.head_sha, m3.to_string());
    assert_eq!(batch.commits.len(), 3);
    assert_eq!(batch.commits[0].sha, m1.to_string());
    assert_eq!(batch.commits[0].branch.as_deref(), Some("feat/a"));
    assert_eq!(batch.commits[0].owner_conversation.as_deref(), Some("conv-a"));
    assert_eq!(batch.commits[0].owner_user_id, Some(1));
    assert_eq!(batch.commits[1].sha, m2.to_string());
    assert_eq!(batch.commits[2].sha, m3.to_string());
    assert_eq!(batch.changed_paths, vec!["a.txt", "b.txt", "c.txt"]);

    // Stale expected_base must be rejected by CAS.
    let stale = green_spine::advance_verified(
        dir.path(),
        Some(&m1.to_string()),
        &m3.to_string(),
        None,
        Some("stale"),
    );
    assert!(stale.is_err());

    // Matching expected_base advances verified ref cleanly.
    let advanced = green_spine::advance_verified(
        dir.path(),
        Some(&base_oid.to_string()),
        &m3.to_string(),
        None,
        Some("all green"),
    )
    .unwrap();
    assert!(advanced.ok);
    assert_eq!(advanced.verified_sha, m3.to_string());
    assert_eq!(advanced.state.status, "idle");

    let status = green_spine::status(dir.path(), None).unwrap();
    assert_eq!(status.unverified_count, 0);
    assert_eq!(status.verified_sha.as_deref(), Some(m3.to_string().as_str()));
}

#[test]
fn bisect_isolates_culprit_in_ologn_and_aborts_on_preexisting_failure() {
    let (dir, repo) = init_repo();
    let base_oid = repo.head().unwrap().peel_to_commit().unwrap().id();
    let mut merges = Vec::new();
    for idx in 1..=8 {
        let (_tip, merge_oid) = commit_branch_and_merge(
            &repo,
            &format!("feat/lane-{idx}"),
            &format!("conv-{idx}"),
            idx,
            &format!("f{idx}.txt"),
            &format!("payload {idx}\n"),
        );
        merges.push(merge_oid.to_string());
    }
    let head_sha = merges.last().unwrap().clone();
    // Culprit is index 5 (1-based: feat/lane-5, spine index 5).
    let culprit_idx = 5usize;

    let mut step = green_spine::bisect_start(
        dir.path(),
        &base_oid.to_string(),
        &head_sha,
        vec!["tests/test_sample.py::test_regression".to_string()],
        None,
    )
    .unwrap();
    assert_eq!(step.outcome, "probing");
    assert_eq!(step.phase, "verify-base");
    assert_eq!(step.probe_sha.as_deref(), Some(base_oid.to_string().as_str()));

    let mut probes = 0usize;
    while step.outcome == "probing" {
        probes += 1;
        let idx = step.probe_index.unwrap();
        let verdict = if idx < culprit_idx { "pass" } else { "fail" };
        step = green_spine::bisect_record(
            dir.path(),
            step.probe_sha.as_deref().unwrap(),
            verdict,
            None,
        )
        .unwrap();
    }

    assert_eq!(step.outcome, "culprit-found");
    // 1 base check + ceil(log2(8)) = 4 total probes!
    assert_eq!(probes, 4);
    let culprit = step.culprit.unwrap();
    assert_eq!(culprit.sha, merges[culprit_idx - 1]);
    assert_eq!(culprit.branch.as_deref(), Some("feat/lane-5"));
    assert_eq!(culprit.owner_conversation.as_deref(), Some("conv-5"));
    assert_eq!(culprit.owner_user_id, Some(5));

    // Pre-existing failure on base must abort instead of blaming anyone.
    let base_fail_start = green_spine::bisect_start(
        dir.path(),
        &base_oid.to_string(),
        &head_sha,
        vec!["tests/test_flaky.py::test_preexisting".to_string()],
        None,
    )
    .unwrap();
    let aborted = green_spine::bisect_record(
        dir.path(),
        base_fail_start.probe_sha.as_deref().unwrap(),
        "fail",
        None,
    )
    .unwrap();
    assert_eq!(aborted.outcome, "preexisting-failure");
    assert!(aborted.culprit.is_none());
}

#[test]
fn in_memory_merge_and_object_only_revert_preserve_siblings() {
    let (dir, repo) = init_repo();
    let base_commit = repo.head().unwrap().peel_to_commit().unwrap();
    let s = sig();

    // Test in_memory_merge clean + conflict.
    let make_commit = |file: &str, content: &str| -> Oid {
        let base_tree = base_commit.tree().unwrap();
        let blob = repo.blob(content.as_bytes()).unwrap();
        let mut tb = repo.treebuilder(Some(&base_tree)).unwrap();
        tb.insert(file, blob, 0o100644).unwrap();
        let tid = tb.write().unwrap();
        let tree = repo.find_tree(tid).unwrap();
        repo.commit(None, &s, &s, file, &tree, &[&base_commit]).unwrap()
    };
    let c_left = make_commit("left.txt", "left\n");
    let c_right = make_commit("right.txt", "right\n");
    let c_conflict = make_commit("left.txt", "conflict\n");

    let clean = green_spine::in_memory_merge(dir.path(), &c_left.to_string(), &c_right.to_string())
        .unwrap();
    assert!(clean.clean);
    assert!(clean.tree.is_some());
    assert!(clean.conflicts.is_empty());

    let conflicted =
        green_spine::in_memory_merge(dir.path(), &c_left.to_string(), &c_conflict.to_string())
            .unwrap();
    assert!(!conflicted.clean);
    assert!(conflicted.tree.is_none());
    assert_eq!(conflicted.conflicts.len(), 1);
    assert_eq!(conflicted.conflicts[0].path, "left.txt");

    // Land 3 merges on HEAD, revert ONLY middle merge (#2), verify #1 and #3 survive!
    let (_t1, _m1) = commit_branch_and_merge(&repo, "feat/good-1", "conv-1", 1, "good1.txt", "ok1\n");
    let (t2, m2) = commit_branch_and_merge(&repo, "feat/bad-2", "conv-2", 2, "bad2.txt", "boom\n");
    let (_t3, m3) = commit_branch_and_merge(&repo, "feat/good-3", "conv-3", 3, "good3.txt", "ok3\n");

    let revert = green_spine::prepare_revert_commit(
        dir.path(),
        &m2.to_string(),
        Some(&m3.to_string()),
        "tests/test_bad.py::test_fail",
        true,
    )
    .unwrap();
    assert!(revert.ok);
    assert_eq!(revert.status, "prepared");
    assert_eq!(revert.onto, m3.to_string());
    // Live HEAD must NOT have moved yet (caller publishes atomically).
    assert_eq!(repo.head().unwrap().peel_to_commit().unwrap().id(), m3);

    // Inspect the prepared revert commit's tree: good1.txt & good3.txt stay, bad2.txt is gone!
    let rev_oid = Oid::from_str(revert.revert_commit.as_deref().unwrap()).unwrap();
    let rev_commit = repo.find_commit(rev_oid).unwrap();
    let rev_tree = rev_commit.tree().unwrap();
    assert!(rev_tree.get_name("good1.txt").is_some());
    assert!(rev_tree.get_name("good3.txt").is_some());
    assert!(rev_tree.get_name("bad2.txt").is_none());
    let msg = rev_commit.message().unwrap();
    assert!(msg.contains(&format!("Tofu-Revert-Of: {m2}")));
    assert!(msg.contains("Tofu-Lane-Owner: conv-2"));
    assert!(msg.contains("Tofu-Lane-User-Id: 2"));

    // Repair branch must point to culprit^2 (the lane tip t2) for immediate agent resume!
    let repair_name = revert.repair_branch.unwrap();
    assert!(repair_name.starts_with("repair/feat-bad-2-"));
    let repair_ref = repo.find_branch(&repair_name, git2::BranchType::Local).unwrap();
    assert_eq!(repair_ref.get().peel_to_commit().unwrap().id(), t2);
}

#[test]
fn worktree_audit_classifies_and_prunes_only_safe_orphans() {
    let (dir, repo) = init_repo();
    let common = repo.commondir().to_path_buf();
    let trunk_oid = repo.head().unwrap().peel_to_commit().unwrap().id();
    let wt_admin = common.join("worktrees");
    fs::create_dir_all(&wt_admin).unwrap();

    // 1. Missing directory orphan -> safe to prune.
    let missing_admin = wt_admin.join("dead-orphan");
    fs::create_dir_all(&missing_admin).unwrap();
    fs::write(
        missing_admin.join("gitdir"),
        format!("{}/.git\n", dir.path().join("gone-dir").display()),
    )
    .unwrap();
    fs::write(missing_admin.join("HEAD"), format!("{trunk_oid}\n")).unwrap();

    // 2. Clean task worktree under data/integration/worktrees/ -> owned by delivery
    //    reclamation, NEVER deleted by worktree_audit without DB lease proof.
    let task_wt = dir.path().join("data/integration/worktrees/task-done");
    fs::create_dir_all(task_wt.parent().unwrap()).unwrap();
    repo.worktree("task-done", &task_wt, None).unwrap();

    // 3. Active bound worktree -> MUST NEVER be pruned.
    let bound_wt = dir.path().join("data/integration/worktrees/task-bound");
    repo.worktree("task-bound", &bound_wt, None).unwrap();
    let ws_dir = common.join("tofu-workspaces");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::write(
        ws_dir.join("conv1.json"),
        serde_json::json!({ "root": bound_wt.to_string_lossy() }).to_string(),
    )
    .unwrap();

    // 4. Dirty task worktree -> MUST NEVER be pruned.
    let dirty_wt = dir.path().join("data/integration/worktrees/task-dirty");
    repo.worktree("task-dirty", &dirty_wt, None).unwrap();
    fs::write(dirty_wt.join("uncommitted.txt"), "keep me\n").unwrap();

    // 5. Detached clean temporary worktree under temp_dir -> safe to prune.
    let temp_wt = dir.path().join("detached-temp");
    let mut wt_opts = git2::WorktreeAddOptions::new();
    wt_opts.checkout_existing(false);
    repo.worktree("detached-temp", &temp_wt, None).unwrap();
    // Detach HEAD of temp_wt at trunk_oid so it is a detached temp orphan.
    fs::write(wt_admin.join("detached-temp").join("HEAD"), format!("{trunk_oid}\n")).unwrap();

    // Dry-run first: nothing removed.
    let dry = green_spine::worktree_audit(dir.path(), false).unwrap();
    assert_eq!(dry.total, 5);
    assert_eq!(dry.pruned_count, 0);
    assert_eq!(dry.by_class.get("missing-directory"), Some(&1));
    assert_eq!(dry.by_class.get("task-worktree-clean"), Some(&1));
    assert_eq!(dry.by_class.get("active-bound"), Some(&1));
    assert_eq!(dry.by_class.get("dirty"), Some(&1));
    assert_eq!(dry.by_class.get("merged-clean-temp-orphan"), Some(&1));

    // Prune: removes ONLY dead-orphan and detached-temp; keeps task-done, bound, dirty!
    let pruned = green_spine::worktree_audit(dir.path(), true).unwrap();
    assert_eq!(pruned.pruned_count, 2);
    assert!(!missing_admin.exists());
    assert!(!temp_wt.exists());
    assert!(!wt_admin.join("detached-temp").exists());
    assert!(task_wt.exists());
    assert!(bound_wt.exists());
    assert!(dirty_wt.exists());
}

#[test]
fn tofu_land_cli_runs_without_system_git_on_path() {
    let (dir, _repo) = init_repo();
    let bin = env!("CARGO_BIN_EXE_tofu-land");
    let out = Command::new(bin)
        .env("PATH", "")
        .args(["--repo", dir.path().to_str().unwrap(), "plan-batch"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["bootstrapped"], true);
    assert_eq!(parsed["upToDate"], true);
}
