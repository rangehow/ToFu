use super::*;
use std::io::Read;
use std::net::TcpListener;
use std::sync::mpsc;

/// In-memory line channel implementing `BufRead` / `Write` for deterministic
/// bidirectional JSON-RPC 2.0 ACP lifecycle tests (zero external processes).
struct ChannelReader {
    rx: mpsc::Receiver<String>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let avail = self.fill_buf()?;
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for ChannelReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if let Ok(line) = self.rx.recv() {
                self.buf.extend_from_slice(line.as_bytes());
            }
        }
        Ok(&self.buf[self.pos..])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.buf.len());
    }
}

struct ChannelWriter {
    tx: mpsc::Sender<String>,
    acc: Vec<u8>,
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.acc.extend_from_slice(buf);
        while let Some(pos) = self.acc.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.acc.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            let _ = self.tx.send(line);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn spawn_mock_openai(responses: Vec<String>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for sse in responses {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end;
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    head_end = raw.len();
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    head_end = pos + 4;
                    break;
                }
            }
            let head = String::from_utf8_lossy(&raw[..head_end]);
            let cl = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < head_end + cl {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/v1"), handle)
}

fn sse_tool_call(id: &str, name: &str, args: &Value) -> String {
    let c1 = json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args.to_string(),
                    }
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn sse_final_text(text: &str) -> String {
    let c1 = json!({
        "id": "chatcmpl-final",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-final",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

#[test]
fn acp_full_jsonrpc_lifecycle_approvals_diffs_cancel_and_session_load() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let sessions_dir = tmp.path().join("sessions");
    let cp_dir = tmp.path().join("checkpoints");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::write(ws.join("hello.txt"), "before\n").unwrap();

    let (base_url, mock_srv) = spawn_mock_openai(vec![
        // Turn 1: write_file (triggers approval + ACP diff!) -> final text
        sse_tool_call(
            "tc_write_1",
            "write_file",
            &json!({"path": "hello.txt", "content": "after\n"}),
        ),
        sse_final_text("Updated hello.txt cleanly."),
        // Turn 2: write_file that will be cancelled while waiting on permission!
        sse_tool_call(
            "tc_cancel_2",
            "write_file",
            &json!({"path": "never.txt", "content": "nope\n"}),
        ),
    ]);

    let cfg = AcpServerConfig {
        default_cwd: ws.clone(),
        model: "test-model".to_owned(),
        provider_url: base_url,
        api_key_env: None,
        protocol_override: Some("openai".to_owned()),
        profile: ToolProfile::MinimalCoding,
        reasoning_effort: None,
        require_approval: true,
        sessions_dir: sessions_dir.clone(),
        checkpoint_store_root: Some(cp_dir),
        mcp_config_paths: Vec::new(),
        hooks_config_path: None,
        disable_auto_hooks: true,
    };

    let (c2s_tx, c2s_rx) = mpsc::channel::<String>();
    let (s2c_tx, s2c_rx) = mpsc::channel::<String>();
    let cfg_clone = cfg.clone();
    let server_thread = thread::spawn(move || {
        serve_acp_stdio(
            cfg_clone,
            ChannelReader {
                rx: c2s_rx,
                buf: Vec::new(),
                pos: 0,
            },
            ChannelWriter {
                tx: s2c_tx,
                acc: Vec::new(),
            },
        )
    });

    let send = |tx: &mpsc::Sender<String>, val: Value| {
        tx.send(format!("{val}\n")).unwrap();
    };
    let recv = |rx: &mpsc::Receiver<String>| -> Value {
        let line = rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("expected ACP frame from server");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC frame")
    };

    // 1. initialize
    send(
        &c2s_tx,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
    );
    let init_resp = recv(&s2c_rx);
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "tofu");
    assert_eq!(
        init_resp["result"]["agentCapabilities"]["loadSession"],
        true
    );

    // 2. session/new
    send(
        &c2s_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": ws.to_string_lossy(), "mcpServers": [] }
        }),
    );
    let new_resp = recv(&s2c_rx);
    assert_eq!(new_resp["id"], 2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    assert!(!session_id.is_empty());

    // 3. session/prompt -> expects `session/request_permission`, tool_call, tool_call_update(diff), agent_message_chunk, done!
    send(
        &c2s_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "Update hello.txt" }]
            }
        }),
    );

    let mut saw_permission = false;
    let mut saw_diff = false;
    let mut saw_message_chunk = false;
    let prompt_resp = loop {
        let frame = recv(&s2c_rx);
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            saw_permission = true;
            let perm_id = frame["id"].clone();
            send(
                &c2s_tx,
                json!({
                    "jsonrpc": "2.0",
                    "id": perm_id,
                    "result": {
                        "outcome": { "outcome": "selected", "optionId": "allow_once" }
                    }
                }),
            );
            continue;
        }
        if frame.get("method").and_then(Value::as_str) == Some("session/update") {
            let upd = &frame["params"]["update"];
            if upd["sessionUpdate"] == "tool_call_update" {
                if let Some(items) = upd["content"].as_array() {
                    if items.iter().any(|c| {
                        c["type"] == "diff"
                            && c["path"] == "hello.txt"
                            && c["oldText"] == "before\n"
                            && c["newText"] == "after\n"
                    }) {
                        saw_diff = true;
                    }
                }
            }
            if upd["sessionUpdate"] == "agent_message_chunk"
                && upd["content"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Updated hello.txt"))
            {
                saw_message_chunk = true;
            }
            continue;
        }
        if frame.get("id") == Some(&json!(3)) {
            break frame;
        }
    };

    assert!(
        saw_permission,
        "must request IDE permission before write_file"
    );
    assert!(saw_diff, "must emit ACP diff content block on file edit");
    assert!(saw_message_chunk, "must stream agent_message_chunk deltas");
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert!(
        prompt_resp["result"]["_meta"]["workspaceCheckpointId"]
            .as_str()
            .is_some(),
        "mutating ACP turn must capture shadow-git workspace checkpoint"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
        "after\n"
    );

    // 4. session/cancel while blocked in `session/request_permission`!
    send(
        &c2s_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "Write never.txt" }]
            }
        }),
    );
    let cancel_resp = loop {
        let frame = recv(&s2c_rx);
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            // Cancel instead of approving!
            send(
                &c2s_tx,
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": session_id }
                }),
            );
            continue;
        }
        if frame.get("id") == Some(&json!(4)) {
            break frame;
        }
    };
    assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");
    assert!(!ws.join("never.txt").exists());

    // Shut down first server cleanly via stdin EOF.
    drop(c2s_tx);
    assert_eq!(server_thread.join().unwrap(), 0);
    mock_srv.join().unwrap();

    // 5. Cold-start a brand-new ACP server instance and verify `session/load`
    //    hydrates the persisted JSONL session and replays prior history chunks!
    let (c2s_tx2, c2s_rx2) = mpsc::channel::<String>();
    let (s2c_tx2, s2c_rx2) = mpsc::channel::<String>();
    let server_thread2 = thread::spawn(move || {
        serve_acp_stdio(
            cfg,
            ChannelReader {
                rx: c2s_rx2,
                buf: Vec::new(),
                pos: 0,
            },
            ChannelWriter {
                tx: s2c_tx2,
                acc: Vec::new(),
            },
        )
    });
    send(
        &c2s_tx2,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/load",
            "params": { "sessionId": session_id, "cwd": ws.to_string_lossy() }
        }),
    );
    let mut replayed_user = false;
    let mut replayed_assistant = false;
    let load_resp = loop {
        let frame = recv(&s2c_rx2);
        if frame.get("method").and_then(Value::as_str) == Some("session/update") {
            let upd = &frame["params"]["update"];
            if upd["sessionUpdate"] == "user_message_chunk"
                && upd["content"]["text"] == "Update hello.txt"
            {
                replayed_user = true;
            }
            if upd["sessionUpdate"] == "agent_message_chunk"
                && upd["content"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Updated hello.txt"))
            {
                replayed_assistant = true;
            }
            continue;
        }
        if frame.get("id") == Some(&json!(10)) {
            break frame;
        }
    };
    assert_eq!(load_resp["result"]["sessionId"], session_id);
    assert!(replayed_user && replayed_assistant);

    drop(c2s_tx2);
    assert_eq!(server_thread2.join().unwrap(), 0);
}

#[test]
fn w28_serve_acp_stdio_rejects_oversize_json_rpc_line() {
    use std::sync::atomic::AtomicUsize;

    struct RepeatCountingReader {
        fill_len: usize,
        suffix: &'static [u8],
        pos: usize,
        consumed: Arc<AtomicUsize>,
        chunk: [u8; 8192],
    }

    impl Read for RepeatCountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for RepeatCountingReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.pos < self.fill_len {
                let rem = (self.fill_len - self.pos).min(self.chunk.len());
                Ok(&self.chunk[..rem])
            } else {
                let soff = self.pos - self.fill_len;
                Ok(self.suffix.get(soff..).unwrap_or(&[]))
            }
        }

        fn consume(&mut self, amt: usize) {
            self.pos = self.pos.saturating_add(amt);
            self.consumed.fetch_add(amt, Ordering::Relaxed);
        }
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg = AcpServerConfig {
        default_cwd: dir.path().to_path_buf(),
        model: "test-model".to_owned(),
        provider_url: "http://127.0.0.1:1".to_owned(),
        api_key_env: None,
        protocol_override: Some("openai".to_owned()),
        profile: ToolProfile::MinimalCoding,
        reasoning_effort: None,
        require_approval: true,
        sessions_dir: dir.path().join("sessions"),
        checkpoint_store_root: Some(dir.path().join("cp")),
        mcp_config_paths: Vec::new(),
        hooks_config_path: None,
        disable_auto_hooks: true,
    };
    let consumed = Arc::new(AtomicUsize::new(0));
    let reader = RepeatCountingReader {
        fill_len: MAX_FRAME_BODY_BYTES + 4096,
        suffix: b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
        pos: 0,
        consumed: Arc::clone(&consumed),
        chunk: [b'x'; 8192],
    };
    let output = Arc::new(Mutex::new(Vec::new()));
    let code = serve_acp_stdio(cfg, reader, SharedWriter(Arc::clone(&output)));
    assert_eq!(code, 0);
    let read_bytes = consumed.load(Ordering::Relaxed);
    assert!(
        read_bytes <= MAX_FRAME_BODY_BYTES + 1,
        "consumed {read_bytes} bytes past MAX_FRAME_BODY_BYTES"
    );
    let written = output.lock().unwrap_or_else(|e| e.into_inner());
    assert!(
        written.is_empty(),
        "expected no JSON-RPC reply after oversized frame, got {}",
        String::from_utf8_lossy(&written)
    );
}

#[test]
fn acp_session_file_for_id_confines_paths_strictly_inside_sessions_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();

    // Valid bare session ID resolves strictly inside sessions_dir.
    let ok = session_file_for_id(&sessions_dir, "sess_abc-123").expect("valid id");
    assert_eq!(
        ok.parent().unwrap(),
        std::fs::canonicalize(&sessions_dir).unwrap()
    );
    assert_eq!(ok.file_name().unwrap(), "sess_abc-123.jsonl");

    // Path traversal, separators, .jsonl extensions, and absolute paths are rejected.
    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../outside",
        "sub/sess",
        "sub\\sess",
        "/etc/passwd",
        "/tmp/evil.jsonl",
        "already.jsonl",
        "bad..id",
        "bad:id",
    ] {
        assert!(
            session_file_for_id(&sessions_dir, bad).is_err(),
            "expected session_file_for_id to reject {bad:?}"
        );
    }

    // Symlink inside sessions_dir pointing outside sessions_dir is also rejected.
    #[cfg(unix)]
    {
        let outside = tmp.path().join("secret.jsonl");
        std::fs::write(&outside, "{}\n").unwrap();
        std::os::unix::fs::symlink(&outside, sessions_dir.join("escaped.jsonl")).unwrap();
        assert!(
            session_file_for_id(&sessions_dir, "escaped").is_err(),
            "symlink escaping sessions_dir must be rejected"
        );
    }
}

#[test]
fn acp_plan_mode_blocks_all_workspace_mutating_tools_including_rewind_and_managed_write() {
    let disabled = plan_mode_disabled_tools();
    for expected in [
        "write_file",
        "edit_file",
        "workspace_rewind",
        "managed_file_write",
    ] {
        assert!(
            disabled.iter().any(|t| t == expected),
            "plan_mode_disabled_tools must include {expected}; got {disabled:?}"
        );
    }

    let (tx, _rx) = mpsc::channel::<String>();
    let transport = RpcTransport::new(ChannelWriter {
        tx,
        acc: Vec::new(),
    });
    let gate = AcpApprovalGate {
        session_id: "plan-sess".to_owned(),
        transport,
        require_approval: false,
        plan_mode: true,
        session_approved_tools: Arc::new(Mutex::new(HashSet::new())),
    };
    let cancel = CancelToken::new();
    for tool_name in ["workspace_rewind", "managed_file_write", "write_file"] {
        let call = ToolCall {
            id: format!("tc-{tool_name}"),
            name: tool_name.to_owned(),
            arguments: "{}".to_owned(),
        };
        assert!(
            gate.requires_approval(&call),
            "Plan Mode gate must intercept {tool_name}"
        );
        let decision = gate.await_approval("plan-test", &call, &cancel);
        assert!(
            matches!(decision, ApprovalDecision::Denied(_)),
            "Plan Mode gate must deny {tool_name}, got {decision:?}"
        );
    }
}

#[test]
fn acp_session_rpcs_do_not_deadlock_while_prompt_waits_for_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let sessions_dir = tmp.path().join("sessions");
    let cp_dir = tmp.path().join("checkpoints");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::write(ws.join("a.txt"), "old\n").unwrap();

    let (base_url, mock_srv) = spawn_mock_openai(vec![
        sse_tool_call(
            "tc_perm_wait",
            "write_file",
            &json!({"path": "a.txt", "content": "new\n"}),
        ),
        sse_final_text("done"),
    ]);

    let cfg = AcpServerConfig {
        default_cwd: ws.clone(),
        model: "test-model".to_owned(),
        provider_url: base_url,
        api_key_env: None,
        protocol_override: Some("openai".to_owned()),
        profile: ToolProfile::MinimalCoding,
        reasoning_effort: None,
        require_approval: true,
        sessions_dir,
        checkpoint_store_root: Some(cp_dir),
        mcp_config_paths: Vec::new(),
        hooks_config_path: None,
        disable_auto_hooks: true,
    };

    let (c2s_tx, c2s_rx) = mpsc::channel::<String>();
    let (s2c_tx, s2c_rx) = mpsc::channel::<String>();
    let server_thread = thread::spawn(move || {
        serve_acp_stdio(
            cfg,
            ChannelReader {
                rx: c2s_rx,
                buf: Vec::new(),
                pos: 0,
            },
            ChannelWriter {
                tx: s2c_tx,
                acc: Vec::new(),
            },
        )
    });

    let send = |tx: &mpsc::Sender<String>, val: Value| {
        tx.send(format!("{val}\n")).unwrap();
    };
    let recv = |rx: &mpsc::Receiver<String>| -> Value {
        let line = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("expected ACP frame from server (possible stdin deadlock!)");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC frame")
    };

    send(
        &c2s_tx,
        json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": ws.to_string_lossy()}}),
    );
    let new_resp = recv(&s2c_rx);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_owned();

    // Start prompt that will pause waiting on session/request_permission.
    send(
        &c2s_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "edit a.txt" }] }
        }),
    );

    let perm_id = loop {
        let frame = recv(&s2c_rx);
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            break frame["id"].clone();
        }
    };

    // While prompt holds execution lock waiting on permission, send session/list,
    // session/set_mode, and session/set_model — stdin reader MUST respond immediately.
    send(
        &c2s_tx,
        json!({"jsonrpc": "2.0", "id": 10, "method": "session/list", "params": {}}),
    );
    send(
        &c2s_tx,
        json!({"jsonrpc": "2.0", "id": 11, "method": "session/set_mode", "params": {"sessionId": sid, "modeId": "auto"}}),
    );
    send(
        &c2s_tx,
        json!({"jsonrpc": "2.0", "id": 12, "method": "session/set_model", "params": {"sessionId": sid, "modelId": "test-model-2"}}),
    );

    let mut got_list = false;
    let mut got_mode = false;
    let mut got_model = false;
    while !(got_list && got_mode && got_model) {
        let frame = recv(&s2c_rx);
        match frame.get("id").and_then(Value::as_i64) {
            Some(10) => {
                assert!(frame["result"]["sessions"].is_array());
                got_list = true;
            }
            Some(11) => {
                assert_eq!(frame["result"]["modeId"], "auto");
                got_mode = true;
            }
            Some(12) => {
                assert_eq!(frame["result"]["modelId"], "test-model-2");
                got_model = true;
            }
            _ => {}
        }
    }

    // Now unblock the permission wait and verify the turn finishes cleanly.
    send(
        &c2s_tx,
        json!({
            "jsonrpc": "2.0",
            "id": perm_id,
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
        }),
    );
    let prompt_resp = loop {
        let frame = recv(&s2c_rx);
        if frame.get("id") == Some(&json!(2)) {
            break frame;
        }
    };
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    drop(c2s_tx);
    assert_eq!(server_thread.join().unwrap(), 0);
    mock_srv.join().unwrap();
}
