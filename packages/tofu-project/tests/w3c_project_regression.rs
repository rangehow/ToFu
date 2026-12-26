//! Regression tests for Wave 3 Track W3C (`tofu-project` P0/P1/P2 fixes).

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::json;
use tofu_project::command_targets::{
    command_checkout_mutation, is_destructive_command, readonly_command_verdict,
};
use tofu_project::dag_rpc;
use tofu_project::dangerous_cmd::{dangerous_command_rule, is_dangerous_command};
use tofu_project::delivery_verify_core::ps_ensure_shim_dir;
use tofu_project::edit_text::{compute_diff, compute_diff_in_line_range};
use tofu_project::git_classify::git_guard_classify;
use tofu_project::git_lanes_engine;
use tofu_project::green_spine::{
    drain_pending_green_spine_sweeps, enqueue_green_spine_sweep, green_spine_sweep_receipt,
    verify_and_bisect_green_spine, GreenSpineConfig, GreenSpineSweepStatus, GreenSpineSweepTrigger,
};
use tofu_project::post_edit_checks::toml_parses;
use tofu_project::run_cmd_core::{maybe_wrap_rm_with_trash, parse_safe_file_find_command};
use tofu_project::shell_find_core::shell_find;
use tofu_project::shell_lex::{removed_quotes, shell_words};
use tofu_project::worktree_prune::classify_worker_assignment_disposition;

struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> std::io::Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = base.join(format!("{prefix}{pid}-{n}"));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create temp dir",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "ToFu")
        .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
        .env("GIT_COMMITTER_NAME", "ToFu")
        .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn dag_watchdog_sweep_emits_canonical_effects_with_aborts_spawns_and_wake() {
    let compiled = dag_rpc::compile_and_pump(&json!({
        "project_path": "/repo",
        "dag_revision": 3,
        "max_parallel_slots": 2,
        "now_ms": 1_000,
        "specs": [
            {
                "nodeId": "a",
                "title": "A",
                "promptSpec": "Build A",
                "dependsOn": [],
                "readScopes": [],
                "writeScopes": ["src/a"],
                "acceptanceChecks": ["cargo test"],
                "maxRetries": 1
            },
            {
                "nodeId": "b",
                "title": "B",
                "promptSpec": "Build B",
                "dependsOn": ["a"],
                "readScopes": ["src/a"],
                "writeScopes": ["src/b"],
                "acceptanceChecks": ["cargo test"],
                "maxRetries": 0
            }
        ]
    }))
    .expect("compile_and_pump");

    let running = dag_rpc::mark_running(&json!({
        "nodes": compiled["nodes"],
        "node_id": "a",
        "worker_conv_id": "conv-a-1",
        "attempt_id": "att-1",
        "now_ms": 2_000
    }))
    .expect("mark_running");

    // 1. First stall: retries remain -> requeues + aborts old conv + spawns new attempt in `effects`.
    let sweep1 = dag_rpc::watchdog_sweep(&json!({
        "project_path": "/repo",
        "dag_revision": 3,
        "max_parallel_slots": 2,
        "now_ms": 500_000,
        "nodes": running["nodes"]
    }))
    .expect("watchdog_sweep 1");

    let effects1 = sweep1
        .get("effects")
        .expect("canonical effects payload must exist");
    let aborts1 = effects1["abortCommands"].as_array().expect("abortCommands");
    assert_eq!(aborts1.len(), 1);
    assert_eq!(aborts1[0]["nodeId"], "a");
    assert_eq!(aborts1[0]["workerConvId"], "conv-a-1");

    let spawns1 = effects1["spawnCommands"].as_array().expect("spawnCommands");
    assert_eq!(spawns1.len(), 1);
    assert_eq!(spawns1[0]["nodeId"], "a");
    assert_eq!(
        sweep1["spawn_commands"].as_array().map(Vec::len),
        Some(1),
        "legacy top-level spawn_commands stays compatible"
    );
    assert!(effects1["coordinatorWake"].is_null());

    // 2. Mark retry running, then stall again -> exhausts retries -> poisons `b` and wakes coordinator.
    let running2 = dag_rpc::mark_running(&json!({
        "nodes": sweep1["nodes"],
        "node_id": "a",
        "worker_conv_id": "conv-a-2",
        "attempt_id": "att-2",
        "now_ms": 501_000
    }))
    .expect("mark_running retry");

    let sweep2 = dag_rpc::watchdog_sweep(&json!({
        "project_path": "/repo",
        "dag_revision": 3,
        "max_parallel_slots": 2,
        "now_ms": 1_500_000,
        "nodes": running2["nodes"]
    }))
    .expect("watchdog_sweep 2");

    let effects2 = &sweep2["effects"];
    assert_eq!(
        effects2["abortCommands"][0]["workerConvId"],
        json!("conv-a-2")
    );
    assert_eq!(
        sweep2["nodes"]["b"]["state"]["blocker"]["code"],
        json!("WAIT_FAILED_UPSTREAM")
    );
    assert_eq!(
        effects2["coordinatorWake"]["wake_reason"],
        json!("dag_all_terminal")
    );
}

#[test]
fn edit_text_handles_overlapping_replace_all_crlf_and_line_range_reverse_patch() {
    // 1. Overlapping multi-line replace_all on trailing-whitespace & indent-tolerant rungs
    //    must never panic or corrupt replacement output.
    let content = "  a  \n  a  \n  a  \n";
    let res = compute_diff(content, "a.txt", "  a\n  a", "  X", true);
    assert_eq!(res["ok"], json!(true), "res={res:?}");
    assert_eq!(res["new_content"], json!("  X\n  a  \n"));

    let shrink = "    x\n    x\n    x\n";
    let res2 = compute_diff(shrink, "b.txt", "x\nx", "Y", true);
    assert_eq!(res2["ok"], json!(true), "res2={res2:?}");
    assert_eq!(res2["new_content"], json!("    Y\n    x\n"));

    // 2. CRLF preservation on non-exact fallback rung (trailing-whitespace strip).
    let crlf_content = "alpha   \r\nbeta\r\ngamma\r\n";
    let crlf_res = compute_diff(crlf_content, "c.txt", "alpha\nbeta", "ALPHA\nbeta", false);
    assert_eq!(crlf_res["ok"], json!(true), "crlf_res={crlf_res:?}");
    assert_eq!(crlf_res["new_content"], json!("ALPHA\r\nbeta\r\ngamma\r\n"));

    // 3. compute_diff_in_line_range emits reverse_patch that uniquely round-trips
    //    against the FULL file (even when duplicate lines exist outside the range).
    let full = "dup\nline2\ndup\nline4\n";
    let ranged = compute_diff_in_line_range(
        full,
        "d.txt",
        "dup",
        "DUP_IN_RANGE",
        false,
        Some(3),
        Some(4),
    );
    assert_eq!(ranged["ok"], json!(true), "ranged={ranged:?}");
    let new_text = ranged["new_content"].as_str().expect("new_content");
    assert_eq!(new_text, "dup\nline2\nDUP_IN_RANGE\nline4\n");
    let rev_search = ranged["reverse_patch"]["search"]
        .as_str()
        .expect("rev search");
    let rev_replace = ranged["reverse_patch"]["replace"]
        .as_str()
        .expect("rev replace");
    assert_eq!(
        new_text.replacen(rev_search, rev_replace, 1),
        full,
        "reverse_patch must accurately revert full file"
    );
    assert_eq!(
        new_text.matches(rev_search).count(),
        1,
        "reverse_patch search must uniquely match full file"
    );
}

#[test]
fn toml_validator_rejects_non_ascii_unicode_escape_without_panicking() {
    // Multi-byte UTF-8 right after `\u` previously sliced mid-character and panicked.
    let (ok, err) = toml_parses("k = \"\\u中\"");
    assert!(!ok);
    assert!(err.is_some());

    let (ok2, err2) = toml_parses("k = \"\\U🎉abc\"");
    assert!(!ok2);
    assert!(err2.is_some());
}

#[test]
fn shell_git_and_dangerous_cmd_guards_block_bypass_vectors() {
    // ANSI-C quoting in shell_lex
    assert_eq!(removed_quotes("$'git'").expect("ansi-c"), "git");
    assert_eq!(removed_quotes("$'\\x67\\x69\\x74'").expect("hex"), "git");
    let words = shell_words("$'git' reset --hard", true, false).expect("shell_words");
    assert_eq!(words[0].text, "git");

    // git_classify bypass vectors
    assert_eq!(
        git_guard_classify("env -u FOO git reset --hard", false),
        Some("tree_destroying")
    );
    assert_eq!(
        git_guard_classify("env -S 'git reset --hard'", false),
        Some("tree_destroying")
    );
    assert_eq!(
        git_guard_classify("$'git' reset --hard", false),
        Some("tree_destroying")
    );
    assert_eq!(
        git_guard_classify("$'\\x67\\x69\\x74' checkout -- .", false),
        Some("tree_destroying")
    );
    assert_eq!(
        git_guard_classify("echo $(git reset --hard)", false),
        Some("tree_destroying")
    );
    assert_eq!(git_guard_classify("git status > /dev/null.txt", true), None);

    // dangerous_cmd bypass vectors
    assert!(dangerous_command_rule("builtin -- eval reboot").is_some());
    assert!(is_dangerous_command("cat img > //dev/sda"));
    assert!(is_dangerous_command("cat img > /dev/./sda1"));
    assert!(is_dangerous_command("echo reboot | (sh)"));
    assert!(is_dangerous_command("echo 'mkfs /dev/sda' | ( (bash) )"));

    // command_targets bypass vectors
    assert_eq!(readonly_command_verdict("echo hi > /dev/null"), "read-only");
    assert_eq!(
        readonly_command_verdict("echo hi > /dev/null.txt"),
        "writes"
    );
    assert_eq!(readonly_command_verdict("find . -delete"), "writes");
    assert_eq!(readonly_command_verdict("find . -exec rm {} ;"), "writes");
    assert_eq!(
        readonly_command_verdict("sed --in-place 's/a/b/' file.txt"),
        "writes"
    );
    assert_eq!(
        readonly_command_verdict("gawk -i inplace '{print}' file.txt"),
        "writes"
    );
    assert_eq!(readonly_command_verdict("sort -o out.txt in.txt"), "writes");
    assert_eq!(readonly_command_verdict("yq -i '.a = 1' f.yml"), "writes");
    assert_eq!(readonly_command_verdict("find . -name '*.rs'"), "read-only");
    assert_eq!(readonly_command_verdict("sed -n '1,5p' f.txt"), "read-only");
    assert_eq!(readonly_command_verdict("yq '.a' f.yml"), "read-only");
    assert!(is_destructive_command("find . -delete"));
    assert!(command_checkout_mutation("sed --in-place 's/a/b/' f", "."));
    assert!(command_checkout_mutation("yq -i '.a=1' f.yml", "."));
}

#[test]
fn find_fast_path_emits_both_legacy_and_core_rs_keys() {
    let plan = parse_safe_file_find_command("find sub -name '*.rs' | sort | head -n 3")
        .expect("find plan");
    assert_eq!(plan["path"], json!("sub"));
    assert_eq!(plan["root"], json!("sub"));
    assert_eq!(
        plan["tail_ops"],
        json!([{"op": "sort"}, {"op": "head", "n": 3}])
    );

    let tmp = TempDirGuard::new("tofu-find-core-").expect("tmp");
    fs::write(tmp.path().join("a.rs"), "fn a() {}\n").unwrap();
    let res = shell_find(
        tmp.path().to_str().unwrap(),
        ".",
        &["*.rs".to_owned()],
        true,
        "f",
        None,
        0,
        None,
        100,
        5,
    )
    .expect("shell_find");
    assert_eq!(res["exhausted"], json!(false));
    assert_eq!(res["truncated"], json!(false));
}

#[cfg(unix)]
#[test]
fn rm_trash_wrapper_and_sandbox_shim_prevent_injection_and_relative_escape() {
    let tmp = TempDirGuard::new("tofu-rm-shim-").expect("tmp");
    let marker = tmp.path().join("pwned");
    // Hostile workspace directory name with command substitution syntax
    let hostile_ws = tmp.path().join(format!("ws$(touch {})", marker.display()));
    fs::create_dir_all(&hostile_ws).unwrap();
    fs::write(hostile_ws.join("-dashfile"), "hi").unwrap();
    fs::create_dir_all(hostile_ws.join("keepdir")).unwrap();

    // 1. Shell metacharacters in cwd must NOT execute on rm wrapper invocation.
    let wrapped = maybe_wrap_rm_with_trash(
        "rm -- -dashfile",
        hostile_ws.to_str().unwrap(),
        ".tofu_trash",
        0,
        true,
    );
    let status = Command::new("sh")
        .args(["-c", &wrapped])
        .current_dir(&hostile_ws)
        .status()
        .expect("run wrapped rm");
    assert!(status.success(), "rm -- -dashfile should succeed");
    assert!(
        !marker.exists(),
        "command substitution in cwd must never execute"
    );
    assert!(
        !hostile_ws.join("-dashfile").exists(),
        "-dashfile should be moved to trash"
    );

    // 2. `rm keepdir` without -r must fail non-zero and preserve directory.
    let wrapped_dir = maybe_wrap_rm_with_trash(
        "rm keepdir",
        hostile_ws.to_str().unwrap(),
        ".tofu_trash",
        0,
        true,
    );
    let status_dir = Command::new("sh")
        .args(["-c", &wrapped_dir])
        .current_dir(&hostile_ws)
        .status()
        .expect("run wrapped rm dir");
    assert!(!status_dir.success(), "rm dir without -r must fail");
    assert!(hostile_ws.join("keepdir").is_dir());

    // 3. Sandbox shim refuses `../../outside` relative traversal outside $TOFU_WS.
    let ws = tmp.path().join("sandbox_ws");
    let sub = ws.join("nested");
    let outside = tmp.path().join("outside.txt");
    fs::create_dir_all(&sub).unwrap();
    fs::write(&outside, "secret").unwrap();
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let shim_res = ps_ensure_shim_dir(ws.to_str().unwrap(), &path_env);
    let shim_dir = shim_res["shim_dir"].as_str().expect("shim_dir");
    let rm_shim = Path::new(shim_dir).join("rm");
    let out = Command::new(&rm_shim)
        .arg("../../outside.txt")
        .current_dir(&sub)
        .env("TOFU_WS", &ws)
        .output()
        .expect("run rm shim");
    assert_eq!(out.status.code(), Some(13));
    assert!(
        outside.is_file(),
        "outside file must survive relative escape"
    );
}

#[test]
fn worktree_prune_classifies_explicit_terminal_dispositions_without_age_heuristics() {
    assert_eq!(
        classify_worker_assignment_disposition(&json!({"status": "running"})),
        "active"
    );
    assert_eq!(
        classify_worker_assignment_disposition(&json!({"status": "completed"})),
        "retain_for_review"
    );
    assert_eq!(
        classify_worker_assignment_disposition(&json!({
            "status": "cancelled",
            "worktree_disposition": "retain_for_review"
        })),
        "retain_for_review"
    );
    assert_eq!(
        classify_worker_assignment_disposition(&json!({"status": "cancelled"})),
        "cancelled"
    );
    assert_eq!(
        classify_worker_assignment_disposition(&json!({
            "status": "completed",
            "worktree_disposition": "disposed"
        })),
        "disposed"
    );
    assert_eq!(
        classify_worker_assignment_disposition(&json!({
            "status": "completed",
            "worktree_disposition": "read_only_settled"
        })),
        "read_only_settled"
    );
    assert_eq!(
        classify_worker_assignment_disposition(&json!({
            "status": "completed",
            "reviewDecision": "rejected"
        })),
        "rejected"
    );
}

#[test]
fn lanes_git_with_empty_env_preserves_path_and_green_spine_cleans_merges_and_recovers() {
    let tmp = TempDirGuard::new("tofu-gs-lanes-").expect("tmp");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("state.txt"), "good\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let base_sha = git(&repo, &["rev-parse", "HEAD"]);

    // 1. lanes_repository with empty caller_env inherits PATH/HOME instead of wiping them.
    let empty_env = HashMap::new();
    let repo_info = git_lanes_engine::lanes_repository(repo.to_str().unwrap(), &empty_env)
        .expect("lanes_repository with empty caller_env must succeed");
    assert!(
        repo_info["top"].as_str().is_some_and(|s| !s.is_empty()),
        "repo_info={repo_info:?}"
    );

    // 2. Green Spine: dirty bisect probe clean + merge-commit auto-revert (-m 1).
    git(&repo, &["checkout", "-qb", "bad-branch"]);
    fs::write(repo.join("state.txt"), "bad\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "introduce regression"]);
    git(&repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("other.txt"), "side\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "main advance"]);
    let good_sha = git(&repo, &["rev-parse", "HEAD"]);
    git(
        &repo,
        &["merge", "--no-ff", "bad-branch", "-m", "merge bad-branch"],
    );
    let bad_merge_sha = git(&repo, &["rev-parse", "HEAD"]);

    // Check command leaves untracked poison file on bad commits to prove `git clean -fdx` works.
    let cfg = GreenSpineConfig {
        check_command: "if [ -f poison.tmp ]; then exit 1; fi; grep -qx good state.txt || { touch poison.tmp; exit 1; }".into(),
        auto_revert: true,
        max_bisect_window: 8,
    };
    let report = verify_and_bisect_green_spine(
        &repo,
        &[base_sha.clone(), good_sha.clone(), bad_merge_sha.clone()],
        &cfg,
    );
    assert!(!report.passed);
    assert_eq!(
        report.bisect.culprit_commit.as_deref(),
        Some(bad_merge_sha.as_str())
    );
    assert_eq!(
        report.reverted_commit.as_deref(),
        Some(bad_merge_sha.as_str()),
        "merge commit auto-revert must succeed via -m 1: {:?}",
        report.error
    );
    assert!(report.revert_commit_sha.is_some());
    assert_eq!(
        fs::read_to_string(repo.join("state.txt")).unwrap(),
        "good\n"
    );

    // 3. Crashed `Running` sweep in ledger recovers automatically when active lock is unheld.
    let head_now = git(&repo, &["rev-parse", "HEAD"]);
    fs::create_dir_all(repo.join(".tofu")).unwrap();
    fs::write(
        repo.join(".tofu/green-spine.json"),
        br#"{"checkCommand":"grep -qx good state.txt"}"#,
    )
    .unwrap();
    enqueue_green_spine_sweep(&repo, &head_now, GreenSpineSweepTrigger::Land)
        .expect("enqueue sweep");

    // Simulate a process crash by mutating the persisted ledger entry to `running`
    // while no active lock is held.
    let common = git(&repo, &["rev-parse", "--git-common-dir"]);
    let common_path = if Path::new(&common).is_absolute() {
        Path::new(&common).to_path_buf()
    } else {
        repo.join(&common)
    };
    let ledger_path = common_path.join("tofu-green-spine").join("sweeps.json");
    let raw = fs::read_to_string(&ledger_path).expect("read ledger");
    assert!(raw.contains("\"pending\""));
    fs::write(&ledger_path, raw.replacen("\"pending\"", "\"running\"", 1)).unwrap();

    let recovered = drain_pending_green_spine_sweeps(&repo);
    assert_eq!(recovered.len(), 1, "crashed Running sweep must recover");
    assert_eq!(recovered[0].status, GreenSpineSweepStatus::Passed);
    let stored = green_spine_sweep_receipt(&repo, &head_now).expect("stored receipt");
    assert_eq!(stored.status, GreenSpineSweepStatus::Passed);
}
