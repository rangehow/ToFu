use super::*;
use crate::approval::ApprovalSpec;
use serde_json::json;

#[test]
fn quota_messages_classify_without_forwarding_text() {
    assert_eq!(
        classify_rpc_error(-32000, "FreeUsageLimitError: Free usage limit reached"),
        RuntimeError::unavailable("free_limit_exceeded")
    );
    assert_eq!(
        classify_rpc_error(429, "GoUsageLimitError"),
        RuntimeError::unavailable("go_limit_exceeded")
    );
    assert_eq!(
        classify_rpc_error(
            -32603,
            "Internal error: OpenCode Go monthly usage limit reached. Switch to a free model."
        ),
        RuntimeError::unavailable("go_limit_exceeded")
    );
    assert_eq!(
        classify_rpc_error(429, "BudgetLimitError: workspace budget"),
        RuntimeError::unavailable("budget_limit_exceeded")
    );
    assert_eq!(
        classify_rpc_error(429, "free usage limit hit for secret@user"),
        RuntimeError::unavailable("free_limit_exceeded")
    );
    assert_eq!(
        classify_rpc_error(-32601, "Method not supported"),
        RuntimeError::Rpc { code: -32601 }
    );
    // ACP AUTH_REQUIRED (-32000) stays Rpc { code: -32000 } for AcpRuntime
    // vendor auth-method handling.
    assert_eq!(
        classify_rpc_error(-32000, "Authentication required: provider auth"),
        RuntimeError::Rpc { code: -32000 }
    );
}

#[test]
fn structured_opencode_acp_error_data_classifies_error_name_status_and_retry_after() {
    // Exact wire shape emitted by opencode v2.5.1 ACP on Go monthly limit.
    let go_limit = json!({
        "code": -32603,
        "message": "Internal error: OpenCode Go monthly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.",
        "data": {
            "service": "session",
            "errorName": "provider.go-limit",
            "status": 429,
            "retryAfterMs": 404229000
        }
    });
    let err = classify_rpc_error_value(&go_limit);
    assert_eq!(
        err,
        RuntimeError::unavailable_with_retry("go_limit_exceeded", Some(404_229_000))
    );
    assert_eq!(err.retry_after_ms(), Some(404_229_000));
    assert!(!err.retryable());
    assert!(!err.to_string().contains("OpenCode Console"));

    // Model budget limit & free limit & rate limit & auth & timeout & content filter.
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.model-budget-limit", "retryAfterMs": 60000}
        })),
        RuntimeError::unavailable_with_retry("budget_limit_exceeded", Some(60_000))
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.rate-limit", "status": 429, "retryAfterMs": 15000}
        })),
        RuntimeError::unavailable_with_retry("rate_limit_exceeded", Some(15_000))
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.auth", "status": 401}
        })),
        RuntimeError::auth_required("runtime_auth_required")
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.go-access", "status": 403}
        })),
        RuntimeError::auth_required("runtime_auth_required")
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.timeout"}
        })),
        RuntimeError::unavailable("upstream_timeout")
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.transport"}
        })),
        RuntimeError::unavailable("upstream_network_error")
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"errorName": "provider.content-filter"}
        })),
        RuntimeError::unavailable("content_filter")
    );
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32602,
            "message": "Invalid params: model not found: opencode-go/old",
            "data": {"providerId": "opencode-go", "modelId": "old"}
        })),
        RuntimeError::unavailable("model_unavailable")
    );
    // Fallback to HTTP status when errorName is absent.
    assert_eq!(
        classify_rpc_error_value(&json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"status": 503, "retryAfterSeconds": 12}
        })),
        RuntimeError::unavailable_with_retry("upstream_internal_error", Some(12_000))
    );
}

#[cfg(unix)]
fn spawn_sh(
    script: &str,
    jsonrpc: Option<&str>,
    handler: Option<Arc<ServerHandler>>,
    approval_mode: ApprovalMode,
) -> JsonLineProcess {
    let cwd = std::env::current_dir().unwrap();
    JsonLineProcess::spawn(
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        cwd.to_str().unwrap(),
        None,
        jsonrpc,
        handler,
        approval_mode,
    )
    .expect("spawn /bin/sh transport")
}

#[test]
fn spawn_rejects_blank_or_missing_executable_with_typed_unavailable_error() {
    let cwd = std::env::current_dir().unwrap();
    let blank_err = match JsonLineProcess::spawn(
        "   ",
        &[],
        cwd.to_str().unwrap(),
        None,
        None,
        None,
        ApprovalMode::Deny,
    ) {
        Ok(_) => panic!("blank executable must be rejected"),
        Err(err) => err,
    };
    assert_eq!(blank_err, RuntimeError::unavailable("agent_cli_missing"));

    let missing_err = match JsonLineProcess::spawn(
        "/nonexistent/tofu-agent-runtime-missing-binary",
        &[],
        cwd.to_str().unwrap(),
        None,
        None,
        None,
        ApprovalMode::Deny,
    ) {
        Ok(_) => panic!("missing binary must fail spawn"),
        Err(err) => err,
    };
    assert_eq!(
        missing_err,
        RuntimeError::unavailable("agent_cli_spawn_failed")
    );
}

#[cfg(unix)]
#[test]
fn request_notify_and_jsonrpc_version_injection_round_trip() {
    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"ping"'*)
            case "$line" in
                *'"jsonrpc":"2.0"'*) has_ver=true ;;
                *) has_ver=false ;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true,"has_jsonrpc":%s}}\n' "$id" "$has_ver"
            ;;
        *'"method":"note"'*)
            printf '{"jsonrpc":"2.0","method":"ack","params":{"ok":true}}\n'
            ;;
    esac
done
"#;
    let mut proc = spawn_sh(script, Some("2.0"), None, ApprovalMode::Deny);
    assert!(proc.pid().is_some());
    assert!(proc.running());

    let reply = proc.request("ping", json!({"x": 1})).unwrap();
    assert_eq!(reply, json!({"pong": true, "has_jsonrpc": true}));

    proc.notify("note", Some(json!({"k": "v"}))).unwrap();
    match proc.next_message().unwrap() {
        Incoming::Notification(val) => {
            assert_eq!(val["method"], json!("ack"));
            assert_eq!(val["params"]["ok"], json!(true));
        }
        other => panic!("expected ack notification, got {other:?}"),
    }

    proc.close();
    assert!(!proc.running());
    assert_eq!(
        proc.request("ping", json!({})),
        Err(RuntimeError::unavailable("agent_cli_closed"))
    );
    assert_eq!(
        proc.notify("note", None),
        Err(RuntimeError::unavailable("agent_cli_closed"))
    );
}

#[cfg(unix)]
#[test]
fn malformed_non_object_and_empty_frames_fail_transport_with_protocol_error() {
    // 1. Invalid JSON line
    let bad_json = spawn_sh(
        "IFS= read -r _; printf 'not-valid-json\\n'",
        None,
        None,
        ApprovalMode::Deny,
    );
    assert_eq!(
        bad_json.request("hello", json!({})),
        Err(RuntimeError::protocol("invalid runtime frame"))
    );

    // 2. Non-object JSON array
    let array_frame = spawn_sh(
        "IFS= read -r _; printf '[1,2,3]\\n'",
        None,
        None,
        ApprovalMode::Deny,
    );
    assert_eq!(
        array_frame.request("hello", json!({})),
        Err(RuntimeError::protocol("runtime frame is not an object"))
    );

    // 3. Response missing both `result` and `error`
    let empty_resp = spawn_sh(
        "IFS= read -r _; printf '{\"id\":1}\\n'; while IFS= read -r _; do :; done",
        None,
        None,
        ApprovalMode::Deny,
    );
    assert_eq!(
        empty_resp.request("hello", json!({})),
        Err(RuntimeError::protocol("runtime sent an empty response"))
    );

    // 4. Oversized line exceeding DEFAULT_MAX_LINE_BYTES
    let oversized = spawn_sh(
        "IFS= read -r _; dd if=/dev/zero bs=1024 count=1026 2>/dev/null | tr '\\0' 'a'; printf '\\n'",
        None,
        None,
        ApprovalMode::Deny,
    );
    assert_eq!(
        oversized.request("hello", json!({})),
        Err(RuntimeError::protocol("runtime frame exceeded its limit"))
    );
}

#[cfg(unix)]
#[test]
fn server_requests_handle_immediate_deferred_approval_modes_and_unsupported() {
    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"trigger"'*)
            req_id="$id"
            printf '{"id":101,"method":"srv/immediate","params":{}}\n'
            IFS= read -r r1
            printf '{"id":102,"method":"srv/approval","params":{"threadId":"thr-1"}}\n'
            IFS= read -r r2
            printf '{"id":103,"method":"srv/deferred_ok","params":{}}\n'
            IFS= read -r r3
            printf '{"id":104,"method":"srv/deferred_err","params":{}}\n'
            IFS= read -r r4
            printf '{"id":105,"method":"srv/unknown","params":{}}\n'
            IFS= read -r r5
            case "$r1" in *'"imm":1'*) ok1=true ;; *) ok1=false ;; esac
            case "$r2" in *'"choice":"allow_session"'*) ok2=true ;; *'"choice":"deny"'*) ok2=false ;; *'"choice":"allow"'*) ok2=true ;; *) ok2=false ;; esac
            case "$r3" in *'"def":42'*) ok3=true ;; *) ok3=false ;; esac
            case "$r4" in *'"code":-32601'*) ok4=true ;; *) ok4=false ;; esac
            case "$r5" in *'"code":-32601'*) ok5=true ;; *) ok5=false ;; esac
            printf '{"id":%s,"result":{"r1":%s,"r2":%s,"r3":%s,"r4":%s,"r5":%s}}\n' "$req_id" "$ok1" "$ok2" "$ok3" "$ok4" "$ok5"
            ;;
    esac
done
"#;
    let handler: Arc<ServerHandler> = Arc::new(|method, _params| match method {
        "srv/immediate" => Ok(ServerReply::Immediate(json!({"imm": 1}))),
        "srv/approval" => Ok(ServerReply::Approval(Box::new(
            ApprovalSpec::new(
                method,
                json!({"choice": "allow"}),
                json!({"choice": "allow_session"}),
                json!({"choice": "deny"}),
                json!({"choice": "cancel"}),
            )
            .with_summary(BTreeMap::from([("thread_id".to_string(), json!("thr-1"))])),
        ))),
        "srv/deferred_ok" => Ok(ServerReply::Deferred(Box::new(|| Ok(json!({"def": 42}))))),
        "srv/deferred_err" => Ok(ServerReply::Deferred(Box::new(|| {
            Err(RuntimeError::protocol("deferred fail"))
        }))),
        _ => Err(RuntimeError::protocol("unknown")),
    });

    // Deny mode auto-denies approval without waiting.
    let deny_proc = spawn_sh(script, None, Some(Arc::clone(&handler)), ApprovalMode::Deny);
    let deny_res = deny_proc.request("trigger", json!({})).unwrap();
    assert_eq!(
        deny_res,
        json!({"r1": true, "r2": false, "r3": true, "r4": true, "r5": true})
    );

    // Allow mode auto-allows approval.
    let allow_proc = spawn_sh(
        script,
        None,
        Some(Arc::clone(&handler)),
        ApprovalMode::Allow,
    );
    let allow_res = allow_proc.request("trigger", json!({})).unwrap();
    assert_eq!(
        allow_res,
        json!({"r1": true, "r2": true, "r3": true, "r4": true, "r5": true})
    );

    // Forward mode routes approval to thread subscriber and waits for CancelHandle::resolve_approval.
    let fwd_proc = Arc::new(spawn_sh(script, None, Some(handler), ApprovalMode::Forward));
    let sub = fwd_proc.subscribe_thread("thr-1");
    let cancel_handle = fwd_proc.cancel_handle();
    let resolver = std::thread::spawn(move || match sub.recv().unwrap() {
        Incoming::Approval(ev) => {
            assert_eq!(ev.method, "srv/approval");
            assert_eq!(ev.summary.get("thread_id"), Some(&json!("thr-1")));
            assert!(
                cancel_handle.resolve_approval(ev.approval_id, ApprovalDecision::AllowForSession)
            );
        }
        other => panic!("expected forwarded approval event, got {other:?}"),
    });
    let fwd_res = fwd_proc.request("trigger", json!({})).unwrap();
    resolver.join().unwrap();
    assert_eq!(
        fwd_res,
        json!({"r1": true, "r2": true, "r3": true, "r4": true, "r5": true})
    );
}

#[cfg(unix)]
#[test]
fn thread_subscription_isolates_cancellation_and_rejects_second_streaming_request() {
    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"stream_start"'*)
            printf '{"method":"ev","params":{"step":1}}\n'
            printf '{"id":%s,"result":{"done":true}}\n' "$id"
            ;;
        *'"method":"hold"'*)
            printf '{"method":"ready","params":{}}\n'
            ;;
    esac
done
"#;
    let proc = Arc::new(spawn_sh(script, None, None, ApprovalMode::Deny));
    let sub_a = proc.subscribe_thread("thr-a");
    let sub_b = proc.subscribe_thread("thr-b");

    // Cancelling thread A delivers Incoming::Cancelled only to A, not B.
    assert!(proc.cancel_thread("thr-a"));
    assert!(!proc.cancel_thread("thr-missing"));
    assert!(matches!(sub_a.recv().unwrap(), Incoming::Cancelled));
    drop(sub_a);

    // Broadcast notification (no threadId) reaches remaining subscriber B.
    proc.notify("hold", None).unwrap();
    match sub_b.recv().unwrap() {
        Incoming::Notification(v) => assert_eq!(v["method"], json!("ready")),
        other => panic!("expected broadcast notification for thr-b, got {other:?}"),
    }
    drop(sub_b);

    // Single streaming request receives notification + result cleanly.
    let mut seen = Vec::new();
    let res = proc
        .request_streaming("stream_start", json!({}), &mut |msg| {
            if let Incoming::Notification(v) = msg {
                seen.push(v);
            }
        })
        .unwrap();
    assert_eq!(res, json!({"done": true}));
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["params"]["step"], json!(1));

    // Concurrent second streaming request while first is active is refused.
    let p_bg = Arc::clone(&proc);
    let (entered_tx, entered_rx) = mpsc::channel();
    let bg = std::thread::spawn(move || {
        p_bg.request_streaming("hold", json!({}), &mut |_| {
            let _ = entered_tx.send(());
        })
    });
    entered_rx.recv().unwrap();
    let second_err = proc
        .request_streaming("stream_start", json!({}), &mut |_| {})
        .unwrap_err();
    assert_eq!(
        second_err,
        RuntimeError::protocol("another streaming request is active")
    );
    proc.request_cancel();
    assert_eq!(bg.join().unwrap(), Err(RuntimeError::Cancelled));
}

#[cfg(unix)]
#[test]
fn streaming_guard_clears_slot_if_callback_panics() {
    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"panic_stream"'*)
            printf '{"method":"boom","params":{}}\n'
            printf '{"id":%s,"result":{"first":true}}\n' "$id"
            ;;
        *'"method":"ok_stream"'*)
            printf '{"id":%s,"result":{"recovered":true}}\n' "$id"
            ;;
    esac
done
"#;
    let proc = spawn_sh(script, None, None, ApprovalMode::Deny);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = proc.request_streaming("panic_stream", json!({}), &mut |_| {
            panic!("simulated callback panic");
        });
    }));
    assert!(panicked.is_err());

    // RAII StreamingGuard must have cleared self.streaming so a subsequent streaming call succeeds.
    let res = proc
        .request_streaming("ok_stream", json!({}), &mut |_| {})
        .unwrap();
    assert_eq!(res, json!({"recovered": true}));
}

#[cfg(unix)]
#[test]
fn concurrent_shutdown_with_request_and_subscribe_never_hangs() {
    for round in 0..8 {
        let proc = Arc::new(spawn_sh(
            "while IFS= read -r _; do :; done",
            None,
            None,
            ApprovalMode::Deny,
        ));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let (done_tx, done_rx) = mpsc::channel();

        // Thread 1: request() racing with shutdown().
        let p1 = Arc::clone(&proc);
        let b1 = Arc::clone(&barrier);
        let tx1 = done_tx.clone();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            let res = p1.request("never_replies", json!({"round": round}));
            let _ = tx1.send(("request", res.is_err()));
        });

        // Thread 2: subscribe_thread() + recv() racing with shutdown().
        let p2 = Arc::clone(&proc);
        let b2 = Arc::clone(&barrier);
        let tx2 = done_tx.clone();
        let t2 = std::thread::spawn(move || {
            b2.wait();
            let sub = p2.subscribe_thread("thr-race");
            let unblocked = matches!(sub.recv(), Err(_) | Ok(Incoming::Closed));
            let _ = tx2.send(("subscribe", unblocked));
        });

        // Thread 3: shutdown() racing against both.
        let p3 = Arc::clone(&proc);
        let b3 = Arc::clone(&barrier);
        let t3 = std::thread::spawn(move || {
            b3.wait();
            p3.shutdown();
        });

        barrier.wait();
        for _ in 0..2 {
            let (label, ok) = done_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("request/subscribe racing with shutdown must never hang");
            assert!(ok, "{label} did not return closed error on shutdown");
        }
        t1.join().unwrap();
        t2.join().unwrap();
        t3.join().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn resolve_cli_executable_recovers_from_stale_fnm_multishell_path_and_updates_child_path() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let fnm_bin = home.join(".local/share/fnm/aliases/default/bin");
    std::fs::create_dir_all(&fnm_bin).unwrap();
    let codex = fnm_bin.join("codex");
    std::fs::write(&codex, b"#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dead_multishell = dir.path().join("fnm_multishells/dead_12345/bin");
    let mut env = BTreeMap::from([
        ("HOME".into(), home.to_string_lossy().into_owned()),
        (
            "PATH".into(),
            format!("{}:/usr/bin:/bin", dead_multishell.display()),
        ),
    ]);

    // Strict explicit missing path never silently falls back.
    let missing_explicit = dir.path().join("nope/codex");
    assert_eq!(
        resolve_cli_executable(missing_explicit.to_str().unwrap(), "codex", &env),
        None
    );

    // Empty explicit path recovers from stable fnm default alias when PATH entry is dead.
    let resolved = resolve_cli_executable("", "codex", &env).expect("resolved via fnm");
    assert_eq!(resolved, codex);

    ensure_executable_dir_in_path(&resolved, &mut env);
    let first_dir = std::env::split_paths(env.get("PATH").unwrap())
        .next()
        .unwrap();
    assert_eq!(first_dir, fnm_bin);
    // Idempotent on second call.
    let before = env.get("PATH").cloned().unwrap();
    ensure_executable_dir_in_path(&resolved, &mut env);
    assert_eq!(env.get("PATH").unwrap(), &before);

    // Non-executable stray file is skipped.
    let non_exec = home.join(".local/bin/codex");
    std::fs::create_dir_all(non_exec.parent().unwrap()).unwrap();
    std::fs::write(&non_exec, b"not executable").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(resolve_cli_executable("", "codex", &env), Some(codex));
}

#[cfg(unix)]
#[test]
fn child_group_guard_terminates_group_and_reaps_leader_on_drop() {
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let grandchild_file = dir.path().join("grandchild.pid");
    let script = format!(
        "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && exec sleep 60",
        grandchild_file.display()
    );
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let guard = ChildGroupGuard::new(command.spawn().expect("spawn test child"));
    let leader_pid = guard.id().expect("leader pid") as libc::pid_t;

    let wait_for_file = Instant::now() + Duration::from_secs(2);
    let grandchild_pid: libc::pid_t = loop {
        if let Ok(raw) = std::fs::read_to_string(&grandchild_file) {
            if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                break pid;
            }
        }
        assert!(
            Instant::now() < wait_for_file,
            "timed out waiting for grandchild pid"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    drop(guard);

    let mut status: libc::c_int = 0;
    // SAFETY: waitpid with WNOHANG checks whether the leader was already reaped.
    let waited = unsafe { libc::waitpid(leader_pid, &mut status, libc::WNOHANG) };
    assert_eq!(waited, -1, "leader must be reaped (no zombie)");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );

    let wait_dead = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_dead {
        // SAFETY: signal 0 only probes existence.
        let alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: signal 0 only probes existence.
    assert_ne!(
        unsafe { libc::kill(grandchild_pid, 0) },
        0,
        "grandchild must be terminated when ChildGroupGuard drops"
    );
}

#[cfg(unix)]
#[test]
fn child_group_guard_into_inner_disarms_drop() {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "exec sleep 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let guard = ChildGroupGuard::new(command.spawn().expect("spawn test child"));
    let mut child = guard.into_inner().expect("disarmed child");
    assert!(
        matches!(child.try_wait(), Ok(None)),
        "disarmed child must remain running"
    );
    terminate_group(&mut child);
    assert!(matches!(child.try_wait(), Ok(Some(_))));
}

#[test]
fn read_bounded_line_allows_exact_max_bytes_and_rejects_max_plus_one() {
    let mut exact_lf = BufReader::new(&b"abcd\nnext\n"[..]);
    assert_eq!(
        read_bounded_line(&mut exact_lf, 4, "err").unwrap(),
        Some(b"abcd".to_vec())
    );
    assert_eq!(
        read_bounded_line(&mut exact_lf, 4, "err").unwrap(),
        Some(b"next".to_vec())
    );
    assert_eq!(read_bounded_line(&mut exact_lf, 4, "err").unwrap(), None);

    let mut exact_eof = BufReader::new(&b"abcd"[..]);
    assert_eq!(
        read_bounded_line(&mut exact_eof, 4, "err").unwrap(),
        Some(b"abcd".to_vec())
    );

    let mut too_long_lf = BufReader::new(&b"abcde\n"[..]);
    assert_eq!(
        read_bounded_line(&mut too_long_lf, 4, "err"),
        Err(RuntimeError::protocol("runtime frame exceeded its limit"))
    );

    let mut too_long_eof = BufReader::new(&b"abcde"[..]);
    assert_eq!(
        read_bounded_line(&mut too_long_eof, 4, "err"),
        Err(RuntimeError::protocol("runtime frame exceeded its limit"))
    );
}

#[cfg(unix)]
#[test]
fn keepalive_blank_lines_are_ignored_and_null_id_error_frames_fail_pending_requests() {
    // Blank/whitespace keepalive lines must not tear down the transport.
    let keepalive = spawn_sh(
        r#"
IFS= read -r _
printf '\n'
printf '   \t  \n'
printf '{"id":1,"result":{"alive":true}}\n'
while IFS= read -r _; do :; done
"#,
        None,
        None,
        ApprovalMode::Deny,
    );
    assert_eq!(
        keepalive.request("ping", json!({})),
        Ok(json!({"alive": true}))
    );

    // JSON-RPC error frame with `"id": null` must fail waiting requests rather than hang.
    let null_id_err = spawn_sh(
        r#"
IFS= read -r _
printf '{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}\n'
while IFS= read -r _; do :; done
"#,
        Some("2.0"),
        None,
        ApprovalMode::Deny,
    );
    let err = null_id_err
        .request("ping", json!({}))
        .expect_err("null-id error frame must unblock request");
    assert_eq!(err, RuntimeError::Rpc { code: -32700 });
}
