use super::*;

#[test]
fn radar_detects_cross_lane_path_overlap_and_clears_finished_actor() {
    let radar = IntegrationRadar::default();
    assert!(radar
        .record_touch_at("/repo/demo", "worker-a", "src/api.rs", 10_000, 60_000)
        .is_none());
    // Same actor editing again is not an overlap.
    assert!(radar
        .record_touch_at("/repo/demo", "worker-a", "src/api.rs", 11_000, 60_000)
        .is_none());
    // Sibling worker touching the same file triggers immediate overlap alert.
    let alert = radar
        .record_touch_at("/repo/demo", "worker-b", "./src/api.rs", 12_000, 60_000)
        .expect("must detect sibling overlap");
    assert_eq!(alert.overlapping_actors, vec!["worker-a".to_owned()]);
    assert!(alert.format_advisory().contains("path_overlap"));

    radar.clear_actor("worker-a");
    assert!(radar
        .record_touch_at("/repo/demo", "worker-b", "src/api.rs", 13_000, 60_000)
        .is_none());
}

#[test]
fn bisect_pinpoints_exact_culprit_in_logarithmic_probes() {
    let commits: Vec<String> = (0..16).map(|i| format!("c{i:02}")).collect();
    // Commits c00..c09 pass; c10 introduces regression and c10..c15 fail.
    let outcome = bisect_first_bad_commit(&commits, |sha| {
        let idx: usize = sha[1..].parse().unwrap();
        idx < 10
    });
    assert!(!outcome.head_passed);
    assert_eq!(outcome.culprit_commit.as_deref(), Some("c10"));
    assert_eq!(outcome.culprit_index, Some(10));
    // 1 tip probe + <= 4 binary-search probes for N=16.
    assert!(
        outcome.probes_executed <= 5,
        "expected O(log N) probes <= 5, got {}",
        outcome.probes_executed
    );
}

#[test]
fn green_spine_verifies_bisects_and_auto_reverts_real_git_regression() {
    let dir = std::env::temp_dir().join(format!(
        "tofu-green-spine-test-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_AUTHOR_NAME", "ToFu")
            .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
            .env("GIT_COMMITTER_NAME", "ToFu")
            .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    let rev_head = || -> String {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    git(&["init", "-b", "main"]);
    std::fs::write(dir.join("health.txt"), "ok\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "base green"]);

    let mut landed = Vec::new();
    // Commit 1 (good)
    std::fs::write(dir.join("f1.txt"), "good1\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "good1"]);
    landed.push(rev_head());

    // Commit 2 (bad — breaks health.txt)
    std::fs::write(dir.join("health.txt"), "broken\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "bad regression"]);
    let bad_sha = rev_head();
    landed.push(bad_sha.clone());

    // Commit 3 (unrelated doc edit after regression)
    std::fs::write(dir.join("f3.txt"), "doc\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "doc"]);
    landed.push(rev_head());

    let report = verify_and_bisect_green_spine(
        &dir,
        &landed,
        &GreenSpineConfig {
            check_command: "grep -qx ok health.txt".into(),
            auto_revert: true,
            max_bisect_window: 16,
        },
    );
    assert!(!report.passed);
    assert_eq!(
        report.bisect.culprit_commit.as_deref(),
        Some(bad_sha.as_str())
    );
    assert_eq!(report.reverted_commit.as_deref(), Some(bad_sha.as_str()));
    assert!(report.revert_commit_sha.is_some());
    assert_eq!(
        std::fs::read_to_string(dir.join("health.txt")).unwrap(),
        "ok\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cross_process_radar_child_helper() {
    let Ok(worktree) = std::env::var("TOFU_RADAR_CHILD_WORKTREE") else {
        return;
    };
    let actor = std::env::var("TOFU_RADAR_CHILD_ACTOR").unwrap_or_else(|_| "proc-a".into());
    let rel = std::env::var("TOFU_RADAR_CHILD_PATH").unwrap_or_else(|_| "src/shared.rs".into());
    let repo_key = IntegrationRadar::canonical_repo_key(Path::new(&worktree));
    let radar = IntegrationRadar::default();
    let _ = radar.record_touch(&repo_key, &actor, &rel);
}

#[test]
fn cross_process_radar_detects_path_overlap_across_separate_os_processes_and_worktrees() {
    let root = std::env::temp_dir().join(format!(
        "tofu-radar-xproc-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let repo = root.join("repo");
    let wt_a = root.join("wt-a");
    let wt_b = root.join("wt-b");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&repo).unwrap();

    let git = |cwd: &Path, args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "ToFu")
            .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
            .env("GIT_COMMITTER_NAME", "ToFu")
            .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&repo, &["init", "-b", "main"]);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/shared.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);
    git(
        &repo,
        &["worktree", "add", "-b", "lane-a", &wt_a.to_string_lossy()],
    );
    git(
        &repo,
        &["worktree", "add", "-b", "lane-b", &wt_b.to_string_lossy()],
    );

    let key_a = IntegrationRadar::canonical_repo_key(&wt_a);
    let key_b = IntegrationRadar::canonical_repo_key(&wt_b);
    assert_eq!(
        key_a, key_b,
        "linked worktrees must share the same git-common-dir canonical key"
    );

    // Spawn a genuinely separate OS process to record worker-proc-a's touch in wt-a!
    let exe = std::env::current_exe().expect("test binary path");
    let child = Command::new(exe)
        .args([
            "--exact",
            "green_spine::tests::cross_process_radar_child_helper",
            "--nocapture",
        ])
        .env("TOFU_RADAR_CHILD_WORKTREE", &wt_a)
        .env("TOFU_RADAR_CHILD_ACTOR", "worker-proc-a")
        .env("TOFU_RADAR_CHILD_PATH", "src/shared.rs")
        .output()
        .expect("spawn child OS process");
    assert!(
        child.status.success(),
        "child process failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );

    // Verify the lock-free journal directory exists inside `<git-common-dir>/tofu-radar/`.
    let radar_dir = Path::new(&key_a).join(RADAR_JOURNAL_DIRNAME);
    assert!(
        radar_dir.is_dir(),
        "journal must be written under <git-common-dir>/tofu-radar/"
    );

    // Parent OS process with a brand-new empty IntegrationRadar immediately
    // detects `path_overlap` in wt-b!
    let radar_b = IntegrationRadar::default();
    let alert = radar_b
        .record_touch(&key_b, "worker-proc-b", "./src/shared.rs")
        .expect("must detect cross-process path_overlap from separate OS process");
    assert_eq!(alert.relative_path, "src/shared.rs");
    assert_eq!(alert.actor_id, "worker-proc-b");
    assert_eq!(alert.overlapping_actors, vec!["worker-proc-a".to_owned()]);
    assert!(alert.format_advisory().contains("path_overlap"));

    // A third brand-new radar instance observes both actors via `active_overlaps`.
    let radar_observer = IntegrationRadar::default();
    let active = radar_observer.active_overlaps(&key_b);
    assert_eq!(
        active,
        vec![(
            "src/shared.rs".to_owned(),
            vec!["worker-proc-a".to_owned(), "worker-proc-b".to_owned()]
        )]
    );

    // Clearing `worker-proc-a` removes its journal record so `worker-proc-b`
    // no longer sees an overlap.
    radar_observer.clear_actor_in(&key_b, "worker-proc-a");
    let radar_after = IntegrationRadar::default();
    assert!(
        radar_after
            .record_touch(&key_b, "worker-proc-b", "src/shared.rs")
            .is_none(),
        "overlap must clear once sibling actor is cleared from journal"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn probe_worktree_uses_private_0o700_dir_avoids_predictable_symlinks_and_cleans_up() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::Barrier;

    struct DecoyCleanup(Vec<PathBuf>);
    impl Drop for DecoyCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::remove_file(path);
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }

    let tmp = crate::tempdir_guard::TempDirGuard::new("tofu-gs-probe-test-").expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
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
    };
    git(&["init", "-qb", "main"]);
    std::fs::write(repo.join("ok.txt"), "ok\n").expect("write ok");
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    let head = git(&["rev-parse", "HEAD"]);

    // Plant symlinks at predictable `tofu-green-spine-<pid>-<ms>` paths around now.
    let canary = tmp.path().join("canary");
    std::fs::create_dir_all(&canary).expect("mkdir canary");
    let canary_file = canary.join("untouched");
    std::fs::write(&canary_file, "safe").expect("write canary");
    let pid = std::process::id();
    let base_ms = now_unix_ms();
    let mut decoys = DecoyCleanup(Vec::new());
    for offset in 0..200u64 {
        let decoy = std::env::temp_dir().join(format!(
            "tofu-green-spine-{pid}-{}",
            base_ms.saturating_add(offset)
        ));
        if symlink(&canary, &decoy).is_ok() {
            decoys.0.push(decoy);
        }
    }

    let record_a = tmp.path().join("probe-a.txt");
    let record_b = tmp.path().join("probe-b.txt");
    let check_for = |rec: &Path| {
        format!(
            "parent=$(dirname \"$(pwd)\"); \
             mode=$(stat -c '%a' \"$parent\" 2>/dev/null || stat -f '%Lp' \"$parent\"); \
             printf '%s\\n%s\\n' \"$parent\" \"$mode\" > '{}'",
            rec.display()
        )
    };
    let cfg_a = GreenSpineConfig {
        check_command: check_for(&record_a),
        auto_revert: false,
        max_bisect_window: 4,
    };
    let cfg_b = GreenSpineConfig {
        check_command: check_for(&record_b),
        auto_revert: false,
        max_bisect_window: 4,
    };

    let barrier = Barrier::new(2);
    let (rep_a, rep_b) = std::thread::scope(|scope| {
        let h1 = scope.spawn(|| {
            barrier.wait();
            verify_and_bisect_green_spine(&repo, std::slice::from_ref(&head), &cfg_a)
        });
        let h2 = scope.spawn(|| {
            barrier.wait();
            verify_and_bisect_green_spine(&repo, std::slice::from_ref(&head), &cfg_b)
        });
        (h1.join().expect("thread a"), h2.join().expect("thread b"))
    });

    assert!(rep_a.passed, "probe a failed: {:?}", rep_a.error);
    assert!(rep_b.passed, "probe b failed: {:?}", rep_b.error);

    let parse_rec = |rec: &Path| -> (PathBuf, u32) {
        let raw = std::fs::read_to_string(rec).expect("read probe record");
        let mut lines = raw.lines();
        let parent = PathBuf::from(lines.next().expect("parent line"));
        let mode =
            u32::from_str_radix(lines.next().expect("mode line").trim(), 8).expect("octal mode");
        (parent, mode)
    };
    let (parent_a, mode_a) = parse_rec(&record_a);
    let (parent_b, mode_b) = parse_rec(&record_b);

    assert_ne!(parent_a, parent_b, "concurrent probes must not collide");
    for (parent, mode) in [(&parent_a, mode_a), (&parent_b, mode_b)] {
        let name = parent
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        assert!(
            name.starts_with("tofu-green-spine-"),
            "probe must sit inside its own private tofu-green-spine-* parent dir, got {}",
            parent.display()
        );
        assert_eq!(
            mode & 0o777,
            0o700,
            "probe parent dir {} must be mode 0700, got {:o}",
            parent.display(),
            mode
        );
        assert!(
            !parent.exists(),
            "probe parent dir {} must be removed on completion",
            parent.display()
        );
    }

    // Decoy symlinks and canary target remain intact and unfollowed.
    assert_eq!(
        std::fs::read_to_string(&canary_file).expect("canary file"),
        "safe"
    );
    assert!(
        std::fs::symlink_metadata(&canary)
            .expect("canary meta")
            .permissions()
            .mode()
            != 0,
        "canary metadata intact"
    );
    drop(decoys);

    // Failed probe leaves no stray worktree behind.
    let bad = verify_and_bisect_green_spine(
        &repo,
        &["0000000000000000000000000000000000000000".to_owned()],
        &GreenSpineConfig {
            check_command: "true".into(),
            auto_revert: false,
            max_bisect_window: 4,
        },
    );
    assert!(!bad.passed);
    assert!(bad.error.is_some());
    let wt_list = git(&["worktree", "list", "--porcelain"]);
    let wt_count = wt_list
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count();
    assert_eq!(wt_count, 1, "no stray worktrees should remain:\n{wt_list}");
}

#[cfg(unix)]
#[test]
fn create_probe_parent_dir_retries_past_existing_dir_and_symlinks() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let tmp = crate::tempdir_guard::TempDirGuard::new("tofu-gs-retry-").expect("tempdir");
    let base = tmp.path();
    let existing_dir = base.join("tofu-green-spine-slot-0");
    std::fs::create_dir(&existing_dir).expect("mkdir existing");
    std::fs::set_permissions(&existing_dir, std::fs::Permissions::from_mode(0o755))
        .expect("chmod existing");
    let canary = base.join("canary-target");
    std::fs::create_dir(&canary).expect("mkdir canary");
    std::fs::write(canary.join("keep"), "v1").expect("write keep");
    symlink(&canary, base.join("tofu-green-spine-slot-1")).expect("live symlink");
    symlink(
        base.join("does-not-exist"),
        base.join("tofu-green-spine-slot-2"),
    )
    .expect("dangling symlink");

    let mut idx = 0usize;
    let created = create_probe_parent_dir_in(base, || {
        let s = format!("slot-{idx}");
        idx += 1;
        s
    })
    .expect("must retry past colliding dir and symlinks");

    assert_eq!(created, base.join("tofu-green-spine-slot-3"));
    let mode = std::fs::symlink_metadata(&created)
        .expect("created meta")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    assert_eq!(
        std::fs::symlink_metadata(&existing_dir)
            .expect("existing meta")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert!(!base.join("does-not-exist").exists());
    assert_eq!(
        std::fs::read_to_string(canary.join("keep")).expect("canary keep"),
        "v1"
    );
}

/// Materialize an executable script in a short-lived `/bin/sh` child so the
/// multi-threaded test process never holds a writable fd to the inode
/// (preventing Linux `ETXTBSY` races under concurrent `Command::spawn`).
#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) {
    use std::io::Write as _;

    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
            "_",
            path.to_str().expect("utf8 script path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write fixture script");
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(body.as_bytes())
            .expect("write fixture script bytes");
    }
    let output = child.wait_with_output().expect("wait for script writer");
    assert!(
        output.status.success(),
        "script writer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn probe_worktree_guard_passes_double_dash_and_cleans_up_on_error_and_panic() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = crate::tempdir_guard::TempDirGuard::new("tofu-gs-guard-").expect("tempdir");
    let repo = tmp.path().join("repo");
    let temp_base = tmp.path().join("probes");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    std::fs::create_dir_all(&temp_base).expect("mkdir probes");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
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
    };
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "ToFu"]);
    git(&["config", "user.email", "tofu@example.com"]);
    std::fs::write(repo.join("h.txt"), "ok\n").expect("write ok");
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let good = git(&["rev-parse", "HEAD"]);
    std::fs::write(repo.join("h.txt"), "bad\n").expect("write bad");
    git(&["add", "."]);
    git(&["commit", "-qm", "bad"]);
    let bad = git(&["rev-parse", "HEAD"]);

    let argv_log = tmp.path().join("git-argv.log");
    let wrapper = tmp.path().join("git-wrap.sh");
    write_exec_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\nexec git \"$@\"\n",
            argv_log.display()
        ),
    );

    let report = verify_and_bisect_green_spine_with(
        &repo,
        &[good, bad.clone()],
        &GreenSpineConfig {
            check_command: "grep -qx ok h.txt".into(),
            auto_revert: true,
            max_bisect_window: 4,
        },
        &temp_base,
        wrapper.to_str().expect("utf8 wrapper"),
        GREEN_SPINE_GIT_TIMEOUT,
    );
    assert!(!report.passed);
    assert_eq!(report.reverted_commit.as_deref(), Some(bad.as_str()));

    let logged = std::fs::read_to_string(&argv_log).expect("read argv log");
    assert!(
        logged
            .lines()
            .any(|l| l.contains("worktree add --detach -- ")),
        "expected `--` in worktree add:\n{logged}"
    );
    assert!(
        logged
            .lines()
            .any(|l| l.contains("checkout --quiet --detach ") && l.ends_with(" --")),
        "expected trailing `--` in detached checkout:\n{logged}"
    );
    assert!(
        logged
            .lines()
            .any(|l| l.contains("worktree remove --force -- ")),
        "expected `--` in worktree remove:\n{logged}"
    );
    assert!(
        logged
            .lines()
            .any(|l| l.contains(&format!("revert --no-edit -- {bad}"))),
        "expected `--` in git revert:\n{logged}"
    );
    assert_eq!(
        std::fs::read_dir(&temp_base).expect("read probes").count(),
        0,
        "temp_base must be empty after normal completion"
    );

    // Two simultaneously live guards get distinct 0o700 parent directories.
    let head = git(&["rev-parse", "HEAD"]);
    let g1 = ProbeWorktreeGuard::create_in_with(
        &repo,
        &temp_base,
        &head,
        "git",
        GREEN_SPINE_GIT_TIMEOUT,
    )
    .expect("guard 1");
    let g2 = ProbeWorktreeGuard::create_in_with(
        &repo,
        &temp_base,
        &head,
        "git",
        GREEN_SPINE_GIT_TIMEOUT,
    )
    .expect("guard 2");
    assert_ne!(g1.parent_dir, g2.parent_dir);
    for parent in [&g1.parent_dir, &g2.parent_dir] {
        let mode = std::fs::symlink_metadata(parent)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    drop(g2);

    // Panic while holding a guard still removes both directory and worktree.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _held = g1;
        panic!("simulated probe panic");
    }));
    assert!(panicked.is_err());

    // Error during create (option-like tip and missing ref) leaves no directory behind.
    assert!(ProbeWorktreeGuard::create_in_with(
        &repo,
        &temp_base,
        "--orphan",
        "git",
        GREEN_SPINE_GIT_TIMEOUT,
    )
    .is_err());
    assert!(ProbeWorktreeGuard::create_in_with(
        &repo,
        &temp_base,
        "0000000000000000000000000000000000000000",
        "git",
        GREEN_SPINE_GIT_TIMEOUT,
    )
    .is_err());
    assert_eq!(
        std::fs::read_dir(&temp_base).expect("read probes").count(),
        0,
        "temp_base must be empty after panic and error paths"
    );
    let wt_list = git(&["worktree", "list", "--porcelain"]);
    assert_eq!(
        wt_list
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        1,
        "only main worktree may remain:\n{wt_list}"
    );
}

#[cfg(unix)]
#[test]
fn run_green_spine_git_sets_stdin_null_and_enforces_timeout() {
    let tmp = crate::tempdir_guard::TempDirGuard::new("tofu-gs-bound-").expect("tempdir");
    let stdin_script = tmp.path().join("read-stdin.sh");
    write_exec_script(
        &stdin_script,
        "#!/bin/sh\nset -eu\ndata=$(cat)\nprintf 'len=%s prompt=%s' \"${#data}\" \"${GIT_TERMINAL_PROMPT:-}\"\n",
    );
    let out = run_green_spine_git_with(
        stdin_script.to_str().expect("utf8"),
        tmp.path(),
        &[],
        Duration::from_secs(5),
    )
    .expect("stdin script exits cleanly");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "len=0 prompt=0");

    let slow_script = tmp.path().join("slow-git.sh");
    write_exec_script(&slow_script, "#!/bin/sh\nexec sleep 10\n");
    let started = Instant::now();
    let err = run_green_spine_git_with(
        slow_script.to_str().expect("utf8"),
        tmp.path(),
        &[],
        Duration::from_millis(50),
    )
    .expect_err("hung git subprocess must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout must return promptly, took {:?}",
        started.elapsed()
    );
}

#[test]
fn spawn_pipe_reader_caps_retained_bytes_and_drains_excess() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    struct CountingReader {
        remaining: usize,
        total_read: Arc<AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return Ok(0);
            }
            let n = buf.len().min(self.remaining);
            buf[..n].fill(b'a');
            self.remaining -= n;
            self.total_read.fetch_add(n, Ordering::SeqCst);
            Ok(n)
        }
    }

    let cap = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
    let total = cap + 4096;
    let observed = Arc::new(AtomicUsize::new(0));
    let rx = spawn_pipe_reader(Some(CountingReader {
        remaining: total,
        total_read: Arc::clone(&observed),
    }))
    .expect("spawn reader");
    let buf = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reader completes");
    assert_eq!(buf.len(), cap, "retained bytes must be capped");
    assert!(buf.iter().all(|&b| b == b'a'));
    assert_eq!(
        observed.load(Ordering::SeqCst),
        total,
        "excess bytes must be drained to EOF"
    );

    let empty_rx = spawn_pipe_reader::<std::io::Empty>(None).expect("spawn empty reader");
    assert!(empty_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("empty reader")
        .is_empty());
}

#[cfg(unix)]
#[test]
fn green_spine_raw_reads_reject_symlinks_fifos_and_oversized_files() {
    use std::os::unix::fs::symlink;

    fn mkfifo(path: &Path) {
        let status = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    fn run_without_blocking<T, F>(label: &str, fifo: &Path, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(val) => val,
            Err(_) => {
                // Unblock the wedged reader thread before failing.
                let _ = std::fs::OpenOptions::new().write(true).open(fifo);
                panic!("{label} blocked on FIFO {}", fifo.display());
            }
        }
    }

    let tmp = crate::tempdir_guard::TempDirGuard::new("tofu-gs-reads-").expect("tempdir");
    let max_guidance = crate::context_core::MAX_GUIDANCE_BYTES;
    let max_pointer = crate::worktree_prune::MAX_GIT_POINTER_BYTES as usize;

    // 1. `.git` pointer file in resolve_radar_journal_dir
    let target_gitdir = tmp.path().join("target-gitdir");
    std::fs::create_dir_all(&target_gitdir).unwrap();
    std::fs::write(target_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let valid_dotgit_src = tmp.path().join("valid-dotgit");
    let dotgit_text = format!("gitdir: {}\n", target_gitdir.display());
    std::fs::write(&valid_dotgit_src, &dotgit_text).unwrap();

    let wt_sym = tmp.path().join("wt-sym");
    std::fs::create_dir_all(&wt_sym).unwrap();
    symlink(&valid_dotgit_src, wt_sym.join(".git")).unwrap();
    assert_eq!(
        resolve_radar_journal_dir(wt_sym.to_str().unwrap()),
        None,
        "symlink .git must be rejected"
    );

    let wt_fifo = tmp.path().join("wt-fifo");
    std::fs::create_dir_all(&wt_fifo).unwrap();
    let dotgit_fifo = wt_fifo.join(".git");
    mkfifo(&dotgit_fifo);
    let wt_fifo_str = wt_fifo.to_str().unwrap().to_owned();
    assert_eq!(
        run_without_blocking(".git FIFO", &dotgit_fifo, move || {
            resolve_radar_journal_dir(&wt_fifo_str)
        }),
        None
    );

    let wt_big = tmp.path().join("wt-big");
    std::fs::create_dir_all(&wt_big).unwrap();
    let mut big_dotgit = format!("gitdir: {}", target_gitdir.display()).into_bytes();
    big_dotgit.resize(max_pointer + 1, b' ');
    std::fs::write(wt_big.join(".git"), &big_dotgit).unwrap();
    assert_eq!(
        resolve_radar_journal_dir(wt_big.to_str().unwrap()),
        None,
        "oversized .git must be rejected"
    );

    // 2. `commondir` pointer file in resolve_radar_journal_dir (no HEAD fallback in gitdir)
    let wt_common = tmp.path().join("wt-common");
    let gd_common = tmp.path().join("gd-common");
    let common_dir = tmp.path().join("common-dir");
    std::fs::create_dir_all(&wt_common).unwrap();
    std::fs::create_dir_all(&gd_common).unwrap();
    std::fs::create_dir_all(&common_dir).unwrap();
    std::fs::write(
        wt_common.join(".git"),
        format!("gitdir: {}\n", gd_common.display()),
    )
    .unwrap();
    let valid_commondir_src = tmp.path().join("valid-commondir");
    std::fs::write(&valid_commondir_src, format!("{}\n", common_dir.display())).unwrap();

    let commondir_path = gd_common.join("commondir");
    symlink(&valid_commondir_src, &commondir_path).unwrap();
    assert_eq!(
        resolve_radar_journal_dir(wt_common.to_str().unwrap()),
        None,
        "symlink commondir must be rejected"
    );
    std::fs::remove_file(&commondir_path).unwrap();

    mkfifo(&commondir_path);
    let wt_common_str = wt_common.to_str().unwrap().to_owned();
    assert_eq!(
        run_without_blocking("commondir FIFO", &commondir_path, move || {
            resolve_radar_journal_dir(&wt_common_str)
        }),
        None
    );
    std::fs::remove_file(&commondir_path).unwrap();

    let mut big_common = common_dir.to_string_lossy().as_bytes().to_vec();
    big_common.resize(max_pointer + 1, b' ');
    std::fs::write(&commondir_path, &big_common).unwrap();
    assert_eq!(
        resolve_radar_journal_dir(wt_common.to_str().unwrap()),
        None,
        "oversized commondir must be rejected"
    );
    std::fs::write(&commondir_path, format!("{}\n", common_dir.display())).unwrap();
    let expected_radar = std::fs::canonicalize(&common_dir)
        .unwrap()
        .join(RADAR_JOURNAL_DIRNAME);
    assert_eq!(
        resolve_radar_journal_dir(wt_common.to_str().unwrap()),
        Some(expected_radar)
    );

    // 3. Radar journal entries in scan_radar_journal_path_overlaps & scan_all_radar_journal_live
    let radar_dir = tmp.path().join("radar");
    let path_dir = radar_dir.join(radar_key_hash("src/lib.rs"));
    std::fs::create_dir_all(&path_dir).unwrap();
    let valid_record = serde_json::to_vec(&RadarTouchRecord {
        actor: "other".to_owned(),
        path: "src/lib.rs".to_owned(),
        ts_ms: 50_000,
        pid: 1,
    })
    .unwrap();
    let valid_rec_src = tmp.path().join("valid-rec.json");
    std::fs::write(&valid_rec_src, &valid_record).unwrap();

    let rec_sym = path_dir.join("sym.json");
    symlink(&valid_rec_src, &rec_sym).unwrap();
    assert!(scan_radar_journal_path_overlaps(&radar_dir, "me", "src/lib.rs", 1).is_empty());
    assert!(scan_all_radar_journal_live(&radar_dir, 1).is_empty());
    std::fs::remove_file(&rec_sym).unwrap();

    let rec_big = path_dir.join("big.json");
    let mut big_rec = vec![b' '; max_guidance];
    big_rec.extend_from_slice(&valid_record);
    std::fs::write(&rec_big, &big_rec).unwrap();
    assert!(scan_radar_journal_path_overlaps(&radar_dir, "me", "src/lib.rs", 1).is_empty());
    assert!(scan_all_radar_journal_live(&radar_dir, 1).is_empty());
    std::fs::remove_file(&rec_big).unwrap();

    let rec_fifo = path_dir.join("fifo.json");
    mkfifo(&rec_fifo);
    let rd1 = radar_dir.clone();
    assert!(
        run_without_blocking("radar overlap FIFO", &rec_fifo, move || {
            scan_radar_journal_path_overlaps(&rd1, "me", "src/lib.rs", 1)
        })
        .is_empty()
    );
    let rd2 = radar_dir.clone();
    assert!(run_without_blocking("radar live FIFO", &rec_fifo, move || {
        scan_all_radar_journal_live(&rd2, 1)
    })
    .is_empty());
    std::fs::remove_file(&rec_fifo).unwrap();

    // 4. `.tofu/green-spine.json` in load_green_spine_config
    let repo_cfg = tmp.path().join("repo-cfg");
    let tofu_dir = repo_cfg.join(".tofu");
    std::fs::create_dir_all(&tofu_dir).unwrap();
    let valid_cfg = br#"{"checkCommand":"true"}"#;
    let valid_cfg_src = tmp.path().join("valid-cfg.json");
    std::fs::write(&valid_cfg_src, valid_cfg).unwrap();
    let cfg_path = tofu_dir.join("green-spine.json");

    symlink(&valid_cfg_src, &cfg_path).unwrap();
    assert!(load_green_spine_config(&repo_cfg).is_none());
    std::fs::remove_file(&cfg_path).unwrap();

    let mut big_cfg = vec![b' '; max_guidance];
    big_cfg.extend_from_slice(valid_cfg);
    std::fs::write(&cfg_path, &big_cfg).unwrap();
    assert!(load_green_spine_config(&repo_cfg).is_none());
    std::fs::remove_file(&cfg_path).unwrap();

    mkfifo(&cfg_path);
    let rc = repo_cfg.clone();
    assert!(run_without_blocking("config FIFO", &cfg_path, move || {
        load_green_spine_config(&rc)
    })
    .is_none());
    std::fs::remove_file(&cfg_path).unwrap();

    std::fs::write(&cfg_path, valid_cfg).unwrap();
    let loaded = load_green_spine_config(&repo_cfg).expect("valid config loads");
    assert_eq!(loaded.check_command, "true");
}

#[cfg(unix)]
#[test]
fn radar_journal_writes_atomically_and_rejects_symlink_or_fifo_targets() {
    use std::os::unix::fs::symlink;

    let tmp = crate::tempdir_guard::TempDirGuard::new("tofu-gs-radar-write-").expect("tempdir");
    let radar_dir = tmp.path().join("radar");
    let path_dir = radar_dir.join(radar_key_hash("src/lib.rs"));
    std::fs::create_dir_all(&path_dir).unwrap();
    let actor = "worker-a";
    let final_path = path_dir.join(format!("{}.json", radar_key_hash(actor)));

    std::fs::write(&final_path, b"old").unwrap();
    write_radar_journal_touch(&radar_dir, actor, "src/lib.rs", 1234).expect("atomic write");
    let record: RadarTouchRecord =
        serde_json::from_slice(&std::fs::read(&final_path).unwrap()).unwrap();
    assert_eq!(record.actor, actor);
    assert_eq!(record.path, "src/lib.rs");
    assert_eq!(record.ts_ms, 1234);
    assert_eq!(record.pid, std::process::id());
    for entry in std::fs::read_dir(&path_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".tmp") && !name.starts_with('.'),
            "stray temporary radar journal file {name}"
        );
    }

    std::fs::remove_file(&final_path).unwrap();
    let target = tmp.path().join("untouched-target");
    std::fs::write(&target, b"untouched").unwrap();
    symlink(&target, &final_path).unwrap();
    assert!(
        write_radar_journal_touch(&radar_dir, actor, "src/lib.rs", 2345).is_err(),
        "symlink target must be refused"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
    assert!(std::fs::symlink_metadata(&final_path)
        .unwrap()
        .file_type()
        .is_symlink());
    std::fs::remove_file(&final_path).unwrap();

    crate::fs_compat::make_fifo(&final_path);
    assert!(
        write_radar_journal_touch(&radar_dir, actor, "src/lib.rs", 3456).is_err(),
        "FIFO target must be refused without blocking"
    );
}

fn sweep_test_repo(prefix: &str) -> (crate::tempdir_guard::TempDirGuard, PathBuf, String) {
    let tmp = crate::tempdir_guard::TempDirGuard::new(prefix).expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "ToFu")
            .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
            .env("GIT_COMMITTER_NAME", "ToFu")
            .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    std::fs::create_dir_all(repo.join(".tofu")).unwrap();
    std::fs::write(
        repo.join(".tofu/green-spine.json"),
        br#"{"checkCommand":"true"}"#,
    )
    .unwrap();
    std::fs::write(repo.join("health.txt"), "ok\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base green"]);
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let head = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    (tmp, repo, head)
}

#[test]
fn green_spine_sweep_enqueues_once_per_revision_and_unchanged_revision_never_reruns() {
    let (_tmp, repo, head) = sweep_test_repo("tofu-gs-sweep-idem-");

    let enqueued = enqueue_green_spine_sweep(&repo, &head, GreenSpineSweepTrigger::Land)
        .expect("enqueue land sweep");
    let GreenSpineSweepEnqueue::Enqueued(receipt) = enqueued else {
        panic!("expected a new pending receipt, got {enqueued:?}");
    };
    assert_eq!(receipt.revision, head);
    assert_eq!(receipt.trigger, GreenSpineSweepTrigger::Land);
    assert_eq!(receipt.status, GreenSpineSweepStatus::Pending);

    let duplicate = enqueue_green_spine_sweep(&repo, &head, GreenSpineSweepTrigger::Ship)
        .expect("duplicate enqueue");
    match duplicate {
        GreenSpineSweepEnqueue::Duplicate(existing) => {
            assert_eq!(existing.revision, head);
            assert_eq!(
                existing.trigger,
                GreenSpineSweepTrigger::Land,
                "the first trigger owns the receipt"
            );
            assert_eq!(existing.status, GreenSpineSweepStatus::Pending);
        }
        other => panic!("expected duplicate receipt, got {other:?}"),
    }
    assert_eq!(
        green_spine_sweep_receipts(&repo).len(),
        1,
        "one durable receipt per revision"
    );

    let completed = drain_pending_green_spine_sweeps(&repo);
    assert_eq!(completed.len(), 1, "the accepted land runs the sweep once");
    assert_eq!(completed[0].revision, head);
    assert_eq!(completed[0].status, GreenSpineSweepStatus::Passed);
    assert!(completed[0].report.as_ref().is_some_and(|r| r.passed));

    let second_drain = drain_pending_green_spine_sweeps(&repo);
    assert!(
        second_drain.is_empty(),
        "an unchanged revision must not schedule a duplicate run: {second_drain:?}"
    );
    let stored = green_spine_sweep_receipt(&repo, &head).expect("durable receipt");
    assert_eq!(stored.status, GreenSpineSweepStatus::Passed);
}

#[test]
fn ship_request_markers_are_ingested_once_and_existing_receipts_suppress_duplicates() {
    let (_tmp, repo, head) = sweep_test_repo("tofu-gs-sweep-request-");
    let common = resolve_git_common_dir(repo.to_str().unwrap()).expect("git common dir");
    let requests = common.join("tofu-green-spine").join("requests");
    std::fs::create_dir_all(&requests).unwrap();
    let marker = requests.join(&head);

    std::fs::write(&marker, b"").unwrap();
    let completed = drain_pending_green_spine_sweeps(&repo);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].trigger, GreenSpineSweepTrigger::Ship);
    assert_eq!(completed[0].status, GreenSpineSweepStatus::Passed);
    assert!(!marker.exists(), "an ingested marker is consumed");

    // A second ship verification for the same revision writes another
    // marker; ingestion removes it without scheduling a second run.
    std::fs::write(&marker, b"").unwrap();
    let second = drain_pending_green_spine_sweeps(&repo);
    assert!(second.is_empty(), "unchanged revision must not run again");
    assert!(!marker.exists(), "a duplicate marker is consumed");
    assert_eq!(green_spine_sweep_receipts(&repo).len(), 1);
}
