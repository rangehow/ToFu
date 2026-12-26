use super::*;
use crate::tempdir_guard::TempDirGuard as TestTempDir;
use std::fs;
use tofu_contracts::generated_delivery_manifest::MANIFEST_FILENAME;

fn test_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| {
            let up = k.to_ascii_uppercase();
            !up.starts_with("GIT_") && up != SELF_REBUILD_ENV_SENTINEL
        })
        .collect()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn setup_merged_worktree_with_target(
    label: &str,
    branch: &str,
) -> (TestTempDir, PathBuf, PathBuf, String, PathBuf) {
    let tmp = TestTempDir::new(&format!("tofu-dh-{label}-")).expect("tempdir");
    let root = tmp.path().canonicalize().expect("canon tempdir");
    let main_dir = root.join("main");
    fs::create_dir_all(&main_dir).expect("mkdir main");
    git(&main_dir, &["init", "-qb", "main"]);
    git(&main_dir, &["config", "user.name", "Delivery Unit"]);
    git(&main_dir, &["config", "user.email", "unit@example.invalid"]);
    fs::write(main_dir.join(".gitignore"), "target/\n").expect("write gitignore");
    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": "true",
        "shipCmd": "true",
        "postLandPolicy": "coalesced_ship",
        "cleanupWorktree": true,
        "probes": []
    });
    fs::write(
        main_dir.join(MANIFEST_FILENAME),
        serde_json::to_string(&manifest).expect("encode manifest"),
    )
    .expect("write manifest");
    git(&main_dir, &["add", "."]);
    git(&main_dir, &["commit", "-qm", "init"]);

    let wt_dir = root.join(format!("wt-{branch}"));
    git(
        &main_dir,
        &[
            "worktree",
            "add",
            "-qb",
            branch,
            wt_dir.to_str().expect("utf8 wt"),
        ],
    );
    let wt_dir = wt_dir.canonicalize().expect("canon wt");
    fs::write(wt_dir.join("feature.txt"), "ok\n").expect("write feature");
    git(&wt_dir, &["add", "feature.txt"]);
    git(&wt_dir, &["commit", "-qm", "feat"]);
    let landed_tip = git(&wt_dir, &["rev-parse", "HEAD"]);
    git(&main_dir, &["merge", "--ff-only", "-q", &landed_tip]);

    let target_file = wt_dir.join("target/keep.bin");
    fs::create_dir_all(target_file.parent().expect("target parent")).expect("mkdir target");
    fs::write(&target_file, b"keep-me").expect("write target cache");
    (tmp, main_dir, wt_dir, landed_tip, target_file)
}

#[test]
fn cleanup_refuses_locked_worktree_and_preserves_target_cache() {
    let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
        setup_merged_worktree_with_target("locked", "feat-locked");
    git(
        &main_dir,
        &[
            "worktree",
            "lock",
            "--reason",
            "active build",
            wt_dir.to_str().expect("utf8 wt"),
        ],
    );

    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let report = harness
        .cleanup_branch_and_worktree("feat-locked", &landed_tip)
        .expect("cleanup should not error");
    assert_eq!(report["worktreeRemoved"], json!(false), "{report}");
    assert_eq!(report["branchDeleted"], json!(false), "{report}");
    assert!(report["skippedReason"].as_str().is_some(), "{report}");
    assert!(wt_dir.is_dir(), "locked worktree must remain on disk");
    assert_eq!(
        fs::read(&target_file).ok().as_deref(),
        Some(b"keep-me".as_slice()),
        "locked worktree target/ cache must not be wiped before refusal"
    );
}

#[test]
fn cleanup_refuses_in_progress_git_operation_and_preserves_target_cache() {
    let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
        setup_merged_worktree_with_target("merge", "feat-merge");
    let raw_git_dir = git(&wt_dir, &["rev-parse", "--git-dir"]);
    let git_dir = if Path::new(&raw_git_dir).is_absolute() {
        PathBuf::from(raw_git_dir)
    } else {
        wt_dir.join(raw_git_dir)
    };
    fs::write(git_dir.join("MERGE_HEAD"), format!("{landed_tip}\n")).expect("write MERGE_HEAD");

    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let report = harness
        .cleanup_branch_and_worktree("feat-merge", &landed_tip)
        .expect("cleanup should not error");
    assert_eq!(report["worktreeRemoved"], json!(false), "{report}");
    assert_eq!(report["branchDeleted"], json!(false), "{report}");
    assert!(wt_dir.is_dir(), "worktree with MERGE_HEAD must remain");
    assert!(
        target_file.is_file(),
        "worktree target/ cache must not be wiped during in-progress git op"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_refuses_active_process_cwd_and_preserves_target_cache() {
    use std::io::Read as _;

    struct ChildGuard {
        stdin: Option<std::process::ChildStdin>,
        child: std::process::Child,
    }
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
        setup_merged_worktree_with_target("active", "feat-active");
    let mut child = Command::new("sh")
        .args(["-c", "printf x; read _"])
        .current_dir(&wt_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn active cwd child");
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("child stdout");
    let mut guard = ChildGuard { stdin, child };
    let mut ready = [0u8; 1];
    stdout.read_exact(&mut ready).expect("child ready byte");
    assert_eq!(&ready, b"x");

    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let report = harness
        .cleanup_branch_and_worktree("feat-active", &landed_tip)
        .expect("cleanup should not error");
    guard.stdin.take();
    let _ = guard.child.wait();
    drop(guard);

    assert_eq!(report["worktreeRemoved"], json!(false), "{report}");
    assert_eq!(report["branchDeleted"], json!(false), "{report}");
    assert!(wt_dir.is_dir(), "worktree with active cwd must remain");
    assert!(
        target_file.is_file(),
        "worktree target/ cache must not be wiped while a process cwd is inside it"
    );
}

#[test]
fn cleanup_removes_clean_unlocked_merged_worktree_and_target_cache() {
    let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
        setup_merged_worktree_with_target("clean", "feat-clean");

    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let report = harness
        .cleanup_branch_and_worktree("feat-clean", &landed_tip)
        .expect("cleanup should succeed");
    assert_eq!(report["worktreeRemoved"], json!(true), "{report}");
    assert_eq!(report["branchDeleted"], json!(true), "{report}");
    assert_eq!(report["skippedReason"], Value::Null, "{report}");
    assert!(!wt_dir.exists(), "clean merged worktree should be removed");
    assert!(!target_file.exists(), "target/ cache should be removed");
}

#[cfg(unix)]
#[test]
fn state_lock_creates_0600_and_rejects_symlink() {
    let (_tmp, main_dir, ..) = setup_merged_worktree_with_target("lock-sym", "feat-lock-sym");
    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let lock_path = harness.common_dir().join("tofu-delivery-state.lock");

    let lease = harness.state_lock().expect("acquire fresh state lock");
    let meta = fs::symlink_metadata(&lock_path).expect("lock metadata");
    assert!(meta.is_file());
    assert_eq!(crate::fs_compat::permissions_mode(&meta) & 0o777, 0o600);
    drop(lease);

    let victim = main_dir.join("victim.txt");
    fs::write(&victim, b"untouched").expect("write victim");
    fs::remove_file(&lock_path).expect("remove lock");
    std::os::unix::fs::symlink(&victim, &lock_path).expect("symlink lock");
    assert!(
        harness.state_lock().is_err(),
        "state_lock must reject symlinked lockfile"
    );
    assert_eq!(fs::read(&victim).expect("read victim"), b"untouched");

    let missing_victim = main_dir.join("missing-victim.txt");
    fs::remove_file(&lock_path).expect("remove symlink");
    std::os::unix::fs::symlink(&missing_victim, &lock_path).expect("dangling symlink lock");
    assert!(
        harness.state_lock().is_err(),
        "state_lock must reject dangling symlink lockfile"
    );
    assert!(!missing_victim.exists());
}

#[cfg(unix)]
#[test]
fn state_lock_rejects_fifo_without_blocking() {
    let (_tmp, main_dir, ..) = setup_merged_worktree_with_target("lock-fifo", "feat-lock-fifo");
    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let lock_path = harness.common_dir().join("tofu-delivery-state.lock");
    crate::fs_compat::make_fifo(&lock_path);
    assert!(
        harness.state_lock().is_err(),
        "state_lock must reject FIFO lockfile without blocking"
    );
}

#[cfg(unix)]
#[test]
fn run_shell_command_handles_large_stdin_echo_without_deadlock() {
    let tmp = TestTempDir::new("tofu-dh-pipe-").expect("tempdir");
    let payload = "x".repeat(300 * 1024);
    let out = run_shell_command(tmp.path(), "cat", &test_env(), Some(payload.as_bytes()))
        .expect("run_shell_command cat");
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout, payload);
    assert!(out.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn run_shell_command_preserves_nonzero_diagnostic_on_early_exit() {
    let tmp = TestTempDir::new("tofu-dh-early-").expect("tempdir");
    let payload = "y".repeat(300 * 1024);
    let out = run_shell_command(
        tmp.path(),
        "echo boom >&2; exit 7",
        &test_env(),
        Some(payload.as_bytes()),
    )
    .expect("run_shell_command early exit");
    assert_eq!(out.exit_code, 7);
    assert!(out.stderr.contains("boom"), "stderr: {}", out.stderr);
}

#[cfg(unix)]
#[test]
fn reexec_binary_detaches_stdin_to_null() {
    let hooks = DefaultSelfRebuildHooks;
    let res = hooks
        .reexec_binary(
            Path::new("sh"),
            &["-c".to_owned(), "cat".to_owned()],
            &test_env(),
        )
        .expect("reexec sh -c cat");
    assert_eq!(res.exit_code, 0);
    assert!(res.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn reexec_binary_rejects_oversized_stdout() {
    let tmp = TestTempDir::new("tofu-dh-reexec-bound-").expect("tempdir");
    let limit = crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES;
    let exact = tmp.path().join("exact.txt");
    fs::write(&exact, vec![b'a'; limit]).expect("write exact");
    let over = tmp.path().join("over.txt");
    fs::write(&over, vec![b'a'; limit + 1]).expect("write over");

    let hooks = DefaultSelfRebuildHooks;
    let ok = hooks
        .reexec_binary(
            Path::new("cat"),
            &[exact.to_string_lossy().into_owned()],
            &test_env(),
        )
        .expect("exact 8 MiB stdout must succeed");
    assert_eq!(ok.exit_code, 0);
    assert_eq!(ok.stdout.len(), limit);

    let err = match hooks.reexec_binary(
        Path::new("cat"),
        &[over.to_string_lossy().into_owned()],
        &test_env(),
    ) {
        Ok(res) => panic!(
            "stdout > 8 MiB must fail (got exit_code={}, {} bytes)",
            res.exit_code,
            res.stdout.len()
        ),
        Err(err) => err,
    };
    assert!(err.to_string().contains("exceeded"), "err: {err}");

    let shell_out = run_shell_command(
        tmp.path(),
        "cat over.txt; echo tail-err >&2; exit 5",
        &test_env(),
        None,
    )
    .expect("run_shell_command must cap stdout without failing");
    assert_eq!(shell_out.exit_code, 5);
    assert_eq!(shell_out.stdout.len(), limit);
    assert!(
        shell_out.stderr.contains("tail-err"),
        "stderr: {}",
        shell_out.stderr
    );
}

#[test]
fn resume_command_quotes_args_and_commit_range_uses_nul_delimiters() {
    let (_tmp, main_dir, _wt_dir, _landed_tip, _target) =
        setup_merged_worktree_with_target("resume-quoting", "feat/resume");
    let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
    let cmd = harness.resume_deliver_command("feat/a b", Some("owner's name"), Some(7));
    let parsed = crate::shlex_compat::shlex_split(&cmd).expect("valid shell command");
    assert_eq!(parsed[0], "tofu-project-cli");
    assert_eq!(parsed[1], "deliver");
    assert_eq!(parsed[2], "feat/a b");
    assert_eq!(parsed[3], "--into");
    assert_eq!(parsed[4], main_dir.to_string_lossy());
    assert_eq!(parsed[5], "--owner");
    assert_eq!(parsed[6], "owner's name");
    assert_eq!(parsed[7], "--user-id");
    assert_eq!(parsed[8], "7");

    // Commit body containing ASCII RS (\x1e) must stay intact with -z record separation.
    let base = cl_rev(&main_dir, "HEAD", &test_env()).expect("base rev");
    fs::write(main_dir.join("note.txt"), "one\n").expect("write note");
    git(&main_dir, &["add", "note.txt"]);
    git(
        &main_dir,
        &["commit", "-m", "subject one\n\nbody\x1ewith-rs"],
    );
    let head = cl_rev(&main_dir, "HEAD", &test_env()).expect("head rev");
    let summaries = harness.commit_range_summaries(&base, &head);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].sha, head);
    assert_eq!(summaries[0].subject, "subject one");
    assert_eq!(summaries[0].body, "body\x1ewith-rs");
}
