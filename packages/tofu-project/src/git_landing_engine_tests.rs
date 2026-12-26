use super::*;

#[test]
fn batch_replies_preserve_binary_bytes_and_reject_partial_or_unexpected_blobs() {
    let raw = b"a blob 3\n\0\n\xff\nb blob 0\n\n";
    assert_eq!(
        parse_blob_batch(raw, &["a", "b"]).unwrap(),
        [&b"\0\n\xff"[..], &[]]
    );
    assert!(parse_blob_batch(raw, &["b", "a"]).is_err());
    assert!(parse_blob_batch(raw, &["a"]).is_err());
    assert!(parse_blob_batch(&raw[..raw.len() - 1], &["a", "b"]).is_err());
    assert!(parse_blob_batch(b"a missing\n", &["a"]).is_err());
}

fn git_run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn generated_integration_families_roots_commands_and_conflicts_classified() {
    assert_eq!(
        gi_output_family("frontend/src/i18n/contract.generated.ts"),
        Some("i18n")
    );
    assert_eq!(gi_output_family("packages/tofu-project/src/lib.rs"), None);
    assert!(gi_vite_graph_path("static/vite"));
    assert!(gi_vite_graph_path("static/vite/assets/app.js"));
    assert!(!gi_vite_graph_path("static/vite2/app.js"));

    let affected = gi_affected_families(&[
        "frontend/src/i18n/locales/en.json".into(),
        "frontend/src/runtime/sections/chat.js".into(),
        "frontend/src/styles/application/main.css".into(),
        "README.md".into(),
    ]);
    assert_eq!(affected, vec!["i18n", "runtime", "styles"]);

    let roots = gi_family_roots(&["i18n".into()]).unwrap();
    assert!(roots.iter().any(|r| r.contains("i18n")), "{roots:?}");

    let bad_fam = gi_family_roots(&["nonexistent_family".into()]).unwrap_err();
    assert_eq!(
        bad_fam,
        ProjectError::Key("unknown generated family: nonexistent_family".into())
    );

    let check_cmd = gi_command("i18n", true, "python3").unwrap();
    assert_eq!(check_cmd[0], "node");
    assert_eq!(check_cmd[2], "--check");
    let write_cmd = gi_command("i18n", false, "python3").unwrap();
    assert_eq!(write_cmd[2], "--write");
    assert!(matches!(
        gi_command("bogus", true, "python3"),
        Err(ProjectError::Key(ref m)) if m.contains("bogus")
    ));

    let classified = gi_classify_conflicts(&[
        "frontend/src/i18n/contract.generated.ts".into(),
        "designs/ui/previews/home.png".into(),
    ])
    .expect("all paths regenerable or preview");
    assert_eq!(classified.0, vec!["i18n"]);
    assert_eq!(classified.1, vec!["designs/ui/previews/home.png"]);
    assert_eq!(
        gi_classify_conflicts(&["packages/tofu-project/src/lib.rs".into()]),
        None
    );

    let cat = gi_catalog();
    assert!(cat["GENERATORS"].is_object());
    assert!(bl_overlap_advice().contains("Uncommitted edits"));
}

#[test]
fn bl_resolve_top_fast_forward_and_in_memory_merge_tree_in_temp_repo() {
    let dir = TempDirGuard::new("landing-engine-unit-").unwrap();
    let root = dir.path();
    git_run(root, &["init", "-b", "main"]);
    git_run(root, &["config", "user.name", "Test"]);
    git_run(root, &["config", "user.email", "test@example.test"]);
    fs::write(root.join("base.txt"), "base\n").unwrap();
    git_run(root, &["add", "base.txt"]);
    git_run(root, &["commit", "-m", "base"]);
    let base_sha = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "-b", "feat"]);
    fs::write(root.join("feat.txt"), "feat\n").unwrap();
    git_run(root, &["add", "feat.txt"]);
    git_run(root, &["commit", "-m", "feat"]);
    let feat_sha = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "main"]);
    let env: HashMap<String, String> = std::env::vars().collect();
    let top_s = root.to_str().unwrap();

    let resolved = bl_resolve_top_and_label_rust(Some(top_s), top_s, "feat", &env).unwrap();
    assert_eq!(resolved["label"], "feat");
    assert_eq!(resolved["is_branch"], true);

    // main -> feat is fast-forwardable
    let ff =
        bl_fast_forward_check_rust(top_s, &base_sha, &feat_sha, "refs/heads/main", &env).unwrap();
    assert_eq!(ff["status"], "ff", "{ff}");
    assert!(ff["tree"].as_str().unwrap().len() == 40);

    // Diverge main with a disjoint change -> not_ff, but clean in-memory merge-tree
    fs::write(root.join("main.txt"), "main\n").unwrap();
    git_run(root, &["add", "main.txt"]);
    git_run(root, &["commit", "-m", "main diverge"]);
    let main_sha = git_run(root, &["rev-parse", "HEAD"]);

    let not_ff =
        bl_fast_forward_check_rust(top_s, &main_sha, &feat_sha, "refs/heads/main", &env).unwrap();
    assert_eq!(not_ff["status"], "not_ff");

    let merged = bl_merge_tree_in_memory_rust(top_s, &main_sha, &feat_sha, &env).unwrap();
    assert_eq!(merged["status"], "ok", "{merged}");
    assert!(merged["tree"].as_str().unwrap().len() == 40);

    // Now create a conflicting branch modifying base.txt on both sides -> conflict detected
    git_run(root, &["checkout", "-b", "conflict-b", &base_sha]);
    fs::write(root.join("base.txt"), "branch-edit\n").unwrap();
    git_run(root, &["add", "base.txt"]);
    git_run(root, &["commit", "-m", "conflict branch"]);
    let conflict_sha = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "main"]);
    fs::write(root.join("base.txt"), "main-edit\n").unwrap();
    git_run(root, &["add", "base.txt"]);
    git_run(root, &["commit", "-m", "main edit"]);
    let main_conflict_sha = git_run(root, &["rev-parse", "HEAD"]);

    let conflicted =
        bl_merge_tree_in_memory_rust(top_s, &main_conflict_sha, &conflict_sha, &env).unwrap();
    assert_eq!(conflicted["status"], "refused", "{conflicted}");
    assert!(
        conflicted["reason"]
            .as_str()
            .unwrap()
            .contains("conflicts with the current branch"),
        "{conflicted}"
    );
    assert!(
        conflicted["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "base.txt"),
        "{conflicted}"
    );
}

#[test]
fn two_tier_integration_ref_lands_with_dirty_overlapping_canonical_and_syncs_safely() {
    let dir = TempDirGuard::new("landing-two-tier-").unwrap();
    let root = dir.path();
    git_run(root, &["init", "-b", "main"]);
    git_run(root, &["config", "user.name", "Test"]);
    git_run(root, &["config", "user.email", "test@example.test"]);
    fs::write(root.join("shared.txt"), "base line\n").unwrap();
    fs::write(root.join("other.txt"), "other\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "initial"]);
    let base_sha = git_run(root, &["rev-parse", "HEAD"]);

    // Worker 1 edits shared.txt on its branch.
    git_run(root, &["checkout", "-b", "worker/asgn-w1"]);
    fs::write(root.join("shared.txt"), "worker 1 change\n").unwrap();
    fs::write(root.join("w1.txt"), "from w1\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "w1 commit"]);
    let w1_sha = git_run(root, &["rev-parse", "HEAD"]);

    // Worker 2 edits a disjoint file from base.
    git_run(root, &["checkout", "-b", "worker/asgn-w2", &base_sha]);
    fs::write(root.join("w2.txt"), "from w2\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "w2 commit"]);
    let w2_sha = git_run(root, &["rev-parse", "HEAD"]);

    // Canonical checkout goes back to main and has dirty overlapping edits on shared.txt!
    git_run(root, &["checkout", "main"]);
    fs::write(root.join("shared.txt"), "human dirty local edit\n").unwrap();

    // Layer 1 lands worker 1 cleanly onto refs/heads/tofu/integration/main without touching working files.
    let r1 = land_to_integration_ref(root, "worker/asgn-w1", "").unwrap();
    assert_eq!(r1["status"], json!("landed_integration"), "{r1}");
    assert_eq!(
        r1["integrationRef"],
        json!("refs/heads/tofu/integration/main")
    );
    assert_eq!(r1["canonicalSynced"], json!(false));
    assert_eq!(r1["canonicalOverlapPaths"], json!(["shared.txt"]));
    let merge1 = r1["mergeCommit"].as_str().unwrap().to_owned();
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).unwrap(),
        "human dirty local edit\n",
        "canonical dirty working file must never be mutated by Layer 1"
    );
    assert_eq!(git_run(root, &["rev-parse", "HEAD"]), base_sha);

    // Layer 1 stacks worker 2 cleanly onto the same integration ref!
    let r2 = land_to_integration_ref(root, "worker/asgn-w2", "").unwrap();
    assert_eq!(r2["status"], json!("landed_integration"), "{r2}");
    let merge2 = r2["mergeCommit"].as_str().unwrap().to_owned();
    assert_ne!(merge2, merge1);
    assert!(git_run(root, &["merge-base", "--is-ancestor", &w1_sha, &merge2]).is_empty());
    assert!(git_run(root, &["merge-base", "--is-ancestor", &w2_sha, &merge2]).is_empty());

    // list_ahead_integration_refs detects the unlanded integration ref ahead of HEAD.
    let ahead = list_ahead_integration_refs(root).unwrap();
    assert_eq!(ahead.len(), 1, "{ahead:?}");
    assert_eq!(
        ahead[0]["integrationRef"],
        json!("refs/heads/tofu/integration/main")
    );
    assert!(ahead[0]["aheadCount"].as_u64().unwrap() >= 2);
    assert_eq!(ahead[0]["canonicalOverlapPaths"], json!(["shared.txt"]));

    // Layer 2 sync detects overlapping dirty edit and returns structured CheckoutConflict without touching working files!
    let conflict = sync_integration_ref_to_checkout(root, "").unwrap();
    assert_eq!(conflict["status"], json!("checkout_conflict"), "{conflict}");
    assert_eq!(conflict["kind"], json!("CheckoutConflict"));
    assert_eq!(conflict["overlappingPaths"], json!(["shared.txt"]));
    assert_eq!(
        conflict["integrationRef"],
        json!("refs/heads/tofu/integration/main")
    );
    assert!(conflict["aheadCount"].as_u64().unwrap() >= 2);
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).unwrap(),
        "human dirty local edit\n"
    );

    // Once the overlapping edit is cleared (keeping an unrelated dirty edit on other.txt), Layer 2 syncs cleanly!
    git_run(root, &["checkout", "--", "shared.txt"]);
    fs::write(root.join("other.txt"), "unrelated human edit\n").unwrap();
    let synced = sync_integration_ref_to_checkout(root, "").unwrap();
    assert_eq!(synced["status"], json!("synced"), "{synced}");
    assert_eq!(synced["canonicalSynced"], json!(true));
    assert_eq!(synced["aheadCount"], json!(0));
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).unwrap(),
        "worker 1 change\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("w1.txt")).unwrap(),
        "from w1\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("w2.txt")).unwrap(),
        "from w2\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("other.txt")).unwrap(),
        "unrelated human edit\n",
        "non-overlapping dirty local edit must be preserved"
    );
    assert!(list_ahead_integration_refs(root).unwrap().is_empty());
}

#[test]
fn synthesize_multi_parent_merge_commit_combines_disjoint_prereqs_and_flags_conflicts() {
    let dir = TempDirGuard::new("landing-multi-prereq-").unwrap();
    let root = dir.path();
    git_run(root, &["init", "-b", "main"]);
    git_run(root, &["config", "user.name", "Test"]);
    git_run(root, &["config", "user.email", "test@example.test"]);
    fs::write(root.join("common.txt"), "base\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "base"]);
    let base_sha = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "-b", "p1", &base_sha]);
    fs::write(root.join("a.txt"), "from p1\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "p1"]);
    let p1 = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "-b", "p2", &base_sha]);
    fs::write(root.join("b.txt"), "from p2\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "p2"]);
    let p2 = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "-b", "p3", &base_sha]);
    fs::write(root.join("common.txt"), "p3 edit\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "p3"]);
    let p3 = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "-b", "p4", &base_sha]);
    fs::write(root.join("common.txt"), "p4 conflicting edit\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "p4"]);
    let p4 = git_run(root, &["rev-parse", "HEAD"]);

    git_run(root, &["checkout", "main"]);

    // Disjoint prereqs p1 + p2 merge cleanly into a multi-parent commit without mutating checkout!
    let combined =
        synthesize_multi_parent_merge_commit(root, "HEAD", &[p1.clone(), p2.clone()]).unwrap();
    assert_eq!(combined["status"], json!("ok"), "{combined}");
    let sha = combined["commit"].as_str().unwrap();
    assert_eq!(git_run(root, &["show", &format!("{sha}:a.txt")]), "from p1");
    assert_eq!(git_run(root, &["show", &format!("{sha}:b.txt")]), "from p2");
    assert_eq!(git_run(root, &["rev-parse", "HEAD"]), base_sha);
    assert!(!root.join("a.txt").exists());
    assert!(!root.join("b.txt").exists());

    // Conflicting prereqs p3 + p4 report typed conflict cleanly!
    let conflict = synthesize_multi_parent_merge_commit(root, "HEAD", &[p3, p4]).unwrap();
    assert_eq!(conflict["status"], json!("conflict"), "{conflict}");
    assert_eq!(conflict["paths"], json!(["common.txt"]));
}
