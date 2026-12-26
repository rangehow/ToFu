use super::*;

fn vec_s(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn classify_git_invocation_distinguishes_readonly_safe_write_tree_destroying_and_unknown() {
    // Read-only invocations
    for args in [
        vec_s(&["status", "--porcelain"]),
        vec_s(&["log", "-n", "5", "--oneline"]),
        vec_s(&["diff", "--cached"]),
        vec_s(&["show", "HEAD:Cargo.toml"]),
        vec_s(&["branch", "--list"]),
        vec_s(&["tag", "-l"]),
        vec_s(&["rev-parse", "HEAD"]),
        vec_s(&["ls-files", "-z"]),
        vec_s(&["config", "--get", "user.name"]),
        vec_s(&["stash", "list"]),
        vec_s(&["worktree", "list"]),
        vec_s(&["clean", "-n"]),
        vec_s(&["clean", "--dry-run", "-d"]),
        vec_s(&["-C", "/repo", "--no-pager", "status"]),
    ] {
        assert_eq!(
            classify_git_invocation(&args, false),
            Some("readonly"),
            "expected readonly for {args:?}"
        );
    }

    // Safe-write invocations
    for args in [
        vec_s(&["add", "src/lib.rs"]),
        vec_s(&["commit", "-m", "msg"]),
        vec_s(&["fetch", "origin"]),
        vec_s(&["push", "origin", "feat"]),
        vec_s(&["branch", "new-branch"]),
        vec_s(&["worktree", "add", "-b", "feat", "/tmp/wt"]),
    ] {
        assert_eq!(
            classify_git_invocation(&args, false),
            Some("safe_write"),
            "expected safe_write for {args:?}"
        );
    }

    // Tree-destroying invocations
    for args in [
        vec_s(&["checkout", "--", "src/lib.rs"]),
        vec_s(&["switch", "main"]),
        vec_s(&["reset", "--hard", "HEAD"]),
        vec_s(&["reset", "--soft", "HEAD~1"]),
        vec_s(&["restore", "src/lib.rs"]),
        vec_s(&["restore", "--staged", "src/lib.rs"]),
        vec_s(&["clean", "-fd"]),
        vec_s(&["clean", "-fdx"]),
        vec_s(&["stash", "push"]),
        vec_s(&["stash", "pop"]),
        vec_s(&["branch", "-D", "old"]),
        vec_s(&["push", "--force", "origin", "main"]),
        vec_s(&["commit", "--amend", "--no-edit"]),
        vec_s(&["rebase", "main"]),
        vec_s(&["merge", "--abort"]),
        vec_s(&["worktree", "remove", "/tmp/wt"]),
        vec_s(&["worktree", "remove", "--force", "/tmp/wt"]),
    ] {
        assert_eq!(
            classify_git_invocation(&args, false),
            Some("tree_destroying"),
            "expected tree_destroying for {args:?}"
        );
    }

    // Dangerous global -c overrides or unknown subcommands yield None (fail closed)
    assert_eq!(
        classify_git_invocation(&vec_s(&["-c", "core.fsmonitor=evil", "status"]), true),
        None
    );
    assert_eq!(
        classify_git_invocation(&vec_s(&["unknown-subcmd"]), true),
        None
    );
}

#[test]
fn worktree_apply_integration_clean_and_grep_helpers_report_exact_evidence() {
    assert_eq!(
        git_worktree_add_destination(&vec_s(&["add", "-b", "feat", "/tmp/wt", "HEAD"])),
        Some("/tmp/wt".into())
    );
    assert_eq!(
        git_worktree_add_destination(&vec_s(&["add", "--detach", "/tmp/wt"])),
        Some("/tmp/wt".into())
    );
    assert_eq!(
        git_worktree_add_destination(&vec_s(&["add", "/tmp/wt"])),
        None
    );

    let rm_lc = git_worktree_lifecycle(&vec_s(&["remove", "--force", "/tmp/wt"])).unwrap();
    assert_eq!(
        rm_lc,
        GitWorktreeLifecycle {
            operation: "remove".into(),
            paths: vec!["/tmp/wt".into()],
            forced: true,
        }
    );
    let mv_lc = git_worktree_lifecycle(&vec_s(&["move", "/tmp/a", "/tmp/b"])).unwrap();
    assert!(!mv_lc.forced);
    assert_eq!(mv_lc.paths, vec!["/tmp/a", "/tmp/b"]);
    assert_eq!(git_worktree_lifecycle(&vec_s(&["remove", "~/wt"])), None);
    assert_eq!(git_worktree_lifecycle(&vec_s(&["list"])), None);

    let apply_ev = git_apply_option_evidence(&vec_s(&["--reject", "--3way", "patch.diff"]));
    assert!(apply_ev
        .risky_options
        .iter()
        .any(|o| o.contains("--reject")));
    assert!(apply_ev.unknown_options.is_empty());

    let merge_ev = git_integration_option_evidence(
        "merge",
        &vec_s(&["--abort", "--strategy-option=theirs", "--weird-opt"]),
    );
    assert!(merge_ev.risky_options.iter().any(|o| o == "--abort"));
    assert!(merge_ev.unknown_options.iter().any(|o| o == "--weird-opt"));

    let unsupported = git_integration_option_evidence("status", &[]);
    assert_eq!(
        unsupported.unknown_options,
        vec!["unsupported integration verb"]
    );

    assert_eq!(classify_git_clean(&vec_s(&["-n", "-d"])), Some("readonly"));
    assert_eq!(
        classify_git_clean(&vec_s(&["-fd"])),
        Some("tree_destroying")
    );
    assert_eq!(
        classify_git_grep(&vec_s(&["-n", "needle", "src/"])),
        Some("readonly")
    );
    assert_eq!(classify_git_grep(&vec_s(&["-O", "vi", "needle"])), None);
    assert_eq!(
        git_hash_object_runs_filters(&vec_s(&["--no-filters", "a"])),
        Some(false)
    );
    assert_eq!(git_hash_object_runs_filters(&vec_s(&["a"])), Some(true));
}

#[test]
fn git_guard_classify_lease_free_and_harden_git_inspections_compose_pipelines() {
    assert_eq!(
        git_guard_classify("git status | head -n 20", true),
        Some("readonly")
    );
    assert_eq!(
        git_guard_classify("git add a.rs && git commit -m ok", true),
        Some("safe_write")
    );
    assert_eq!(
        git_guard_classify("git status && git reset --hard HEAD", true),
        Some("tree_destroying")
    );
    // Redirecting a readonly git command to a file makes it unknown when require_known_segments=true
    assert_eq!(git_guard_classify("git status > out.txt", true), None);
    // GIT_* env overrides fail closed
    assert_eq!(
        git_guard_classify("GIT_CONFIG_PARAMETERS=x git status", true),
        None
    );
    // Dynamic expansion fails closed
    assert_eq!(git_guard_classify("git status $ARGS", true), None);
    // Non-git command returns None
    assert_eq!(git_guard_classify("cargo test", false), None);

    // Lease-free hardening adds --no-optional-locks for read-only inspections
    assert!(!command_requires_workspace_runtime(
        "git status --porcelain"
    ));
    assert!(command_requires_workspace_runtime("git reset --hard HEAD"));
    let hardened = harden_git_inspections("git status --porcelain");
    assert!(
        hardened.contains("--no-optional-locks"),
        "expected --no-optional-locks in {hardened:?}"
    );
    // Heredoc data body is not rewritten
    let heredoc_cmd = "cat <<'EOF'\ngit status\nEOF";
    assert_eq!(harden_git_inspections(heredoc_cmd), heredoc_cmd);
}
