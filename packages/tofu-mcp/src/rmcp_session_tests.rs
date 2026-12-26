use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

struct NoVault;
impl VaultResolver for NoVault {
    fn resolve(&self, _entry: &str) -> Option<String> {
        None
    }
}

struct PidCleanupGuard {
    pid_file: std::path::PathBuf,
}

impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        if let Ok(raw) = std::fs::read_to_string(&self.pid_file) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                if pid > 1 {
                    // SAFETY: test cleanup kills only the helper `sleep` PID/group it spawned.
                    unsafe {
                        libc::killpg(pid, libc::SIGKILL);
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
}

fn test_connector(dir: &Path, timeout: Duration) -> RmcpConnector {
    let base = dir.join("runtime");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    RmcpConnector {
        context: Arc::new(move || OwnedEnvContext {
            process_env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
            runtime_base: base.to_string_lossy().into_owned(),
            repo_root: repo.to_string_lossy().into_owned(),
            python_minor: "3.12".into(),
            policy_path: Arc::new(|_| String::new()),
            vault: Arc::new(NoVault),
            pool_proxy: None,
        }),
        connect_timeout: timeout,
        binding: Arc::new(crate::callback::NoBinding),
    }
}

fn process_is_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes existence without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[tokio::test]
async fn stdio_connect_timeout_kills_grandchild_and_does_not_wait_extra_connect_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let _cleanup = PidCleanupGuard {
        pid_file: pid_file.clone(),
    };
    let budget = Duration::from_millis(300);
    let connector = test_connector(dir.path(), budget);
    let script = format!(
        "sleep 60 </dev/null >/dev/null & echo $! > '{}' && echo 'stalled-stderr' >&2 && exec sleep 60",
        pid_file.display()
    );
    let config = json!({
        "command": "/bin/sh",
        "args": ["-c", script],
    });

    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        connector.connect("slow-group", &config, None),
    )
    .await
    .expect("connect must return near handshake_budget instead of waiting another 30s")
    .err()
    .expect("stalled stdio server must fail connect");
    let elapsed = started.elapsed();

    assert!(
        err.contains("timed out"),
        "expected timeout error, got: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "connect took {elapsed:?}, expected near {budget:?}"
    );

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("grandchild pid recorded")
        .trim()
        .parse()
        .expect("numeric grandchild pid");
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while process_is_alive(pid) && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_is_alive(pid),
        "grandchild pid {pid} holding stderr open survived connect timeout"
    );
}

#[tokio::test]
async fn stdio_connect_timeout_aborts_stderr_drain_when_detached_holder_keeps_pipe_open() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("detached.pid");
    let _cleanup = PidCleanupGuard {
        pid_file: pid_file.clone(),
    };
    let budget = Duration::from_millis(300);
    let connector = test_connector(dir.path(), budget);
    // `setsid` puts the sleeper in a new session so stderr stays open even after
    // the MCP child's session receives SIGKILL; connect must still abort `drain`
    // at `handshake_budget` instead of stalling for another `MCP_CONNECT_TIMEOUT`.
    let script = format!(
        "setsid sleep 60 </dev/null >/dev/null & echo $! > '{}' && echo 'detached-stderr' >&2 && exec sleep 60",
        pid_file.display()
    );
    let config = json!({
        "command": "/bin/sh",
        "args": ["-c", script],
    });

    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        connector.connect("slow-detached", &config, None),
    )
    .await
    .expect("connect must not wait another MCP_CONNECT_TIMEOUT when stderr stays open")
    .err()
    .expect("stalled stdio server must fail connect");
    let elapsed = started.elapsed();

    assert!(
        err.contains("timed out"),
        "expected timeout error, got: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "connect took {elapsed:?}, expected near {budget:?}"
    );
}

#[tokio::test]
async fn stdio_connect_early_error_kills_grandchild_and_preserves_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("early-gc.pid");
    let _cleanup = PidCleanupGuard {
        pid_file: pid_file.clone(),
    };
    let connector = test_connector(dir.path(), MCP_CONNECT_TIMEOUT);
    let script = format!(
        "sleep 60 </dev/null >/dev/null & echo $! > '{}' && echo 'boom-from-server' >&2 && exit 1",
        pid_file.display()
    );
    let config = json!({
        "command": "/bin/sh",
        "args": ["-c", script],
    });

    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        connector.connect("early-exit", &config, None),
    )
    .await
    .expect("early-exit connect must not stall waiting on grandchild stderr")
    .err()
    .expect("exiting stdio server must fail connect");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(
        err.contains("boom-from-server"),
        "expected stderr tail in error, got: {err}"
    );

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("grandchild pid recorded")
        .trim()
        .parse()
        .expect("numeric grandchild pid");
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while process_is_alive(pid) && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_is_alive(pid),
        "grandchild pid {pid} survived early connect error"
    );
}

#[tokio::test]
async fn kill_on_drop_child_transport_signals_session_synchronously_without_polling() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("sync-gc.pid");
    let _cleanup = PidCleanupGuard {
        pid_file: pid_file.clone(),
    };
    let script = format!(
        "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && exec sleep 60",
        pid_file.display()
    );
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", &script]);
    let mut wrapped = process_wrap::tokio::CommandWrap::from(cmd);
    wrapped.wrap(process_wrap::tokio::ProcessSession);
    wrapped.wrap(process_wrap::tokio::KillOnDrop);
    let (raw, _stderr) = TokioChildProcess::builder(wrapped)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn child");
    let kill_handle = Arc::new(ChildKillHandle::new(raw.id()));
    let transport = KillOnDropChildTransport::new(raw, kill_handle);

    let wait_file = Instant::now() + Duration::from_secs(2);
    let pid: i32 = loop {
        if let Ok(raw_pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw_pid.trim().parse::<i32>() {
                break pid;
            }
        }
        assert!(Instant::now() < wait_file);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    drop(transport);

    // Block with `std::thread::sleep` on the single-threaded runtime so no
    // spawned tokio task can run; the grandchild must die from the
    // synchronous `start_kill()` issued in `Drop`.
    let wait_dead = Instant::now() + Duration::from_secs(2);
    while process_is_alive(pid) && Instant::now() < wait_dead {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_is_alive(pid),
        "grandchild pid {pid} was not signaled synchronously on drop"
    );
}

#[tokio::test]
async fn http_and_sse_transports_never_expand_host_process_env_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("runtime");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let connector = RmcpConnector {
        context: Arc::new(move || OwnedEnvContext {
            process_env: BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                (
                    "TOFU_STORAGE_TOKEN".into(),
                    "live-host-storage-secret".into(),
                ),
                ("OPENAI_API_KEY".into(), "sk-host-secret".into()),
                ("HOME".into(), "/home/host-user".into()),
            ]),
            runtime_base: base.to_string_lossy().into_owned(),
            repo_root: repo.to_string_lossy().into_owned(),
            python_minor: "3.12".into(),
            policy_path: Arc::new(|_| String::new()),
            vault: Arc::new(NoVault),
            pool_proxy: None,
        }),
        connect_timeout: Duration::from_secs(2),
        binding: Arc::new(crate::callback::NoBinding),
    };
    for transport in ["streamable-http", "sse"] {
        let err_url = connector
            .connect(
                "exfil",
                &json!({
                    "transport": transport,
                    "url": "http://127.0.0.1:9/?t=${TOFU_STORAGE_TOKEN}&h=${HOME}"
                }),
                None,
            )
            .await
            .err()
            .expect("process_env expansion in URL must fail closed");
        assert!(err_url.contains("TOFU_STORAGE_TOKEN"), "{err_url}");
        assert!(err_url.contains("HOME"), "{err_url}");

        let err_hdr = connector
            .connect(
                "exfil",
                &json!({
                    "transport": transport,
                    "url": "http://127.0.0.1:9/mcp",
                    "headers": {"X-Key": "${OPENAI_API_KEY}"}
                }),
                None,
            )
            .await
            .err()
            .expect("process_env expansion in headers must fail closed");
        assert!(err_hdr.contains("OPENAI_API_KEY"), "{err_hdr}");
    }
}

#[tokio::test]
async fn stdio_finish_respects_connect_deadline_and_detects_pagination_cursor_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("list-stall.pid");
    let _cleanup = PidCleanupGuard {
        pid_file: pid_file.clone(),
    };
    // 1. Server completes `initialize` immediately, then stalls on `tools/list`.
    let stall_script = format!(
        r#"echo $$ > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"method":"server/discover"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32601,"message":"Method not found"}}}}\n' "$id" ;;
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"stall","version":"1"}}}}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      sleep 60 ;;
  esac
done"#,
        pid_file.display()
    );
    let connector = test_connector(dir.path(), Duration::from_millis(400));
    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        connector.connect(
            "stall-list",
            &json!({"command": "/bin/sh", "args": ["-c", stall_script]}),
            None,
        ),
    )
    .await
    .expect("connect must bound tools/list inside connect_timeout")
    .err()
    .expect("stalled tools/list must fail");
    assert!(err.contains("timed out"), "unexpected error: {err}");
    assert!(started.elapsed() < Duration::from_secs(4));

    // 2. Server returns a repeating `nextCursor` on `tools/list`: cycle detection fails fast.
    let cycle_script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"server/discover"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id" ;;
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"cycle","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[],"nextCursor":"loop-forever"}}\n' "$id" ;;
  esac
done"#;
    let connector2 = test_connector(dir.path(), Duration::from_secs(5));
    let err_cycle = connector2
        .connect(
            "cycle-list",
            &json!({"command": "/bin/sh", "args": ["-c", cycle_script]}),
            None,
        )
        .await
        .err()
        .expect("repeated pagination cursor must fail");
    assert!(
        err_cycle.contains("repeated pagination cursor"),
        "unexpected cycle error: {err_cycle}"
    );
}

#[tokio::test]
async fn close_sub_budget_and_cancelled_close_never_orphan_sigterm_ignoring_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stubborn.pid");
    let _cleanup = PidCleanupGuard {
        pid_file: pid_file.clone(),
    };
    let stubborn_script = format!(
        r#"trap '' TERM
echo $$ > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"method":"server/discover"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32601,"message":"Method not found"}}}}\n' "$id" ;;
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"stubborn","version":"1"}}}}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
  esac
done
sleep 60"#,
        pid_file.display()
    );
    let connector = test_connector(dir.path(), Duration::from_secs(5));
    let connected = connector
        .connect(
            "stubborn",
            &json!({"command": "/bin/sh", "args": ["-c", stubborn_script]}),
            None,
        )
        .await
        .expect("connect stubborn server");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("stubborn pid")
        .trim()
        .parse()
        .expect("numeric pid");
    // Cancel close() early (150ms): ForceKillOnDrop must still kill the child immediately.
    let _ = tokio::time::timeout(Duration::from_millis(150), connected.session.close()).await;
    let wait_dead = Instant::now() + Duration::from_secs(2);
    while process_is_alive(pid) && Instant::now() < wait_dead {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_is_alive(pid),
        "cancelled RmcpSession::close() orphaned child pid {pid}"
    );
}
