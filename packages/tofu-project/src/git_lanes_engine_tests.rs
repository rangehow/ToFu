use super::*;
use std::sync::{Arc, Mutex};

#[test]
fn batch_reads_drain_output_while_sending_input() {
    let dir = TempDirGuard::new("lanes-batch-pipes-").unwrap();
    let git = |args: &[&str], input: Option<&[u8]>| {
        lanes_git(dir.path(), args, &HashMap::new(), &[], "", input, true).unwrap()
    };
    git(&["init", "--bare"], None);
    let oid = git(&["hash-object", "-w", "--stdin"], Some(b"binary\x00\n")).stdout_str();
    // Both request and reply streams exceed a pipe buffer.
    let batch = oid.repeat(8192);
    let out = git(&["cat-file", "--batch"], Some(batch.as_bytes()));
    assert_eq!(
        out.stdout,
        format!("{} blob 8\nbinary\0\n\n", oid.trim())
            .repeat(8192)
            .as_bytes()
    );
}

#[test]
fn a_damaged_managed_manifest_is_quarantined_instead_of_read_as_unmanaged() {
    let fixture = TempDirGuard::new("lanes-manifest-damage-").unwrap();
    let common = fixture.path().join("common");
    fs::create_dir_all(&common).unwrap();
    let manifest = common.join("tofu-managed.json");
    let damaged = b"{\"version\": 1, \"paths\": [\"src/lib.rs\"";
    fs::write(&manifest, damaged).unwrap();

    // No trusted copy: the folder reads as unmanaged, the read never fails,
    // and the damaged bytes and a diagnostic are preserved.
    assert!(read_managed_manifest(&common).is_none());
    let quarantined: Vec<_> = fs::read_dir(&common)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(
        quarantined.len(),
        1,
        "the only copy of the manifest is kept"
    );
    assert_eq!(fs::read(&quarantined[0]).unwrap(), damaged);
    let recorded = crate::state_file::recovery_records(&manifest);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["kind"], "managed-folder-manifest");
    assert_eq!(recorded[0]["restored"], "empty");
}

#[test]
fn a_damaged_managed_manifest_recovered_from_its_last_known_good_copy_keeps_its_paths() {
    let fixture = TempDirGuard::new("lanes-manifest-recover-").unwrap();
    let common = fixture.path().join("common");
    fs::create_dir_all(&common).unwrap();
    let manifest = common.join("tofu-managed.json");
    let trusted = serde_json::to_vec(&crate::managed_repo_core::mr_build_manifest(
        &["src/lib.rs".to_owned()],
        &[],
        "baseline-commit",
        1024,
        512,
        None,
        &[],
    ))
    .unwrap();
    assert!(validate_manifest(
        &serde_json::from_slice(&trusted).unwrap()
    ));
    crate::state_file::write_document(&manifest, "managed-folder-manifest", &trusted).unwrap();
    // Truncate the primary the way an interrupted in-place writer would.
    crate::state_file::write_atomic(&manifest, &trusted[..trusted.len() / 2]).unwrap();

    let recovered = read_managed_manifest(&common).expect("the manifest is recoverable");
    assert!(validate_manifest(&recovered));
    assert_eq!(
        serde_json::to_vec(&recovered).unwrap(),
        trusted,
        "the served manifest is the last known good document"
    );
    assert_eq!(
        crate::state_file::recovery_records(&manifest)[0]["restored"],
        "last-known-good"
    );
}

#[test]
fn writer_identity_requires_registration_and_preserves_unusual_paths() {
    let fixture = TempDirGuard::new("writer-id-").unwrap();
    let repo = fixture.path().join("repository");
    let lane = fixture.path().join(if cfg!(unix) {
        "linked\ncheckout"
    } else {
        "linked checkout"
    });
    let copy = fixture.path().join("copy");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&copy).unwrap();
    let run = |args: &[&str]| {
        lanes_git(&repo, args, &HashMap::new(), &[], "", None, true)
            .unwrap()
            .stdout_str()
    };
    run(&["init", "-b", "main"]);
    run(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "--allow-empty",
        "-m",
        "init",
    ]);
    run(&[
        "worktree",
        "add",
        "--detach",
        "--",
        lane.to_str().unwrap(),
        "HEAD",
    ]);
    let writer = integration_writer(&repo, &lane).unwrap();
    assert_eq!(writer.checkout, fs::canonicalize(&lane).unwrap());
    assert_eq!(writer.head, run(&["rev-parse", "HEAD"]).trim());
    assert!(integration_writer(&repo, &repo).is_err());
    fs::copy(lane.join(".git"), copy.join(".git")).unwrap();
    assert!(integration_writer(&repo, &copy).is_err());
}

#[test]
#[ignore = "read-only performance probe from a linked development worktree"]
fn bench_integration_writer() {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (project, _) = resolve_repository(checkout, &HashMap::new()).unwrap();
    let start = Instant::now();
    for _ in 0..20 {
        std::hint::black_box(integration_writer(&project, checkout).unwrap());
    }
    eprintln!("integration writer x20 {:?}", start.elapsed());
}

#[cfg(unix)]
#[test]
fn worker_reservation_skips_an_occupied_generated_name() {
    let root = TempDirGuard::new("worker-name-").unwrap();
    let name = "worker-collision";
    let link = root.path().join(name);
    std::os::unix::fs::symlink("parked", &link).unwrap();
    let actual = reserve_worker_path(root.path(), name).unwrap();
    assert_ne!(actual, link);
    assert!(actual.is_dir());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("parked"));
}

#[cfg(unix)]
#[test]
fn worker_creation_pins_the_branch_in_one_read_before_registration() {
    let fixture = TempDirGuard::new("worker-preflight-").unwrap();
    let root = fixture.path();
    let repo = root.join("repo");
    let lanes = root.join("lanes");
    fs::create_dir(&repo).unwrap();
    let env = HashMap::from([
        ("HOME".to_owned(), root.to_string_lossy().into_owned()),
        ("PATH".to_owned(), std::env::var("PATH").unwrap()),
    ]);
    let run = |args: &[&str]| {
        lanes_git(&repo, args, &env, &[], "", None, true)
            .unwrap()
            .stdout_str()
    };
    run(&["init", "-b", "main"]);
    let top = repo.to_str().unwrap();
    let parent = lanes.to_str().unwrap();
    let branch = "swarm/abc/worker-1";
    assert!(lanes_create(top, branch, None, parent, &env).is_err());
    run(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "--allow-empty",
        "-m",
        "init",
    ]);
    let head = run(&["rev-parse", "HEAD"]);
    let trace = root.join("trace");
    // Only this fixture's Git children see the trace configuration.
    run(&[
        "config",
        "--file",
        root.join(".gitconfig").to_str().unwrap(),
        "trace2.eventTarget",
        trace.to_str().unwrap(),
    ]);
    let commands = || {
        let events = fs::read_to_string(&trace).unwrap();
        events
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["event"] == "cmd_name")
            .map(|event| event["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let created = lanes_create_with_admin_lock(top, branch, None, parent, &env, || {
        assert_eq!(commands(), ["rev-parse"]);
    })
    .unwrap();
    assert_eq!(created["head"], head.trim());
    assert_eq!(branch_tip(&repo, branch, &env), head.trim());
    fs::write(&trace, "").unwrap();
    let error = create_worker_lane(top, branch, None, parent, &env).unwrap_err();
    assert!(error.to_string().contains("already exists"));
    assert_eq!(commands(), ["rev-parse"]);
    assert!(lanes_create(top, "swarm/abc/bad..name", None, parent, &env).is_err());
    assert_eq!(fs::read_dir(&lanes).unwrap().count(), 1);

    let detached = root.join("detached");
    let detached = detached.to_str().unwrap();
    run(&["worktree", "add", "--detach", detached, "HEAD"]);
    let second = "swarm/abc/worker-2";
    let err = lanes_create(detached, second, None, parent, &env).unwrap_err();
    assert!(err.to_string().contains("has no branch checked out"));
    assert_eq!(fs::read_dir(&lanes).unwrap().count(), 1);
    let pinned = lanes_create(detached, second, Some(head.trim()), parent, &env).unwrap();
    assert_eq!(pinned["head"], head.trim());
}

#[test]
fn concurrent_lanes_create_and_remove_with_admin_lock_populate_and_clean_cleanly() {
    let fixture = TempDirGuard::new("lanes-concurrent-admin-lock-").unwrap();
    let repo = fixture.path().join("repo");
    let lane_root = fixture.path().join("lanes");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&lane_root).unwrap();
    let env = HashMap::new();
    let run = |dir: &Path, args: &[&str]| {
        lanes_git(dir, args, &env, &[], "", None, true)
            .unwrap()
            .stdout_str()
    };
    run(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("seed.txt"), "seed\n").unwrap();
    run(&repo, &["add", "seed.txt"]);
    run(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
    let top_s = repo.to_string_lossy().into_owned();
    let root_s = lane_root.to_string_lossy().into_owned();
    let admin_lock = Arc::new(Mutex::new(()));

    // Fan out 6 parallel worktree creations sharing only the short admin lock.
    let created: Vec<(String, PathBuf)> = std::thread::scope(|scope| {
        (0..6)
            .map(|idx| {
                let branch = format!("dag/1/worker-{idx}");
                let top_s = top_s.clone();
                let root_s = root_s.clone();
                let env = env.clone();
                let lock = Arc::clone(&admin_lock);
                scope.spawn(move || {
                    let out =
                        lanes_create_with_admin_lock(&top_s, &branch, None, &root_s, &env, || {
                            lock.lock().unwrap()
                        })
                        .unwrap();
                    let path = PathBuf::from(out["path"].as_str().unwrap());
                    assert_eq!(fs::read_to_string(path.join("seed.txt")).unwrap(), "seed\n");
                    (branch, path)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    assert_eq!(created.len(), 6);
    let refuse_duplicate = |branch: &str| {
        let before = fs::read_dir(&lane_root).unwrap().count();
        let err = lanes_create(&top_s, branch, None, &root_s, &env).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_dir(&lane_root).unwrap().count(), before);
    };
    refuse_duplicate(&created[0].0);

    // Fan out 6 parallel worktree removals (all merged into main since ahead == 0).
    let parents = vec![root_s.clone()];
    let outcomes: Vec<String> = std::thread::scope(|scope| {
        created
            .into_iter()
            .map(|(branch, _)| {
                let top_s = top_s.clone();
                let root_s = root_s.clone();
                let parents = parents.clone();
                let env = env.clone();
                let lock = Arc::clone(&admin_lock);
                scope.spawn(move || {
                    let out = lanes_remove_with_admin_lock(
                        &top_s,
                        &branch,
                        &root_s,
                        &parents,
                        true,
                        &env,
                        || lock.lock().unwrap(),
                    )
                    .unwrap();
                    out["outcome"].as_str().unwrap().to_owned()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    assert!(outcomes.iter().any(|o| o == "spare"));
    assert!(outcomes.iter().any(|o| o == "removed"));
    // No staging `.tofu-removing-*` directories may remain after cleanup.
    let stray_removing = fs::read_dir(&lane_root).unwrap().flatten().any(|ent| {
        ent.file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".tofu-removing-"))
    });
    assert!(!stray_removing);
    // Refusing an existing branch must not claim the spare.
    refuse_duplicate("main");
    // A follow-up creation recycles the retained spare worktree cleanly.
    let recycled =
        lanes_create_with_admin_lock(&top_s, "dag/1/recycled", None, &root_s, &env, || {
            admin_lock.lock().unwrap()
        })
        .unwrap();
    assert_eq!(recycled["recycled"], true);
    let recycled_path = PathBuf::from(recycled["path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(recycled_path.join("seed.txt")).unwrap(),
        "seed\n"
    );
}

#[cfg(unix)]
#[test]
fn git_output_with_input_bounded_rejects_oversized_stdout_and_drains_when_allowed() {
    let dir = TempDirGuard::new("lanes-bounded-out-").unwrap();
    let cap = 4096usize;

    let marker_fail = dir.path().join("marker-fail");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"head -c 262144 /dev/zero && printf ok > "$1""#,
        "_",
        marker_fail.to_str().unwrap(),
    ]);
    let err = git_output_with_input_bounded(&mut cmd, None, Duration::from_secs(5), cap)
        .expect_err("oversized stdout must fail closed by default");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(fs::read_to_string(&marker_fail).unwrap(), "ok");

    let marker_allow = dir.path().join("marker-allow");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"head -c 262144 /dev/zero && printf ok > "$1""#,
        "_",
        marker_allow.to_str().unwrap(),
    ]);
    let out = git_output_with_input_bounded_opts(
        &mut cmd,
        None,
        BoundedSubprocessOptions {
            timeout: Duration::from_secs(5),
            max_output_bytes: cap,
            fail_on_stdout_truncate: false,
            discard_stdout: false,
        },
    )
    .expect("oversized stdout must drain and succeed when allowed");
    assert!(out.status.success());
    assert_eq!(out.stdout.len(), cap);
    assert!(out.stdout.iter().all(|&b| b == 0));
    assert_eq!(fs::read_to_string(&marker_allow).unwrap(), "ok");

    let marker_discard = dir.path().join("marker-discard");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"head -c 262144 /dev/zero && head -c 262144 /dev/zero >&2 && printf ok > "$1""#,
        "_",
        marker_discard.to_str().unwrap(),
    ]);
    let out = git_output_with_input_bounded_opts(
        &mut cmd,
        None,
        BoundedSubprocessOptions {
            timeout: Duration::from_secs(5),
            max_output_bytes: cap,
            fail_on_stdout_truncate: false,
            discard_stdout: true,
        },
    )
    .expect("discard_stdout must null stdout and cap drained stderr");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr.len(), cap);
    assert_eq!(fs::read_to_string(&marker_discard).unwrap(), "ok");

    // Exact cap passes; oversized stderr does not trigger stdout truncation failure.
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        "head -c 4096 /dev/zero && head -c 262144 /dev/zero >&2",
    ]);
    let out = git_output_with_input_bounded(&mut cmd, None, Duration::from_secs(5), cap)
        .expect("exact stdout cap and verbose stderr must succeed");
    assert!(out.status.success());
    assert_eq!(out.stdout.len(), cap);
    assert_eq!(out.stderr.len(), cap);
}

#[cfg(unix)]
#[test]
fn git_output_with_input_bounded_times_out_promptly_with_grandchild_holding_stdout() {
    let dir = TempDirGuard::new("lanes-bounded-timeout-").unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"sleep 3 & echo "$!" > "$1"; exec sleep 3"#,
        "_",
        pid_file.to_str().unwrap(),
    ]);
    let cleanup_pid = |path: &Path| {
        if let Ok(raw) = fs::read_to_string(path) {
            let pid = raw.trim();
            if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
                let _ = Command::new("kill")
                    .args(["-9", pid])
                    .stderr(Stdio::null())
                    .status();
            }
        }
    };
    let started = Instant::now();
    let result = git_output_with_input_bounded(&mut cmd, None, Duration::from_millis(150), 4096);
    let elapsed = started.elapsed();
    cleanup_pid(&pid_file);
    let err = result.expect_err("hung child must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout must not block on grandchild stdout, took {elapsed:?}"
    );

    // Even if the direct child exits 0 immediately, a grandchild holding
    // stdout open must still time out promptly instead of blocking.
    let pid_file_exit = dir.path().join("grandchild-exit.pid");
    let mut exit_cmd = Command::new("/bin/sh");
    exit_cmd.args([
        "-c",
        r#"sleep 3 & echo "$!" > "$1"; echo hi"#,
        "_",
        pid_file_exit.to_str().unwrap(),
    ]);
    let started_exit = Instant::now();
    let exit_res =
        git_output_with_input_bounded(&mut exit_cmd, None, Duration::from_millis(150), 4096);
    let elapsed_exit = started_exit.elapsed();
    cleanup_pid(&pid_file_exit);
    assert_eq!(
        exit_res
            .expect_err("leaked grandchild stdout must time out")
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    assert!(
        elapsed_exit < Duration::from_secs(2),
        "post-exit grandchild pipe timeout took {elapsed_exit:?}"
    );

    let mut ok_cmd = Command::new("true");
    let out = git_output_with_input_bounded(&mut ok_cmd, None, Duration::MAX, 4096)
        .expect("Duration::MAX must not overflow deadline");
    assert!(out.status.success());
}

#[cfg(unix)]
#[test]
fn git_output_with_input_bounded_echoes_large_stdin_and_preserves_broken_pipe() {
    let payload = vec![b'k'; 300 * 1024];
    let mut cat_cmd = Command::new("cat");
    let out = git_output_with_input_bounded(
        &mut cat_cmd,
        Some(&payload),
        Duration::from_secs(5),
        512 * 1024,
    )
    .expect("large stdin echoed within cap must not deadlock");
    assert!(out.status.success());
    assert_eq!(out.stdout, payload);

    let big = vec![b'b'; 512 * 1024];
    let mut true_cmd = Command::new("true");
    let err =
        git_output_with_input_bounded(&mut true_cmd, Some(&big), Duration::from_secs(5), 4096)
            .expect_err("exit-zero broken pipe must surface BrokenPipe");
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

    let mut fail_cmd = Command::new("/bin/sh");
    fail_cmd.args(["-c", "echo refused >&2; exit 7"]);
    let out =
        git_output_with_input_bounded(&mut fail_cmd, Some(&big), Duration::from_secs(5), 4096)
            .expect("non-zero exit with broken pipe must preserve diagnostic");
    assert_eq!(out.status.code(), Some(7));
    assert!(String::from_utf8_lossy(&out.stderr).contains("refused"));
}
