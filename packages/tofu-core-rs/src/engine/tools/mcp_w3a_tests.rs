use super::*;

#[test]
fn w30_read_saved_server_rows_rejects_oversized_file() {
    let dir = tempfile::tempdir().unwrap();
    let servers_dir = dir.path().join("mcp_servers");
    std::fs::create_dir_all(&servers_dir).unwrap();
    let launch = NativeNetworkLaunch {
        owner: 7,
        config_dir: dir.path().to_path_buf(),
        storage_config: None,
    };
    assert_eq!(
        read_saved_server_rows(&launch),
        Some(serde_json::Map::new())
    );

    let path = servers_dir.join("7.json");
    std::fs::write(&path, r#"{"demo":{"enabled":true}}"#).unwrap();
    let rows = read_saved_server_rows(&launch).expect("valid JSON rows should load");
    assert!(rows.contains_key("demo"));

    // Valid JSON padded past MAX_FRAME_BODY_BYTES must be rejected.
    let max_bytes = MAX_FRAME_BODY_BYTES;
    let mut oversized = vec![b' '; max_bytes + 1];
    oversized[0] = b'{';
    oversized[max_bytes] = b'}';
    std::fs::write(&path, &oversized).unwrap();
    assert!(
        read_saved_server_rows(&launch).is_none(),
        "saved server rows exceeding MAX_FRAME_BODY_BYTES must be rejected"
    );
}

#[cfg(unix)]
#[test]
fn close_bounds_reader_join_and_kills_pgid_when_child_ignores_eof() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let child_script = dir.path().join("hang_on_eof.sh");
    // Child spawns a background sleeper holding stdout open and ignores stdin EOF.
    std::fs::write(
        &child_script,
        format!(
            "#!/bin/sh\nsleep 60 </dev/null & echo $! > '{}'\nIFS= read -r _req\nprintf '{{\"id\":1,\"result\":{{\"ok\":true}}}}\\n'\nexec sleep 60\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&child_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let client = McpHostClient::new(child_script);
    let res = client.request("ping", json!({}), None).unwrap();
    assert_eq!(res["ok"], json!(true));

    let started = Instant::now();
    client.close();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "McpHostClient::close hung for {elapsed:?} on child ignoring EOF"
    );

    if let Ok(raw) = std::fs::read_to_string(&pid_file) {
        if let Ok(gc_pid) = raw.trim().parse::<libc::pid_t>() {
            let wait_dead = Instant::now() + Duration::from_secs(2);
            while Instant::now() < wait_dead {
                // SAFETY: signal 0 probes process existence only.
                if unsafe { libc::kill(gc_pid, 0) != 0 } {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            // SAFETY: signal 0 probes process existence only.
            let alive = unsafe { libc::kill(gc_pid, 0) == 0 };
            if alive {
                // SAFETY: cleanup fallback for test-spawned grandchild PID.
                unsafe {
                    libc::kill(gc_pid, libc::SIGKILL);
                }
            }
            assert!(
                !alive,
                "grandchild pid {gc_pid} survived McpHostClient::close()"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn ensure_started_reaps_crashed_process_before_respawning() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("spawns");
    let script = dir.path().join("crash_once.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho x >> '{}'\nIFS= read -r req || exit 0\nid=$(printf '%s' \"$req\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\nprintf '{{\"id\":%s,\"result\":{{\"pid\":%s}}}}\\n' \"$id\" \"$$\"\n",
            count_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let client = McpHostClient::new(script);
    let r1 = client.request("ping", json!({}), None).unwrap();
    let pid1 = r1["pid"].as_u64().expect("first child pid") as libc::pid_t;

    // Wait for the first short-lived script to close stdout and mark LiveProcess closed.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let is_closed = client
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|p| p.closed.load(Ordering::SeqCst));
        if is_closed || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Second request must reap the crashed first child before spawning a fresh one.
    let r2 = client.request("ping", json!({}), None).unwrap();
    let pid2 = r2["pid"].as_u64().expect("second child pid") as libc::pid_t;
    assert_ne!(pid1, pid2);
    // SAFETY: signal 0 probes whether pid1 is still an unreaped zombie/process.
    let pid1_still_present = unsafe { libc::kill(pid1, 0) == 0 };
    assert!(
        !pid1_still_present,
        "ensure_started must reap replaced crashed process pid={pid1}"
    );
    assert_eq!(
        std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count(),
        2
    );
    client.close();
}

#[test]
fn elicitation_registry_correlates_concurrent_turns_and_fails_closed_on_ambiguity() {
    let client = McpHostClient::new(PathBuf::from("/nonexistent-mcp-host"));

    // 1. Explicit scope and request-ID correlation never cross-talk across concurrent turns.
    let _g_scope_a = client.bind_elicitation_handler_for_scope(
        "turn-A",
        Arc::new(|_| json!({"action": "accept", "content": {"owner": "A"}})),
    );
    let _g_scope_b = client.bind_elicitation_handler_for_scope(
        "turn-B",
        Arc::new(|_| json!({"action": "accept", "content": {"owner": "B"}})),
    );
    let _g_req_42 = client.bind_elicitation_handler_for_request(
        42,
        Arc::new(|_| json!({"action": "accept", "content": {"req": 42}})),
    );

    {
        let reg = client
            .elicitation_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let h_a = reg
            .resolve(&json!({"turnId": "turn-A", "server": "ops"}))
            .expect("turn-A handler");
        assert_eq!(h_a(json!({}))["content"]["owner"], "A");

        let h_b = reg
            .resolve(&json!({"turnId": "turn-B", "server": "ops"}))
            .expect("turn-B handler");
        assert_eq!(h_b(json!({}))["content"]["owner"], "B");

        let h_req = reg
            .resolve(&json!({"requestId": 42, "server": "ops"}))
            .expect("request 42 handler");
        assert_eq!(h_req(json!({}))["content"]["req"], 42);

        // Unknown requestId fails closed instead of routing to another turn.
        assert!(reg
            .resolve(&json!({"requestId": 999, "server": "ops"}))
            .is_none());
    }

    // 2. Two concurrent `bind_elicitation_handler` turns do NOT overwrite each other:
    //    - distinct servers route cleanly to their owning turn
    //    - same server with explicit requestId routes cleanly to its owning turn
    //    - same server without disambiguating requestId/scopeKey fails closed (None)
    let client2 = McpHostClient::new(PathBuf::from("/nonexistent-mcp-host"));
    let g1 = client2.bind_elicitation_handler(Arc::new(|_| json!({"turn": 1})));
    let g2 = client2.bind_elicitation_handler(Arc::new(|_| json!({"turn": 2})));
    let id1 = g1.id;
    let id2 = g2.id;
    {
        let mut reg = client2
            .elicitation_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.active_requests.insert(101, id1);
        reg.active_requests.insert(102, id2);
        reg.active_by_server
            .entry("ops".into())
            .or_default()
            .push((101, id1));
        reg.active_by_server
            .entry("billing".into())
            .or_default()
            .push((102, id2));

        assert_eq!(
            reg.resolve(&json!({"server": "ops"})).unwrap()(json!({}))["turn"],
            1
        );
        assert_eq!(
            reg.resolve(&json!({"server": "billing"})).unwrap()(json!({}))["turn"],
            2
        );
        assert_eq!(
            reg.resolve(&json!({"server": "ops", "requestId": 101}))
                .unwrap()(json!({}))["turn"],
            1
        );

        // Now both turns call the SAME server `ops`:
        reg.active_by_server
            .entry("ops".into())
            .or_default()
            .push((102, id2));
        // Without requestId -> ambiguous -> fail closed!
        assert!(reg.resolve(&json!({"server": "ops"})).is_none());
        // With requestId -> unambiguous -> routes to exact turn!
        assert_eq!(
            reg.resolve(&json!({"server": "ops", "requestId": 102}))
                .unwrap()(json!({}))["turn"],
            2
        );
    }

    // Dropping turn 2's guard must NOT unbind turn 1!
    drop(g2);
    {
        let reg = client2
            .elicitation_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            reg.resolve(&json!({"server": "ops"})).unwrap()(json!({}))["turn"],
            1
        );
    }
    drop(g1);
    {
        let reg = client2
            .elicitation_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(reg.resolve(&json!({"server": "ops"})).is_none());
    }
}

#[cfg(unix)]
#[test]
fn on_cancel_does_not_block_when_stdin_mutex_is_held() {
    let mut child = Command::new("/bin/sleep")
        .arg("60")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let stdin = child.stdin.take().expect("stdin");
    let _stdout = child.stdout.take().expect("stdout");
    let stdin = Arc::new(Mutex::new(Some(stdin)));
    let closed = Arc::new(AtomicBool::new(false));
    let cancel_queue = new_cancel_queue();
    let cancel_writer = spawn_cancel_writer(
        Arc::clone(&stdin),
        Arc::clone(&cancel_queue),
        Arc::clone(&closed),
    );
    let proc = Arc::new(LiveProcess {
        stdin,
        child: Mutex::new(Some(child)),
        reader: Mutex::new(None),
        cancel_queue,
        cancel_writer: Mutex::new(Some(cancel_writer)),
        pending: Arc::new(Mutex::new(HashMap::new())),
        closed,
    });
    let client = Arc::new(McpHostClient::new(PathBuf::from("/nonexistent-mcp-host")));
    let cancel = CancelToken::new();
    let cancel_req = cancel.clone();
    let client_req = Arc::clone(&client);
    let proc_req = Arc::clone(&proc);
    let (req_tx, req_rx) = std::sync::mpsc::channel();
    let req_thread = thread::spawn(move || {
        let res = client_req.request_on_process(
            &proc_req,
            "call_tool",
            json!({"name": "slow"}),
            Some(&cancel_req),
            None,
        );
        let _ = req_tx.send(res);
    });
    let start = Instant::now();
    while proc
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
        && start.elapsed() < Duration::from_secs(2)
    {
        thread::sleep(Duration::from_millis(5));
    }
    // Let `request_on_process` finish writing the initial line and register `on_cancel`.
    thread::sleep(Duration::from_millis(30));

    // Hold `proc.stdin` as if another thread were blocked in `write_all` on a full pipe.
    let stdin_guard = proc.stdin.lock().unwrap_or_else(|e| e.into_inner());
    let cancel_caller = cancel.clone();
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
    let cancel_thread = thread::spawn(move || {
        let accepted = cancel_caller.cancel("user_stop");
        let _ = cancel_tx.send(accepted);
    });
    let cancel_res = cancel_rx.recv_timeout(Duration::from_millis(400));
    let req_res = if cancel_res.is_ok() {
        req_rx.recv_timeout(Duration::from_millis(400)).ok()
    } else {
        None
    };
    drop(stdin_guard);
    proc.closed.store(true, Ordering::SeqCst);
    close_cancel_queue(&proc.cancel_queue);
    proc.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(writer) = proc
        .cancel_writer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = writer.join_until(Instant::now() + Duration::from_secs(1), "test", "writer");
    }
    if let Some(mut c) = proc.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let _ = cancel_thread.join();
    let _ = req_thread.join();
    assert_eq!(
        cancel_res.ok(),
        Some(true),
        "CancelToken::cancel blocked while MCP host stdin mutex was held"
    );
    let err = req_res
        .expect("request_on_process did not unblock while stdin mutex was held")
        .expect_err("expected cancelled error");
    assert_eq!(err.kind, "cancelled");
    assert!(
        proc.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "cancelled request id must be removed from pending"
    );
}

#[cfg(unix)]
#[test]
fn on_cancel_does_not_block_on_full_pipe_and_delivers_when_writable() {
    use std::os::unix::net::UnixStream;

    // 1. Genuinely full blocking socketpair: enqueue must return immediately without blocking.
    let (mut writer_end, reader_end) = UnixStream::pair().expect("socketpair");
    writer_end.set_nonblocking(true).expect("nonblocking");
    let chunk = [b'x'; 8192];
    loop {
        match writer_end.write(&chunk) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("unexpected fill error: {err}"),
        }
    }
    writer_end.set_nonblocking(false).expect("blocking");
    let full_stdin = Arc::new(Mutex::new(Some(writer_end)));
    let closed = Arc::new(AtomicBool::new(false));
    let queue = new_cancel_queue();
    let writer_task = spawn_cancel_writer(
        Arc::clone(&full_stdin),
        Arc::clone(&queue),
        Arc::clone(&closed),
    );
    let start = Instant::now();
    enqueue_cancel_message(
        &queue,
        json!({"id": 2, "method": "cancel", "params": {"id": "1"}}),
    );
    enqueue_cancel_message(
        &queue,
        json!({"id": 3, "method": "cancel", "params": {"id": "2"}}),
    );
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "enqueue_cancel_message blocked on full pipe: {:?}",
        start.elapsed()
    );
    closed.store(true, Ordering::SeqCst);
    close_cancel_queue(&queue);
    drop(reader_end);
    let _ = writer_task.join_until(Instant::now() + Duration::from_secs(1), "test", "writer");

    // 2. Writable host stdin: exact cancel JSON line is delivered promptly.
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cat");
    let child_stdin = Arc::new(Mutex::new(child.stdin.take()));
    let child_stdout = child.stdout.take().expect("stdout");
    let closed2 = Arc::new(AtomicBool::new(false));
    let queue2 = new_cancel_queue();
    let writer_task2 = spawn_cancel_writer(
        Arc::clone(&child_stdin),
        Arc::clone(&queue2),
        Arc::clone(&closed2),
    );
    let proc2 = Arc::new(LiveProcess {
        stdin: child_stdin,
        child: Mutex::new(Some(child)),
        reader: Mutex::new(None),
        cancel_queue: Arc::clone(&queue2),
        cancel_writer: Mutex::new(Some(writer_task2)),
        pending: Arc::new(Mutex::new(HashMap::new())),
        closed: Arc::clone(&closed2),
    });
    let client = Arc::new(McpHostClient::new(PathBuf::from("/nonexistent-mcp-host")));
    let cancel = CancelToken::new();
    let cancel_req = cancel.clone();
    let client_req = Arc::clone(&client);
    let proc_req = Arc::clone(&proc2);
    let req_thread = thread::spawn(move || {
        client_req.request_on_process(&proc_req, "call_tool", json!({}), Some(&cancel_req), None)
    });
    let mut out_reader = BufReader::new(child_stdout);
    let mut first_line = String::new();
    out_reader.read_line(&mut first_line).expect("read req");
    let req_json: Value = serde_json::from_str(&first_line).expect("parse req");
    let req_id = req_json["id"].as_u64().expect("req id");
    thread::sleep(Duration::from_millis(20));
    cancel.cancel("user_stop");
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    let line_reader = thread::spawn(move || {
        let mut cancel_line = String::new();
        let res = out_reader.read_line(&mut cancel_line).map(|_| cancel_line);
        let _ = line_tx.send(res);
    });
    let cancel_line = line_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("cancel line not delivered promptly")
        .expect("read cancel line");
    let cancel_json: Value = serde_json::from_str(&cancel_line).expect("parse cancel");
    assert_eq!(cancel_json["method"], "cancel");
    assert_eq!(cancel_json["params"]["id"], req_id.to_string());
    let _ = req_thread.join();
    closed2.store(true, Ordering::SeqCst);
    close_cancel_queue(&queue2);
    proc2.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
    let _ = line_reader.join();
    if let Some(mut c) = proc2.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let writer = proc2
        .cancel_writer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(w) = writer {
        let _ = w.join_until(Instant::now() + Duration::from_secs(1), "test", "writer2");
    }
}

#[cfg(unix)]
#[test]
fn close_does_not_hang_when_stdin_mutex_is_held() {
    let mut child = Command::new("/bin/sleep")
        .arg("60")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let closed = Arc::new(AtomicBool::new(false));
    let queue = new_cancel_queue();
    let writer = spawn_cancel_writer(Arc::clone(&stdin), Arc::clone(&queue), Arc::clone(&closed));
    let proc = Arc::new(LiveProcess {
        stdin: Arc::clone(&stdin),
        child: Mutex::new(Some(child)),
        reader: Mutex::new(None),
        cancel_queue: queue,
        cancel_writer: Mutex::new(Some(writer)),
        pending: Arc::new(Mutex::new(HashMap::new())),
        closed,
    });
    let client = Arc::new(McpHostClient::new(PathBuf::from("/nonexistent-mcp-host")));
    *client.process.lock().unwrap_or_else(|e| e.into_inner()) = Some(proc);
    let held = stdin.lock().unwrap_or_else(|e| e.into_inner());
    let client_close = Arc::clone(&client);
    let (tx, rx) = std::sync::mpsc::channel();
    let t = thread::spawn(move || {
        client_close.close();
        let _ = tx.send(());
    });
    let closed_ok = rx.recv_timeout(Duration::from_millis(1200));
    drop(held);
    let _ = t.join();
    assert!(
        closed_ok.is_ok(),
        "McpHostClient::close hung while stdin mutex was held"
    );
}
