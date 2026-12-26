//! Unit tests for `subagent_runner`.

use super::*;
use crate::engine::redaction::ExactValueRedactor;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git_cmd_output(dir, &["init", "--initial-branch=main"]).unwrap();
    git_cmd_output(dir, &["config", "user.name", "Subagent Test"]).unwrap();
    git_cmd_output(dir, &["config", "user.email", "subagent@test.local"]).unwrap();
    git_cmd_output(dir, &["config", "commit.gpgsign", "false"]).unwrap();
    std::fs::write(dir.join("shared.txt"), "header\nbase_line\n").unwrap();
    git_cmd_output(dir, &["add", "shared.txt"]).unwrap();
    git_cmd_output(dir, &["commit", "-m", "initial"]).unwrap();
}

#[test]
fn checkpoint_requires_a_successful_status_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing");
    assert!(auto_checkpoint_worktree(&missing, "w").is_err());
    assert!(settled_worktree_status(&missing, Some("w")).is_err());
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    std::fs::write(repo.join(".git/index"), b"unreadable index").unwrap();
    assert!(auto_checkpoint_worktree(&repo, "w").is_err());
    assert!(settled_worktree_status(&repo, Some("w")).is_err());
    assert!(settled_worktree_status(&repo, None).is_err());
}

#[test]
fn settled_worktree_uses_the_current_head_and_refreshes_after_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    init_repo(repo);
    let base = git_cmd_output(repo, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(
        settled_worktree_status(repo, Some("w")).unwrap(),
        (base.clone(), vec![])
    );
    std::fs::write(repo.join("extra.txt"), "wip").unwrap();
    let (head, dirty) = settled_worktree_status(repo, None).unwrap();
    assert_eq!(head, base);
    assert_eq!(dirty, ["?? extra.txt"]);
    let (tip, dirty) = settled_worktree_status(repo, Some("w")).unwrap();
    assert_ne!(tip, base);
    assert!(dirty.is_empty());
    assert_eq!(tip, git_cmd_output(repo, &["rev-parse", "HEAD"]).unwrap());
    assert_eq!(
        settled_worktree_status(repo, Some("w")).unwrap(),
        (tip, vec![])
    );
}

#[test]
fn worker_registration_serializes_duplicates_and_separates_repositories() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("first");
    let b = tmp.path().join("second");
    init_repo(&a);
    init_repo(&b);
    let root = tmp.path().join("agents");
    let barrier = std::sync::Barrier::new(3);
    let start = |repo: &Path| {
        barrier.wait();
        prepare_subagent_workspace(repo, &root, "run-test", "same", true, None)
    };
    let (one, two, peer) = std::thread::scope(|scope| {
        let one = scope.spawn(|| start(&a));
        let two = scope.spawn(|| start(&a));
        let peer = start(&b).unwrap();
        (one.join().unwrap(), two.join().unwrap(), peer)
    });
    let (worker, error) = match (one, two) {
        (Ok(w), Err(e)) | (Err(e), Ok(w)) => (w, e),
        other => panic!("expected one exclusive registration: {other:?}"),
    };
    assert!(error.contains("already exists"), "{error}");
    assert_ne!(worker.workspace, peer.workspace);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
    for (repo, w) in [(&a, worker), (&b, peer)] {
        assert!(w.workspace.join("shared.txt").is_file());
        assert!(cleanup_subagent_worktree(
            repo,
            &root,
            w.branch.as_deref().unwrap(),
            Some(&w.workspace),
            true,
            false
        )
        .unwrap());
    }
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn worker_registration_never_claims_a_peer_spare() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let peer = tmp.path().join("peer");
    let root = tmp.path().join("agents");
    let spare = root.join(".spare-peer");
    init_repo(&repo);
    git_cmd_output(tmp.path(), &["clone", "--no-hardlinks", "repo", "peer"]).unwrap();
    git_cmd_output(
        &peer,
        &[
            "worktree",
            "add",
            "--detach",
            spare.to_str().unwrap(),
            "HEAD",
        ],
    )
    .unwrap();
    let before = git_cmd_output(&peer, &["worktree", "list", "--porcelain"]).unwrap();
    let worker = prepare_subagent_workspace(&repo, &root, "run-test", "abc", true, None).unwrap();
    assert_eq!(
        git_cmd_output(&peer, &["worktree", "list", "--porcelain"]).unwrap(),
        before
    );
    assert!(spare.join("shared.txt").is_file());
    let common = |path: &Path| {
        git_cmd_output(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap()
    };
    assert_eq!(common(&worker.workspace), common(&repo));
    assert!(cleanup_subagent_worktree(
        &repo,
        &root,
        worker.branch.as_deref().unwrap(),
        Some(&worker.workspace),
        true,
        false
    )
    .unwrap());
    assert!(spare.join("shared.txt").is_file());
}

#[cfg(unix)]
#[test]
fn worker_registration_rejects_a_linked_owner_root() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let peer = tmp.path().join("peer");
    let root = tmp.path().join("agents");
    init_repo(&repo);
    std::fs::create_dir(&peer).unwrap();
    std::os::unix::fs::symlink(&peer, &root).unwrap();
    assert!(prepare_subagent_workspace(&repo, &root, "run-test", "abc", true, None).is_err());
    assert_eq!(std::fs::read_dir(peer).unwrap().count(), 0);
    assert!(git_cmd_output(&repo, &["branch", "--list", "swarm/*"])
        .unwrap()
        .is_empty());
}

#[cfg(unix)]
#[test]
fn worker_registration_preserves_a_dangling_sibling_link() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = tmp.path().join("agents");
    init_repo(&repo);
    std::fs::create_dir(&root).unwrap();
    let link = root.join("swarm-test-abc");
    std::os::unix::fs::symlink("parked-checkout", &link).unwrap();
    let worker = prepare_subagent_workspace(&repo, &root, "run-test", "abc", true, None).unwrap();
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        Path::new("parked-checkout")
    );
    assert_ne!(worker.workspace, link);
}

#[test]
fn swarm_cleanup_checks_identity_before_touching_any_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = tmp.path().join("agents");
    init_repo(&repo);
    let make =
        |name| prepare_subagent_workspace(&repo, &root, "run-test", name, true, None).unwrap();
    let a = make("a");
    let b = make("b");
    let branch = a.branch.as_deref().unwrap();
    let cleanup =
        |ws: &Path, force| cleanup_subagent_worktree(&repo, &root, branch, Some(ws), true, force);
    std::fs::write(a.workspace.join("keep"), b"untracked").unwrap();
    assert!(cleanup(&a.workspace, false).is_err());
    assert!(cleanup(&repo, true).is_err());
    assert!(
        cleanup(&b.workspace, false).is_err(),
        "a sibling is never this branch's workspace"
    );
    assert!(cleanup(&b.workspace, true).is_err());
    assert!(b.workspace.join("shared.txt").is_file());
    assert_eq!(
        std::fs::read(a.workspace.join("keep")).unwrap(),
        b"untracked"
    );
    std::fs::remove_file(a.workspace.join("keep")).unwrap();
    assert!(cleanup(&a.workspace, false).unwrap());
    assert!(!a.workspace.exists());
    assert!(git_cmd_output(&repo, &["rev-parse", "--verify", branch]).is_err());
}

#[test]
fn swarm_cleanup_keep_branch_and_explicit_discard_are_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = tmp.path().join("agents");
    init_repo(&repo);
    for (name, delete) in [("keep", false), ("discard", true)] {
        let w = prepare_subagent_workspace(&repo, &root, "run-test", name, true, None).unwrap();
        let branch = w.branch.as_deref().unwrap();
        if delete {
            std::fs::write(w.workspace.join("dirty"), b"discard").unwrap();
        }
        assert!(cleanup_subagent_worktree(
            &repo,
            &root,
            branch,
            Some(&w.workspace),
            delete,
            delete
        )
        .unwrap());
        assert!(!w.workspace.exists());
        assert_eq!(
            git_cmd_output(&repo, &["rev-parse", "--verify", branch]).is_err(),
            delete
        );
    }
}

#[test]
#[ignore = "manual timing of isolated local Swarm work with a fixed in-process reply"]
fn bench_empty_worker() {
    use std::time::Instant;
    struct Reply;
    impl ProviderPort for Reply {
        fn stream(
            &self,
            _: &ProviderRequest,
            send: &mut dyn FnMut(StreamItem),
            _: &CancelToken,
        ) -> ProviderOutcome {
            send(StreamItem::Text("ok".into()));
            ProviderOutcome::Completed {
                text: "ok".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
                usage: json!({"prompt_tokens": 1, "completion_tokens": 1}),
                reasoning_blocks: vec![],
            }
        }
    }
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let agents = root.path().join("agents");
    init_repo(&repo);
    let redactor = ExactValueRedactor::new([]);
    // Include one cold sample before the same worker count as bench_worker_cleanup.
    for i in 0..=12 {
        let key = format!("w{i}");
        let start = Instant::now();
        let prepared =
            prepare_subagent_workspace(&repo, &agents, "run-777", &key, true, None).unwrap();
        let ready = Instant::now();
        let ws = &prepared.workspace;
        let branch = prepared.branch.as_deref().unwrap();
        let out = run_subagent(SubagentRunConfig {
            provider: &Reply,
            redactor: &redactor,
            owner_user_id: 7,
            conversation_id: "isolated-blank",
            workspace: ws,
            read_only_roots: &[],
            data_root: root.path(),
            task_id: &key,
            model: "fixture",
            role: "coder",
            objective: "Reply ok without writing any files",
            writable: true,
            use_tools: true,
            verification_command: None,
            extra_hooks: vec![],
            storage_client: None,
            registry: None,
            child_frame_id: None,
            cancel: &CancelToken::new(),
            system_prompt_override: None,
        });
        assert_eq!(out.status, "completed", "{:?}", out.error_message);
        assert_eq!(out.rounds_used, 1);
        let _result = out.to_result_json("fixture");
        let settled = Instant::now();
        let (head, dirty) = settled_worktree_status(ws, Some(&key)).unwrap();
        assert_eq!(Some(&head), prepared.base_commit.as_ref());
        assert!(dirty.is_empty());
        let checked = Instant::now();
        assert!(cleanup_subagent_worktree(&repo, &agents, branch, Some(ws), true, false).unwrap());
        let end = Instant::now();
        assert!(!ws.exists());
        eprintln!(
            "worker {i} prepare_us={} run_us={} checkpoint_us={} cleanup_us={} total_us={}",
            (ready - start).as_micros(),
            (settled - ready).as_micros(),
            (checked - settled).as_micros(),
            (end - checked).as_micros(),
            (end - start).as_micros()
        );
    }
    assert!(git_cmd_output(&repo, &["branch", "--list", "swarm/*"])
        .unwrap()
        .is_empty());
}

#[test]
#[ignore = "manual cleanup performance probe in a private repository"]
fn bench_worker_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = tmp.path().join("agents");
    init_repo(&repo);
    let workers = (0..12)
        .map(|i| {
            prepare_subagent_workspace(&repo, &root, "run-test", &format!("w{i}"), true, None)
                .unwrap()
        })
        .collect::<Vec<_>>();
    let start = std::time::Instant::now();
    for w in &workers {
        assert!(cleanup_subagent_worktree(
            &repo,
            &root,
            w.branch.as_deref().unwrap(),
            Some(&w.workspace),
            true,
            false
        )
        .unwrap());
        assert!(!w.workspace.exists());
    }
    eprintln!("cleaned 12 workers in {} us", start.elapsed().as_micros());
    assert_eq!(
        git_cmd_output(&repo, &["branch", "--list", "swarm/*"]).unwrap(),
        ""
    );
}

#[test]
fn standalone_storage_free_subagent_enforces_verification_gate_and_refuses_unverified_land() {
    let root = std::env::temp_dir().join(format!(
        "tofu-subagent-verify-gate-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let repo = root.join("repo");
    let wt_root = root.join("worktrees");
    init_repo(&repo);

    let prepared = prepare_subagent_workspace(&repo, &wt_root, "run-v1", "coder-v", true, None)
        .expect("prepare worktree");
    assert_eq!(
        prepared.base_commit.as_deref(),
        Some(
            git_cmd_output(&repo, &["rev-parse", "HEAD"])
                .unwrap()
                .as_str()
        )
    );
    let branch = prepared.branch.clone().expect("branch");

    // Provider writes a broken file on round 1, tries to settle prematurely
    // on round 2 (vetoed by `before_settle`!), fixes it on round 3, and
    // settles cleanly on round 4 ONLY once `verification_command` exits 0!
    struct VerifyGateProvider {
        step: AtomicUsize,
    }
    impl ProviderPort for VerifyGateProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            let s = self.step.fetch_add(1, Ordering::SeqCst);
            match s {
                0 => {
                    let call = ToolCall {
                        id: "w-bad".into(),
                        name: "write_file".into(),
                        arguments: json!({
                            "path": "check.txt",
                            "content": "BAD\n",
                            "overwrite": true
                        })
                        .to_string(),
                    };
                    on_item(StreamItem::ToolCall(call.clone()));
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![call],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 50, "completion_tokens": 10}),
                        reasoning_blocks: Vec::new(),
                    }
                }
                1 => {
                    let txt = "Done early!".to_owned();
                    on_item(StreamItem::Text(txt.clone()));
                    ProviderOutcome::Completed {
                        text: txt,
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 60, "completion_tokens": 5}),
                        reasoning_blocks: Vec::new(),
                    }
                }
                2 => {
                    assert!(
                        request
                            .messages
                            .last()
                            .is_some_and(|m| m.content.contains("VERIFICATION GATE FAILED")),
                        "must receive deterministic verification failure feedback"
                    );
                    let call = ToolCall {
                        id: "w-good".into(),
                        name: "write_file".into(),
                        arguments: json!({
                            "path": "check.txt",
                            "content": "GOOD\n",
                            "overwrite": true
                        })
                        .to_string(),
                    };
                    on_item(StreamItem::ToolCall(call.clone()));
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![call],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 90, "completion_tokens": 10}),
                        reasoning_blocks: Vec::new(),
                    }
                }
                _ => {
                    let txt = "Fixed check.txt to GOOD.".to_owned();
                    on_item(StreamItem::Text(txt.clone()));
                    ProviderOutcome::Completed {
                        text: txt,
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 110, "completion_tokens": 8}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
    }

    let provider = VerifyGateProvider {
        step: AtomicUsize::new(0),
    };
    let redactor = ExactValueRedactor::new([]);
    let cancel = CancelToken::new();
    let verify_cmd = "grep -qx GOOD check.txt";

    // Zero StorageV2Client, zero ActiveTurnRegistry: 100% standalone!
    let outcome = run_subagent(SubagentRunConfig {
        provider: &provider,
        redactor: &redactor,
        owner_user_id: 1,
        conversation_id: "standalone-conv",
        workspace: &prepared.workspace,
        read_only_roots: &[],
        data_root: &root,
        task_id: "standalone-v1",
        model: "test-model",
        role: "coder",
        objective: "Write GOOD to check.txt",
        writable: true,
        use_tools: true,
        verification_command: Some(verify_cmd),
        extra_hooks: Vec::new(),
        storage_client: None,
        registry: None,
        child_frame_id: None,
        cancel: &cancel,
        system_prompt_override: None,
    });
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.verification_passed, Some(true));
    assert_eq!(outcome.verification_runs, 2);
    assert_eq!(outcome.rounds_used, 4);

    auto_checkpoint_worktree(&prepared.workspace, "coder-v").expect("checkpoint");

    let make_land = |gs: Option<GreenSpineConfig>| VerifiedLandConfig {
        project_path: &repo,
        worktree_root: &wt_root,
        workspace: &prepared.workspace,
        branch: &branch,
        agent_id: "coder-v",
        objective: "Write GOOD to check.txt",
        verification_command: Some(verify_cmd),
        green_spine: gs,
        provider: &provider,
        redactor: &redactor,
        owner_user_id: 1,
        conversation_id: "standalone-conv",
        data_root: &root,
        task_id: "standalone-v1",
        model: "test-model",
        storage_client: None,
        registry: None,
        cancel: &cancel,
    };
    let refused = land_verified_with_conflict_healing(make_land(None), Some(false));
    assert!(
        !refused.landed,
        "auto_land must NEVER merge unverified commits"
    );
    assert!(!repo.join("check.txt").exists());
    let landed = land_verified_with_conflict_healing(
        make_land(Some(GreenSpineConfig {
            check_command: verify_cmd.to_owned(),
            auto_revert: true,
            max_bisect_window: 16,
        })),
        outcome.verification_passed,
    );
    assert!(landed.landed, "verified land must succeed: {landed:?}");
    assert!(landed.green_spine.as_ref().is_some_and(|g| g.passed));
    assert_eq!(
        std::fs::read_to_string(repo.join("check.txt")).unwrap(),
        "GOOD\n"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn parallel_coder_conflict_triggers_rebase_repair_reverify_land_and_green_spine() {
    let root = std::env::temp_dir().join(format!(
        "tofu-subagent-conflict-heal-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let repo = root.join("repo");
    let wt_root = root.join("worktrees");
    init_repo(&repo);

    // Two parallel coders branch from the exact same base commit!
    let ws_a =
        prepare_subagent_workspace(&repo, &wt_root, "run-c1", "coder-a", true, None).expect("ws_a");
    let ws_b =
        prepare_subagent_workspace(&repo, &wt_root, "run-c1", "coder-b", true, None).expect("ws_b");
    let branch_a = ws_a.branch.clone().unwrap();
    let branch_b = ws_b.branch.clone().unwrap();

    // Coder A modifies shared.txt and lands cleanly onto main.
    std::fs::write(ws_a.workspace.join("shared.txt"), "header\nfeature_A\n").unwrap();
    auto_checkpoint_worktree(&ws_a.workspace, "coder-a").unwrap();
    let land_a =
        land_subagent_branch(&repo, &wt_root, &branch_a, None, Some(&ws_a.workspace)).unwrap();
    assert!(land_a.landed);

    // Coder B modified the SAME line in shared.txt -> merge conflict against newly landed Coder A!
    std::fs::write(ws_b.workspace.join("shared.txt"), "header\nfeature_B\n").unwrap();
    auto_checkpoint_worktree(&ws_b.workspace, "coder-b").unwrap();

    // Conflict-repair provider reads conflict context, writes merged content preserving BOTH A and B!
    struct ConflictRepairProvider {
        step: AtomicUsize,
    }
    impl ProviderPort for ConflictRepairProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            let s = self.step.fetch_add(1, Ordering::SeqCst);
            if s == 0 {
                let call = ToolCall {
                    id: "resolve-1".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": "shared.txt",
                        "content": "header\nfeature_A\nfeature_B\n",
                        "overwrite": true
                    })
                    .to_string(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 70, "completion_tokens": 12}),
                    reasoning_blocks: Vec::new(),
                }
            } else {
                let txt = "Resolved conflict keeping both feature_A and feature_B.".to_owned();
                on_item(StreamItem::Text(txt.clone()));
                ProviderOutcome::Completed {
                    text: txt,
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 90, "completion_tokens": 10}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
    }

    let repair_provider = ConflictRepairProvider {
        step: AtomicUsize::new(0),
    };
    let redactor = ExactValueRedactor::new([]);
    let cancel = CancelToken::new();
    let verify_cmd = "grep -qx feature_A shared.txt && grep -qx feature_B shared.txt";

    let report = land_verified_with_conflict_healing(
        VerifiedLandConfig {
            project_path: &repo,
            worktree_root: &wt_root,
            workspace: &ws_b.workspace,
            branch: &branch_b,
            agent_id: "coder-b",
            objective: "Add feature_B to shared.txt",
            verification_command: Some(verify_cmd),
            green_spine: Some(GreenSpineConfig {
                check_command: verify_cmd.to_owned(),
                auto_revert: true,
                max_bisect_window: 16,
            }),
            provider: &repair_provider,
            redactor: &redactor,
            owner_user_id: 1,
            conversation_id: "conv-conflict",
            data_root: &root,
            task_id: "coder-b-task",
            model: "test-model",
            storage_client: None,
            registry: None,
            cancel: &cancel,
        },
        Some(true),
    );

    assert!(
        report.landed,
        "conflict-healing cycle must rebase, repair, re-verify, and land: {report:?}"
    );
    assert!(
        report.rebased_and_healed
            && report.re_verified
            && report.repair_rounds >= 2
            && report.cleaned_worktree
    );
    assert!(report.green_spine.as_ref().is_some_and(|g| g.passed));
    assert_eq!(
        std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
        "header\nfeature_A\nfeature_B\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn clean_rebase_verification_failure_preserves_stdout_stderr_without_conflict_prompt() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let wt_root = root.path().join("worktrees");
    init_repo(&repo);
    let ws_a = prepare_subagent_workspace(&repo, &wt_root, "run-vfail", "a", true, None).unwrap();
    let ws_b = prepare_subagent_workspace(&repo, &wt_root, "run-vfail", "b", true, None).unwrap();
    let (branch_a, branch_b) = (ws_a.branch.clone().unwrap(), ws_b.branch.clone().unwrap());

    // Coder A updates shared.txt line 2 (prereq_line) and lands a.txt=V2 on main.
    // Coder B first commits the identical prereq_line patch on shared.txt, then updates
    // that same line to updated_by_b + adds b.txt=V1.
    // Result: 3-way merge against main hits a textual conflict on shared.txt, triggering
    // rebase healing; `git rebase` skips the identical prereq commit cleanly with ZERO
    // merge conflicts, then post-rebase `verify_cmd` fails because a.txt != b.txt!
    std::fs::write(ws_a.workspace.join("shared.txt"), "header\nprereq_line\n").unwrap();
    std::fs::write(ws_a.workspace.join("a.txt"), "V2\n").unwrap();
    auto_checkpoint_worktree(&ws_a.workspace, "a").unwrap();
    assert!(
        land_subagent_branch(&repo, &wt_root, &branch_a, None, Some(&ws_a.workspace))
            .unwrap()
            .landed
    );
    std::fs::write(ws_b.workspace.join("shared.txt"), "header\nprereq_line\n").unwrap();
    auto_checkpoint_worktree(&ws_b.workspace, "b-prereq").unwrap();
    std::fs::write(ws_b.workspace.join("shared.txt"), "header\nupdated_by_b\n").unwrap();
    std::fs::write(ws_b.workspace.join("b.txt"), "V1\n").unwrap();
    auto_checkpoint_worktree(&ws_b.workspace, "b").unwrap();

    struct VerifyRepairProvider {
        step: AtomicUsize,
        prompts: Mutex<Vec<String>>,
    }
    impl ProviderPort for VerifyRepairProvider {
        fn stream(
            &self,
            req: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _: &CancelToken,
        ) -> ProviderOutcome {
            self.prompts.lock().unwrap().push(
                req.messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
                let call = ToolCall {
                    id: "fix-b".into(),
                    name: "write_file".into(),
                    arguments: json!({"path":"b.txt","content":"V2\n","overwrite":true})
                        .to_string(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                return ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 20, "completion_tokens": 5}),
                    reasoning_blocks: Vec::new(),
                };
            }
            on_item(StreamItem::Text("fixed".into()));
            ProviderOutcome::Completed {
                text: "fixed".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({"prompt_tokens": 20, "completion_tokens": 5}),
                reasoning_blocks: Vec::new(),
            }
        }
    }
    let provider = VerifyRepairProvider {
        step: AtomicUsize::new(0),
        prompts: Mutex::new(Vec::new()),
    };
    let redactor = ExactValueRedactor::new([]);
    let cancel = CancelToken::new();
    let verify_cmd = "diff -u a.txt b.txt || { echo STDOUT_MISMATCH_MARKER; echo STDERR_MISMATCH_MARKER >&2; exit 1; }";
    let report = land_verified_with_conflict_healing(
        VerifiedLandConfig {
            project_path: &repo,
            worktree_root: &wt_root,
            workspace: &ws_b.workspace,
            branch: &branch_b,
            agent_id: "b",
            objective: "keep b.txt aligned",
            verification_command: Some(verify_cmd),
            green_spine: None,
            provider: &provider,
            redactor: &redactor,
            owner_user_id: 1,
            conversation_id: "conv-vfail",
            data_root: root.path(),
            task_id: "b-task",
            model: "test-model",
            storage_client: None,
            registry: None,
            cancel: &cancel,
        },
        Some(true),
    );
    assert!(
        report.landed && report.rebased_and_healed && report.re_verified,
        "{report:?}"
    );
    let prompt0 = &provider.prompts.lock().unwrap()[0];
    assert!(
        prompt0.contains("STDOUT_MISMATCH_MARKER") && prompt0.contains("STDERR_MISMATCH_MARKER"),
        "must preserve verification stdout/stderr: {prompt0}"
    );
    assert!(
        !prompt0.contains("hit a merge conflict"),
        "must not emit false merge-conflict prompt: {prompt0}"
    );
}

#[test]
fn subagent_git_helper_sets_non_interactive_env_and_rejects_truncated_output() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    init_repo(&repo);

    let cmd = build_git_command(&repo, &["status", "--porcelain"]);
    let has_prompt_disabled = cmd
        .get_envs()
        .any(|(k, v)| k == "GIT_TERMINAL_PROMPT" && v.and_then(|s| s.to_str()) == Some("0"));
    assert!(
        has_prompt_disabled,
        "git command must set GIT_TERMINAL_PROMPT=0"
    );

    let mut head_cmd = build_git_command(&repo, &["rev-parse", "HEAD"]);
    let err = run_git_command_bounded(
        &mut head_cmd,
        "git rev-parse HEAD",
        "test_subagent_git_trunc",
        Duration::from_secs(5),
        8,
        true,
    )
    .expect_err("truncated machine-parsed git stdout must be rejected");
    assert!(err.contains("output limit"), "unexpected error: {err}");

    let head = git_cmd_output(&repo, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(head.len(), 40);
    assert!(is_git_worktree(&repo));
    assert!(!auto_checkpoint_worktree(&repo, "agent-a").unwrap());
    std::fs::write(repo.join("new.txt"), "hello\n").unwrap();
    assert!(auto_checkpoint_worktree(&repo, "agent-a").unwrap());
    assert!(!auto_checkpoint_worktree(&repo, "agent-a").unwrap());
    let head2 = git_cmd_output(&repo, &["rev-parse", "HEAD"]).unwrap();
    assert!(is_git_ancestor(&repo, &head, &head2));
    assert!(!is_git_ancestor(&repo, &head2, &head));
    assert!(run_git_rebase_continue(&repo).is_err());

    // Non-machine-parsed output (reject_stdout_truncated = false) returns Ok even when capped.
    let mut head_cmd_unparsed = build_git_command(&repo, &["rev-parse", "HEAD"]);
    let partial = run_git_command_bounded(
        &mut head_cmd_unparsed,
        "git rev-parse HEAD",
        "test_subagent_git_unparsed",
        Duration::from_secs(5),
        8,
        false,
    )
    .unwrap();
    assert_eq!(partial.len(), 8);
}

#[cfg(unix)]
#[test]
fn subagent_git_helper_reports_timeout() {
    let mut slow = Command::new("/bin/sleep");
    slow.arg("1");
    let err = run_git_command_bounded(
        &mut slow,
        "sleep 1",
        "test_subagent_git_timeout",
        Duration::from_millis(80),
        1024,
        true,
    )
    .expect_err("hung subprocess must time out");
    assert!(err.contains("timed out"), "unexpected error: {err}");
}
