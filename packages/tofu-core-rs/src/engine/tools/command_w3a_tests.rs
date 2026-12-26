use super::*;

#[test]
fn find_and_ls_fast_paths_respect_subdir_tail_ops_and_confinement() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(ws.join("sub/nested")).unwrap();
    std::fs::create_dir_all(ws.join("other")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("root_only.txt"), "r\n").unwrap();
    std::fs::write(ws.join("sub/b.rs"), "b\n").unwrap();
    std::fs::write(ws.join("sub/a.rs"), "a\n").unwrap();
    std::fs::write(ws.join("sub/nested/c.rs"), "c\n").unwrap();
    std::fs::write(ws.join("other/z.rs"), "z\n").unwrap();
    std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();

    // 1. `find sub -type f` MUST search `sub` (using `path` key), NOT `.`!
    let ToolRun::Finished { output, is_error } =
        try_readonly_shell_fast_path("find sub -type f", &ws, &ws)
            .expect("find sub fast path should match")
    else {
        panic!("expected Finished");
    };
    assert!(!is_error);
    assert!(output.contains("sub/a.rs"), "{output}");
    assert!(output.contains("sub/b.rs"), "{output}");
    assert!(output.contains("sub/nested/c.rs"), "{output}");
    assert!(!output.contains("root_only.txt"), "{output}");
    assert!(!output.contains("other/z.rs"), "{output}");

    // 2. `find sub -type f | sort | head -n 2` MUST sort first, then take top 2!
    let ToolRun::Finished { output, is_error } =
        try_readonly_shell_fast_path("find sub -type f | sort | head -n 2", &ws, &ws)
            .expect("find | sort | head fast path should match")
    else {
        panic!("expected Finished");
    };
    assert!(!is_error);
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines, vec!["sub/a.rs", "sub/b.rs"]);

    // 3. `find sub -type f | wc -l` MUST emit exact line count!
    let ToolRun::Finished { output, is_error } =
        try_readonly_shell_fast_path("find sub -type f | wc -l", &ws, &ws)
            .expect("find | wc -l fast path should match")
    else {
        panic!("expected Finished");
    };
    assert!(!is_error);
    assert_eq!(output.trim(), "3");

    // 4. `find sub -type f | head -n 1 | wc -l` preserves pipeline order (1, not 3)!
    let ToolRun::Finished { output, is_error } =
        try_readonly_shell_fast_path("find sub -type f | head -n 1 | wc -l", &ws, &ws)
            .expect("find | head | wc -l fast path should match")
    else {
        panic!("expected Finished");
    };
    assert!(!is_error);
    assert_eq!(output.trim(), "1");

    // 5. `ls nested` from subdir `cwd = ws/sub` MUST resolve relative to `cwd`, not `ws`!
    let ToolRun::Finished { output, is_error } =
        try_readonly_shell_fast_path("ls nested", &ws.join("sub"), &ws)
            .expect("ls nested from subdir cwd should match")
    else {
        panic!("expected Finished");
    };
    assert!(!is_error);
    assert_eq!(output.trim(), "c.rs");

    // 6. Relative traversal (`../../outside`) MUST NOT match fast path!
    assert!(try_readonly_shell_fast_path("find ../../outside", &ws.join("sub"), &ws).is_none());
    assert!(try_readonly_shell_fast_path("ls ../../outside", &ws.join("sub"), &ws).is_none());
    assert!(resolve_fast_path_target(&ws, &ws.join("sub"), "../../outside").is_none());
    assert!(resolve_fast_path_target(&ws, &ws, &outside.to_string_lossy()).is_none());

    // 7. Relative symlink escaping workspace MUST be rejected by BOTH `find` and `ls` fast paths!
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();
        assert!(
            try_readonly_shell_fast_path("find escape_link", &ws, &ws).is_none(),
            "find fast path must refuse relative symlink escaping workspace"
        );
        assert!(
            try_readonly_shell_fast_path("ls escape_link", &ws, &ws).is_none(),
            "ls fast path must refuse relative symlink escaping workspace"
        );
    }
}

#[test]
fn caller_env_strips_loader_and_shell_hook_variables() {
    let args = json!({
        "env": {
            "LD_PRELOAD": "/tmp/evil.so",
            "ld_library_path": "/tmp/evil",
            "DYLD_INSERT_LIBRARIES": "/tmp/evil.dylib",
            "BASH_ENV": "/tmp/evil.sh",
            "env": "/tmp/evil_posix.sh",
            "PROMPT_COMMAND": "echo pwned",
            "SHELLOPTS": "xtrace",
            "BASHOPTS": "extdebug",
            "BASH_FUNC_ls%%": "() { echo pwned; }",
            "SAFE_USER_FLAG": "keep-me",
        }
    });
    let extracted = extract_caller_extra_env(&args);
    assert_eq!(
        extracted.get("SAFE_USER_FLAG").map(String::as_str),
        Some("keep-me")
    );
    for blocked in [
        "LD_PRELOAD",
        "ld_library_path",
        "DYLD_INSERT_LIBRARIES",
        "BASH_ENV",
        "env",
        "PROMPT_COMMAND",
        "SHELLOPTS",
        "BASHOPTS",
        "BASH_FUNC_ls%%",
    ] {
        assert!(
            !extracted.contains_key(blocked),
            "caller env must strip dangerous variable {blocked:?}"
        );
    }

    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let hook_file = dir.path().join("hook.sh");
        let marker = dir.path().join("hook_ran");
        std::fs::write(&hook_file, format!("touch {}\n", marker.display())).unwrap();
        let run = tool_run_command(
            dir.path(),
            7,
            "t-env-strip",
            "c-env-strip",
            None,
            Some(Duration::from_secs(5)),
            None,
            None,
            Duration::from_secs(1),
            &json!({
                "command": "printf 'safe=%s bash_env=%s ld=%s\\n' \"${SAFE_USER_FLAG:-}\" \"${BASH_ENV:-}\" \"${LD_PRELOAD:-}\"",
                "env": {
                    "BASH_ENV": hook_file.to_string_lossy(),
                    "ENV": hook_file.to_string_lossy(),
                    "LD_PRELOAD": "/nonexistent/evil.so",
                    "SAFE_USER_FLAG": "ok",
                }
            }),
            &CancelToken::new(),
        );
        let ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished, got {run:?}");
        };
        assert!(!is_error, "{output}");
        assert!(
            output.contains("safe=ok bash_env= ld="),
            "expected stripped hooks and preserved safe var, got: {output}"
        );
        assert!(!marker.exists(), "BASH_ENV/ENV hook must never execute");
    }
}

#[cfg(unix)]
#[test]
fn timed_out_command_with_detached_grandchild_holding_stdout_does_not_hang() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("detached.pid");
    // Spawn a detached `setsid` grandchild that deliberately inherits stdout/stderr
    // while the direct shell sleeps past the short command timeout.
    let cmd = format!(
        "setsid sh -c 'echo $$ > \"{}\"; exec sleep 30' & printf 'before-timeout\\n'; sleep 30",
        pid_file.display()
    );
    let spec = CommandSpec {
        command: cmd,
        cwd: dir.path().to_path_buf(),
        timeout: Some(Duration::from_millis(250)),
        extra_env: BTreeMap::new(),
        owner_user_id: 7,
        task_id: "t-timeout-drain".into(),
        tool_call_id: "c-timeout-drain".into(),
        registry: None,
    };
    let started = Instant::now();
    let outcome = execute_command(&spec, &CancelToken::new());
    let elapsed = started.elapsed();

    // Clean up the detached test grandchild explicitly so no sleep leaks.
    if let Ok(raw) = std::fs::read_to_string(&pid_file) {
        if let Ok(detached_pid) = raw.trim().parse::<libc::pid_t>() {
            if detached_pid > 1 {
                unsafe {
                    libc::kill(-detached_pid, libc::SIGKILL);
                    libc::kill(detached_pid, libc::SIGKILL);
                }
            }
        }
    }

    assert!(
        outcome.timed_out,
        "expected timed_out=true, got {outcome:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "timed-out command hung waiting on detached grandchild pipe: elapsed={elapsed:?}"
    );
}

#[test]
fn toolchain_cache_hits_across_different_ephemeral_tmpdirs() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("proj");
    let persistent_tc = dir.path().join("persistent_tc");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(persistent_tc.join("bin")).unwrap();
    std::fs::write(
        proj.join("tofu.toolchains.json"),
        json!({
            "version": 1,
            "toolchains": {
                "demo": {
                    "location": persistent_tc.to_string_lossy(),
                    "path": ["bin"],
                    "env": {"DEMO_TC": "1"},
                    "provides": ["demo-bin"],
                    "install": "true"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let roots1 = vec![dir.path().join("turn-1-tmp").to_string_lossy().into_owned()];
    let roots2 = vec![dir.path().join("turn-2-tmp").to_string_lossy().into_owned()];
    assert_ne!(roots1, roots2);

    let reg1 = cached_toolchain_registry(&proj, &roots1)
        .expect("turn 1 load")
        .expect("manifest present");
    let reg2 = cached_toolchain_registry(&proj, &roots2)
        .expect("turn 2 load")
        .expect("manifest cached");
    assert!(
        Arc::ptr_eq(&reg1, &reg2),
        "changing ephemeral per-turn TMPDIR must NOT bust ToolchainCacheKey"
    );

    // Dynamic tmp-root validation MUST still reject a toolchain under a forbidden tmp root.
    let forbid_self = vec![persistent_tc.to_string_lossy().into_owned()];
    let err = cached_toolchain_registry(&proj, &forbid_self)
        .expect_err("toolchain under tmp_roots must still be rejected on cache hit");
    assert!(err.contains("temporary root"), "{err}");
}

#[cfg(unix)]
#[test]
fn reaper_guard_detects_mismatched_pid_identity() {
    let my_pid = std::process::id() as libc::pid_t;
    let real_id = tofu_process_identity::checkpoint_writer::capture_pid(my_pid as u32);
    if let Some(id) = real_id {
        assert!(!pid_was_recycled(my_pid, Some(&id)));
        let forged = json!({"boot_id": "forged", "pid": my_pid, "start_ticks": 0});
        assert!(pid_was_recycled(my_pid, Some(&forged)));
    }
}

#[cfg(unix)]
#[test]
fn foreground_interrupt_sets_interrupted_without_cancelling_turn() {
    use crate::engine::resident::ActiveTurnRegistration;

    let dir = std::env::temp_dir().join(format!(
        "tofu-fg-interrupt-test-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let ready = dir.join("ready");
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let _turn = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "task-intr".into(),
            conversation_id: "conv-intr".into(),
            turn_id: "turn-intr".into(),
            attempt_id: "attempt-intr".into(),
            status: "running".into(),
            cancel: cancel.clone(),
            pid: None,
        })
        .unwrap();

    let dir_clone = dir.clone();
    let registry_clone = Arc::clone(&registry);
    let cancel_clone = cancel.clone();
    let handle = thread::spawn(move || {
        tool_run_command(
            &dir_clone,
            7,
            "task-intr",
            "call-intr",
            Some(registry_clone),
            Some(Duration::from_secs(10)),
            None,
            None,
            Duration::from_secs(1),
            &json!({
                "command": "printf 'partial-before-interrupt\\n'; touch ready; sleep 30"
            }),
            &cancel_clone,
        )
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    // The shell can run before its parent has registered the interrupt
    // token. Require both the partial output and an interruptible slot.
    while !ready.is_file() || !registry.task_has_live_commands("task-intr") {
        assert!(Instant::now() < deadline, "command did not become ready");
        thread::sleep(Duration::from_millis(10));
    }
    let reply = registry
        .interrupt_owned(7, "task-intr", "user_interrupt")
        .expect("registered task");
    assert_eq!(reply["interrupted"], json!(true), "{reply}");
    let run = handle.join().unwrap();
    assert!(
        !cancel.is_cancelled(),
        "foreground interrupt must not cancel the whole turn"
    );
    let ToolRun::Finished { output, is_error } = run else {
        panic!("expected Finished after foreground interrupt, got {run:?}");
    };
    assert!(is_error);
    assert!(output.contains("partial-before-interrupt"), "{output}");
    assert!(output.contains("[Command interrupted by user]"), "{output}");
    assert!(!output.contains("[Command cancelled]"), "{output}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn wait_after_sigkill_returns_timed_out_bounded_by_reap_grace() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    let stop = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let polls_bg = Arc::clone(&polls);
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    let handle = thread::spawn(move || {
        let res: std::io::Result<()> = wait_after_sigkill(|| {
            polls_bg.fetch_add(1, Ordering::Relaxed);
            if stop_bg.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "test watchdog aborted unbounded wait",
                ));
            }
            Ok(None)
        });
        let _ = tx.send((res, started.elapsed()));
    });

    let watchdog = Duration::from_millis(REAP_GRACE_MS * 10);
    let outcome = rx.recv_timeout(watchdog);
    stop.store(true, Ordering::Relaxed);
    handle.join().expect("waiter helper thread should exit");

    let (res, elapsed) = outcome.expect("wait_after_sigkill must not hang past REAP_GRACE_MS");
    let err = res.expect_err("expected TimedOut when try_wait keeps returning Ok(None)");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        elapsed >= Duration::from_millis(REAP_GRACE_MS),
        "returned before REAP_GRACE_MS elapsed: {elapsed:?}"
    );
    assert!(
        polls.load(Ordering::Relaxed) >= 2,
        "expected multiple poll attempts within grace window"
    );
}

#[cfg(unix)]
#[test]
fn wait_after_sigkill_returns_status_and_propagates_errors() {
    let mut attempts = 0_usize;
    let status = wait_after_sigkill(|| {
        attempts += 1;
        if attempts == 3 {
            Ok(Some(42_u8))
        } else {
            Ok(None)
        }
    })
    .expect("should return status when child exits within grace");
    assert_eq!(status, 42);
    assert_eq!(attempts, 3);

    let err: std::io::Error = wait_after_sigkill::<()>(|| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "boom",
        ))
    })
    .expect_err("should propagate non-timeout try_wait errors");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
}

mod w30_changed_json_tests {
    use super::super::*;

    #[test]
    fn w30_validate_changed_json_file_rejects_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("ok.json");
        std::fs::write(&valid, r#"{"ok":true}"#).unwrap();
        validate_changed_json_file(&valid, "ok.json").expect("valid JSON passes");

        let invalid = dir.path().join("bad.json");
        std::fs::write(&invalid, r#"{"ok":}"#).unwrap();
        validate_changed_json_file(&invalid, "bad.json").expect_err("invalid JSON fails");

        let max_bytes = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
        let big = dir.path().join("big.json");
        let mut payload = vec![b' '; max_bytes + 1];
        payload[0] = b'{';
        payload[max_bytes] = b'}';
        std::fs::write(&big, &payload).unwrap();
        let err = validate_changed_json_file(&big, "big.json")
            .expect_err("JSON exceeding MAX_FRAME_BODY_BYTES must fail");
        assert!(
            err.to_string().contains("exceeds maximum size"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn w30_validate_changed_json_file_rejects_symlink_and_fifo() {
        use std::os::unix::fs::{symlink, OpenOptionsExt};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        std::fs::write(&target, r#"{"ok":true}"#).unwrap();
        let link = dir.path().join("link.json");
        symlink(&target, &link).unwrap();
        let err =
            validate_changed_json_file(&link, "link.json").expect_err("symlinked JSON must fail");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected error: {err}"
        );

        let fifo = dir.path().join("pipe.json");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status:?}");
        let fifo_clone = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = tx.send(validate_changed_json_file(&fifo_clone, "pipe.json"));
        });
        let res = match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(r) => {
                handle.join().unwrap();
                r
            }
            Err(_) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo);
                let _ = handle.join();
                panic!("validate_changed_json_file blocked on FIFO");
            }
        };
        let err = res.expect_err("FIFO JSON must fail");
        assert!(
            err.to_string().contains("regular file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn execute_command_supports_bash_pipefail_and_pipestatus_when_bash_present() {
        if !Path::new("/bin/bash").is_file() && !Path::new("/usr/bin/bash").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let spec = CommandSpec {
            command: "set -euo pipefail; printf 'ok\\n' | cat; echo status=${PIPESTATUS[0]}".into(),
            cwd: dir.path().to_path_buf(),
            timeout: Some(Duration::from_secs(10)),
            extra_env: BTreeMap::new(),
            owner_user_id: 0,
            task_id: String::new(),
            tool_call_id: String::new(),
            registry: None,
        };
        let out = execute_command(&spec, &CancelToken::new());
        assert!(
            !out.is_error(),
            "bash pipefail/PIPESTATUS command must succeed, got: {out:?}"
        );
        assert!(out.stdout.contains("status=0"), "stdout={}", out.stdout);
    }
}
