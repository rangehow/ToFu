//! Unit tests for `process_recovery`.

use super::*;
use std::io::{BufReader, Cursor};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

static PR_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const PR_SECRET: &[u8] = b"process-recovery-unit-secret-0123456789";

struct RecoveryDb {
    root: PathBuf,
    lease: Option<std::io::PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner_id: u64,
}

impl RecoveryDb {
    fn start(label: &str, owner_id: u64) -> Self {
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;

        let seq = PR_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "tofu-proc-rec-{label}-{}-{seq}",
            std::process::id()
        ));
        let db_dir = root.join("db");
        fs::create_dir_all(root.join("data")).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let config =
            DaemonConfig::new(&db_dir, owner_id, Some(1), &mut PR_SECRET.to_vec()).unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
            owner_id,
        }
    }

    fn write_storage_config(&self) -> PathBuf {
        let cfg_path = self.root.join("storage.json");
        let token_hex: String = PR_SECRET.iter().map(|b| format!("{b:02x}")).collect();
        fs::write(
            &cfg_path,
            json!({
                "host": "127.0.0.1",
                "port": self.port,
                "owner_user_id": self.owner_id,
                "tenant_id": 1,
                "token_hex": token_hex,
                "authority_id": "test-recovery-db",
            })
            .to_string(),
        )
        .unwrap();
        cfg_path
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                PR_SECRET,
                self.owner_id,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for RecoveryDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn dead_child_pid() -> u32 {
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("exit 0")
        .spawn()
        .expect("spawn exited child");
    let pid = child.id();
    let status = child.wait().expect("reap exited child");
    assert!(status.success());
    pid
}

#[test]
fn config_hex_chunking_scripted_ports_and_protocol_validation_fail_closed() {
    assert_eq!(
        decode_hex_token("deadbeef").unwrap(),
        vec![0xde, 0xad, 0xbe, 0xef]
    );
    assert_eq!(
        decode_hex_token("").unwrap_err(),
        "token_hex must be non-empty even-length hex"
    );
    assert_eq!(
        decode_hex_token("abc").unwrap_err(),
        "token_hex must be non-empty even-length hex"
    );
    assert_eq!(
        decode_hex_token("zz").unwrap_err(),
        "invalid hex digit in token_hex"
    );

    assert_eq!(chunks(""), Vec::<String>::new());
    assert_eq!(chunks("x"), vec!["x".to_owned()]);
    assert_eq!(
        chunks("你好世界"),
        vec!["你好".to_owned(), "世界".to_owned()]
    );
    assert_eq!(
        canonical(&json!({"b": 1, "a": {"d": 2, "c": 3}})),
        b"{\"a\":{\"c\":3,\"d\":2},\"b\":1}".to_vec()
    );

    // `load_storage_config` enforces loopback host, positive port/owner, and token.
    let dir = std::env::temp_dir().join(format!(
        "tofu-pr-cfg-{}-{}",
        std::process::id(),
        PR_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("cfg.json");

    for (body, expected) in [
        ("{bad".to_owned(), "invalid storage config JSON"),
        (
            json!({"host": "10.0.0.1", "port": 1, "owner_user_id": 7, "token": "abc"}).to_string(),
            "must be loopback",
        ),
        (
            json!({"host": "127.0.0.1", "port": 0, "owner_user_id": 7, "token": "abc"}).to_string(),
            "requires positive port",
        ),
        (
            json!({"host": "127.0.0.1", "port": 9999, "owner_user_id": 0, "token": "abc"})
                .to_string(),
            "requires positive owner_user_id",
        ),
        (
            json!({"host": "127.0.0.1", "port": 9999, "owner_user_id": 7}).to_string(),
            "requires token or token_hex",
        ),
        (
            json!({"host": "127.0.0.1", "port": 9999, "owner_user_id": 7, "token": "too-short"})
                .to_string(),
            "32..256 bytes",
        ),
    ] {
        fs::write(&cfg, body).unwrap();
        let err = load_storage_config(&cfg)
            .err()
            .expect("invalid config must fail");
        assert!(err.contains(expected), "expected {expected:?} in {err:?}");
    }

    // Valid loopback config with 32+-byte secret parses cleanly.
    fs::write(
        &cfg,
        json!({
            "host": "127.0.0.1",
            "port": 9999,
            "ownerId": 7,
            "token": "process-recovery-unit-secret-0123456789"
        })
        .to_string(),
    )
    .unwrap();
    let auth = load_storage_config(&cfg).unwrap();
    assert_eq!(auth.owner_user_id, 7);
    assert_eq!(auth.authority_id, "tofudb:127.0.0.1:9999");

    // `ScriptedTools` classifies read-only vs mutating and every outcome kind.
    let tools = ScriptedTools::from_input(&json!({
        "tools": [{"name": "read_doc", "readOnly": true}, {"name": "write_doc", "readOnly": false}],
        "toolOutcomes": {
            "c1": {"kind": "ok", "output": "done"},
            "c2": {"kind": "error", "output": "boom"},
            "c3": {"kind": "refused_before_entry", "output": "denied"},
            "c4": {"kind": "lost_after_entry", "output": "busy"}
        }
    }));
    assert_eq!(tools.effect_class("read_doc"), EffectClass::ReadOnly);
    assert_eq!(tools.effect_class("write_doc"), EffectClass::Mutating);
    let tok = CancelToken::new();
    assert_eq!(
        tools.run(
            &ToolCall {
                id: "c1".into(),
                name: "read_doc".into(),
                arguments: "{}".into()
            },
            &tok
        ),
        ToolRun::Finished {
            output: "done".into(),
            is_error: false
        }
    );
    assert!(matches!(
        tools.run(&ToolCall { id: "c2".into(), name: "write_doc".into(), arguments: "{}".into() }, &tok),
        ToolRun::Raised { class: RaisedClass::Other, ref detail, .. } if detail == "boom"
    ));
    assert!(matches!(
        tools.run(&ToolCall { id: "c3".into(), name: "write_doc".into(), arguments: "{}".into() }, &tok),
        ToolRun::Raised { class: RaisedClass::AdmissionRefusal, ref detail, .. } if detail == "denied"
    ));
    assert!(matches!(
        tools.run(&ToolCall { id: "c4".into(), name: "write_doc".into(), arguments: "{}".into() }, &tok),
        ToolRun::Raised { class: RaisedClass::Storage { transient: true, .. }, ref detail, .. } if detail == "busy"
    ));

    // `ProcessScriptedProvider` handles 429 skip, 500 error, drop, unknown kind, and exhaustion.
    let provider = ProcessScriptedProvider {
        steps: vec![
            json!({"kind": "http_error", "status": 429}),
            json!({"kind": "text", "text": "hello world"}),
            json!({"kind": "http_error", "status": 500}),
            json!({"kind": "drop", "partial": "half"}),
            json!({"kind": "mystery"}),
        ],
        cursor: Mutex::new(0),
        log: Mutex::new(Vec::new()),
        crash_after_index: None,
        barrier: None,
    };
    let req = ProviderRequest::new("m".into(), vec![Message::text(Role::User, "hi")], 1, true);
    let mut streamed = Vec::new();
    let o1 = provider.stream(&req, &mut |item| streamed.push(item), &tok);
    assert!(matches!(o1, ProviderOutcome::Completed { ref text, .. } if text == "hello world"));
    assert_eq!(streamed.len(), 2);
    assert!(matches!(
        provider.stream(&req, &mut |_| {}, &tok),
        ProviderOutcome::HttpError { status: 500, .. }
    ));
    assert!(matches!(
        provider.stream(&req, &mut |_| {}, &tok),
        ProviderOutcome::Dropped { ref partial_text, .. } if partial_text == "half"
    ));
    assert!(matches!(
        provider.stream(&req, &mut |_| {}, &tok),
        ProviderOutcome::Internal { ref detail } if detail.contains("unknown step kind")
    ));
    assert!(matches!(
        provider.stream(&req, &mut |_| {}, &tok),
        ProviderOutcome::Internal { ref detail } if detail.contains("ScenarioDriftError")
    ));

    // `serve_process_recovery` protocol guards.
    let mut out = Vec::new();
    assert_eq!(
        serve_process_recovery(&cfg, &dir, Cursor::new(""), &mut out).unwrap_err(),
        "missing process recovery request on stdin"
    );
    out.clear();
    serve_process_recovery(
        &cfg,
        &dir,
        Cursor::new(json!({"id": "r1", "boundary": "other"}).to_string() + "\n"),
        &mut out,
    )
    .unwrap();
    let unsup: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(unsup["id"], "r1");
    assert!(unsup["unsupported"]
        .as_str()
        .unwrap()
        .contains("engine_session"));

    out.clear();
    let bad_phase = serve_process_recovery(
        &cfg,
        &dir,
        Cursor::new(
            json!({"id": "r2", "boundary": "engine_session", "process": {"phase": "bogus"}})
                .to_string()
                + "\n",
        ),
        &mut out,
    )
    .unwrap_err();
    assert!(bad_phase.contains("unknown process.phase"), "{bad_phase}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resume_refuses_alive_writer_recovers_dead_writer_and_rejects_stale_plan_replay() {
    let db = RecoveryDb::start("resume", 7);
    let cfg_path = db.write_storage_config();
    let data_root = db.root.join("data");
    let client = db.client();
    let now = now_unix_ms();

    // Seed a real conversation, Turn, bound Attempt, and completed checkpoint archive in TofuDB.
    let conv_id = "conv-proc-rec-1";
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": 7,
                "command_id": "pair-pr-1",
                "input_projection": {"content": "compute answer"},
                "config": {"model": "test-model"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "process recovery unit",
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some("pair-pr-1"),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let source_attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let source_task_id = format!("proc-rec-task-{source_attempt_id}");
    client
        .command(
            "turn.attempt.bind",
            json!({"attempt_id": source_attempt_id, "task_id": source_task_id, "user_id": 7})
                .as_object(),
            Some("bind-pr-1"),
            None,
        )
        .unwrap();
    let head = read_turn_record(&client, 7, conv_id, &turn_id).unwrap();
    let base_rev = head["projectionRevision"].as_u64().unwrap();

    let archive_id = format!("ckpt-{source_attempt_id}");
    let projection = Arc::new(LiveProjection::new(
        base_rev,
        1,
        String::new(),
        String::new(),
        Vec::new(),
    ));
    let store = StorageV2DurableStore::new(
        Arc::clone(&client),
        StorageIdentity {
            owner_user_id: 7,
            conversation_id: conv_id.into(),
            task_id: source_task_id.clone(),
            turn_id: turn_id.clone(),
            attempt_id: source_attempt_id.clone(),
        },
        CheckpointArchive {
            archive_id: archive_id.clone(),
            created_at_ms: now,
        },
        projection,
        Arc::new(NoopRequeue),
    )
    .unwrap();

    let user_msg = std::sync::Arc::new(Message::text(Role::User, "compute answer"));
    let checkpoint = build_checkpoint(
        &CheckpointInput {
            turn_id: &turn_id,
            attempt_id: &source_attempt_id,
            messages: &[user_msg],
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            prior_turn_tool_count: 0,
            content: "",
            thinking: "",
        },
        None,
    )
    .unwrap();
    store.save_checkpoint(&checkpoint).unwrap();

    let request_line = json!({
        "id": "case-pr-1",
        "boundary": "engine_session",
        "process": {"phase": "resume"},
        "input": {
            "model": "test-model",
            "user": "compute answer",
            "requests": [
                {"kind": "text", "text": "recovered final answer"}
            ]
        }
    })
    .to_string()
        + "\n";

    // 1. Alive writer PID MUST be refused fail-closed before retiring source attempt!
    fs::write(
        data_root.join("handoff.json"),
        json!({
            "conversationId": conv_id,
            "turnId": turn_id,
            "sourceAttemptId": source_attempt_id,
            "sourceTaskId": source_task_id,
            "sourcePid": std::process::id(),
            "archiveId": archive_id,
            "consumedSteps": 0,
            "requestsBeforeCrash": [],
            "cutAnnouncedCalls": [],
        })
        .to_string(),
    )
    .unwrap();
    let mut alive_out = Vec::new();
    let alive_err = serve_process_recovery(
        &cfg_path,
        &data_root,
        Cursor::new(request_line.as_bytes()),
        &mut alive_out,
    )
    .unwrap_err();
    assert!(
        alive_err.contains("retire_dead_source_attempt failed"),
        "alive writer must be refused: {alive_err}"
    );
    let alive_frame: Value = serde_json::from_slice(&alive_out).unwrap();
    assert_eq!(alive_frame["id"], "case-pr-1");
    assert!(alive_frame["error"]
        .as_str()
        .unwrap()
        .contains("retire_dead_source_attempt"));

    // 2. Exited (dead) writer PID succeeds, retires source attempt, adopts checkpoint,
    //    executes successor attempt to terminal completion, and projects canonical parts!
    let dead_pid = dead_child_pid();
    fs::write(
        data_root.join("handoff.json"),
        json!({
            "conversationId": conv_id,
            "turnId": turn_id,
            "sourceAttemptId": source_attempt_id,
            "sourceTaskId": source_task_id,
            "sourcePid": dead_pid,
            "archiveId": archive_id,
            "consumedSteps": 0,
            "requestsBeforeCrash": [],
            "cutAnnouncedCalls": [],
        })
        .to_string(),
    )
    .unwrap();
    let mut ok_out = Vec::new();
    serve_process_recovery(
        &cfg_path,
        &data_root,
        Cursor::new(request_line.as_bytes()),
        &mut ok_out,
    )
    .expect("dead writer recovery must succeed");
    let answer: Value = serde_json::from_slice(&ok_out).unwrap();
    assert_eq!(answer["id"], "case-pr-1");
    assert_eq!(answer["recovery"]["storageAuthority"], "test-recovery-db");
    assert_eq!(answer["recovery"]["checkpoint"]["archiveId"], archive_id);
    assert_eq!(answer["recovery"]["checkpoint"]["turnId"], turn_id);
    assert_eq!(
        answer["recovery"]["checkpoint"]["attemptId"],
        source_attempt_id
    );

    let parts = answer["parts"].as_array().unwrap();
    let outcome_b64 = parts.iter().find(|p| p["name"] == "outcome").unwrap()["b64"]
        .as_str()
        .unwrap();
    let outcome_bytes = base64::engine::general_purpose::STANDARD
        .decode(outcome_b64)
        .unwrap();
    let outcome_json: Value = serde_json::from_slice(&outcome_bytes).unwrap();
    assert_eq!(outcome_json["status"], "done");
    assert_eq!(outcome_json["content"], "recovered final answer");
    assert_eq!(outcome_json["finishReason"], "stop");

    // 3. Stale plan replay with missing archiveId fails closed after successor superseded turn.
    fs::write(
        data_root.join("handoff.json"),
        json!({
            "conversationId": conv_id,
            "turnId": turn_id,
            "sourceAttemptId": source_attempt_id,
            "sourceTaskId": source_task_id,
            "sourcePid": dead_pid,
            "archiveId": "ckpt-nonexistent",
            "consumedSteps": 0,
            "requestsBeforeCrash": [],
            "cutAnnouncedCalls": [],
        })
        .to_string(),
    )
    .unwrap();
    let mut replay_out = Vec::new();
    let replay_err = serve_process_recovery(
        &cfg_path,
        &data_root,
        Cursor::new(request_line.as_bytes()),
        &mut replay_out,
    )
    .unwrap_err();
    assert!(
        replay_err.contains("retire_dead_source_attempt failed")
            || replay_err.contains("open_accepted_successor failed")
            || replay_err.contains("verify_and_adopt_checkpoint failed"),
        "stale replay must fail closed: {replay_err}"
    );
}

#[test]
fn recovery_command_ids_preserve_short_and_match_bootstrap_turn_fallbacks() {
    let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
    assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, limit);

    assert_eq!(retire_source_command_id("att-1"), "retire-att-1");
    assert_eq!(restart_resume_command_id("att-1"), "restart-resume:att-1");

    // `retire-` preserves exact 200-byte candidate and hashes at 201+.
    let retire_200 = "a".repeat(limit - "retire-".len());
    assert_eq!(
        retire_source_command_id(&retire_200),
        format!("retire-{retire_200}")
    );
    let retire_201 = "a".repeat(limit - "retire-".len() + 1);
    let retire_utf8 = "测".repeat(67);
    for attempt_id in [
        retire_201.as_str(),
        retire_utf8.as_str(),
        "att\r1",
        "att\n1",
        "att\x001",
        "att\x7f1",
    ] {
        let cmd = retire_source_command_id(attempt_id);
        let expected = format!(
            "retire:h:{}",
            tofu_bytes_util::sha256_hex(format!("retire-{attempt_id}").as_bytes())
        );
        assert_eq!(cmd, expected);
        assert!(cmd.len() <= limit);
        assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
        assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
    }

    // `restart-resume:` preserves 191 bytes (191 + ":dispatch".len() == 200) and
    // hashes across 192..=200 (and 201+) matching `bootstrap_turn::restart_initial_command_id`.
    let max_legacy_restart = limit - RESTART_DISPATCH_SUFFIX.len();
    let restart_191 = "b".repeat(max_legacy_restart - RESTART_RESUME_COMMAND_PREFIX.len());
    assert_eq!(
        restart_resume_command_id(&restart_191),
        format!("{RESTART_RESUME_COMMAND_PREFIX}{restart_191}")
    );
    for total_len in (max_legacy_restart + 1)..=(limit + 1) {
        let attempt_id = "b".repeat(total_len - RESTART_RESUME_COMMAND_PREFIX.len());
        let cmd = restart_resume_command_id(&attempt_id);
        let legacy = format!("{RESTART_RESUME_COMMAND_PREFIX}{attempt_id}");
        let expected = format!(
            "{RESTART_RESUME_COMMAND_PREFIX}h:{}",
            tofu_bytes_util::sha256_hex(legacy.as_bytes())
        );
        assert_eq!(cmd, expected, "total_len={total_len}");
        assert!(cmd.starts_with(RESTART_RESUME_COMMAND_PREFIX));
        assert!(cmd.len() + RESTART_DISPATCH_SUFFIX.len() <= limit);
        assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
        assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
    }
    for attempt_id in [
        "att\r1",
        "att\n1",
        "att\x001",
        "att\x7f1",
        retire_utf8.as_str(),
    ] {
        let cmd = restart_resume_command_id(attempt_id);
        let legacy = format!("{RESTART_RESUME_COMMAND_PREFIX}{attempt_id}");
        assert_eq!(
            cmd,
            format!(
                "{RESTART_RESUME_COMMAND_PREFIX}h:{}",
                tofu_bytes_util::sha256_hex(legacy.as_bytes())
            )
        );
        assert!(cmd.starts_with(RESTART_RESUME_COMMAND_PREFIX));
        assert!(cmd.len() + RESTART_DISPATCH_SUFFIX.len() <= limit);
        assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
        assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
    }
}

#[test]
fn serve_process_recovery_rejects_oversized_line_without_reading_past_limit() {
    use std::io::Read;
    use std::sync::atomic::AtomicUsize;

    struct CountingRepeatBufRead {
        fill: u8,
        total: usize,
        pos: usize,
        chunk: [u8; 4096],
        consumed: Arc<AtomicUsize>,
    }

    impl CountingRepeatBufRead {
        fn new(fill: u8, total: usize, consumed: Arc<AtomicUsize>) -> Self {
            Self {
                fill,
                total,
                pos: 0,
                chunk: [fill; 4096],
                consumed,
            }
        }
    }

    impl Read for CountingRepeatBufRead {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rem = self.total.saturating_sub(self.pos);
            let n = rem.min(buf.len());
            buf[..n].fill(self.fill);
            self.pos += n;
            self.consumed.fetch_add(n, Ordering::SeqCst);
            Ok(n)
        }
    }

    impl BufRead for CountingRepeatBufRead {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let rem = self.total.saturating_sub(self.pos);
            let n = rem.min(self.chunk.len());
            Ok(&self.chunk[..n])
        }

        fn consume(&mut self, amt: usize) {
            let rem = self.total.saturating_sub(self.pos);
            let n = amt.min(rem);
            self.pos += n;
            self.consumed.fetch_add(n, Ordering::SeqCst);
        }
    }

    let limit = super::super::checkpoint::MAX_CHECKPOINT_VIEW_BYTES;
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("storage.json");
    let token_hex: String = PR_SECRET.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(
        &cfg_path,
        json!({
            "host": "127.0.0.1",
            "port": 1,
            "owner_user_id": 1,
            "tenant_id": 1,
            "token_hex": token_hex,
            "authority_id": "test-bounded-stdin",
        })
        .to_string(),
    )
    .unwrap();

    // Oversized ASCII line via `serve_process_recovery` stops at `limit + 1`.
    let consumed = Arc::new(AtomicUsize::new(0));
    let reader = CountingRepeatBufRead::new(b'a', limit + 64 * 1024, Arc::clone(&consumed));
    let mut out = Vec::new();
    let err = serve_process_recovery(&cfg_path, tmp.path(), reader, &mut out)
        .expect_err("oversized stdin line must fail");
    assert!(err.contains("exceeds"), "unexpected error: {err}");
    assert_eq!(
        consumed.load(Ordering::SeqCst),
        limit + 1,
        "must not consume past limit + 1"
    );
    assert!(out.is_empty());

    // Oversized invalid UTF-8 is rejected with `InvalidData` length error BEFORE UTF-8 decode.
    let consumed_bad = Arc::new(AtomicUsize::new(0));
    let bad_reader = CountingRepeatBufRead::new(0xff, limit + 64 * 1024, Arc::clone(&consumed_bad));
    let io_err = read_process_recovery_request_line(bad_reader)
        .expect_err("oversized invalid UTF-8 must fail");
    assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
    assert!(
        io_err.to_string().contains("exceeds"),
        "expected length rejection before UTF-8 decode, got: {io_err}"
    );
    assert_eq!(consumed_bad.load(Ordering::SeqCst), limit + 1);

    // Short invalid UTF-8 fails with `InvalidData`.
    let short_bad = read_process_recovery_request_line(Cursor::new(b"\xff\xfe\n"))
        .expect_err("invalid UTF-8 line must fail");
    assert_eq!(short_bad.kind(), io::ErrorKind::InvalidData);

    // Exact `limit`-byte valid JSON line is accepted.
    let prefix = br#"{"id":"ok-exact","boundary":"other"}"#;
    let mut exact = Vec::with_capacity(limit);
    exact.extend_from_slice(prefix);
    exact.resize(limit - 1, b' ');
    exact.push(b'\n');
    assert_eq!(exact.len(), limit);
    let mut exact_out = Vec::new();
    serve_process_recovery(&cfg_path, tmp.path(), Cursor::new(exact), &mut exact_out)
        .expect("exact limit-byte JSON line must succeed");
    let reply: Value = serde_json::from_slice(&exact_out).unwrap();
    assert_eq!(reply["id"], json!("ok-exact"));
    assert!(reply["unsupported"].is_string());
}

#[test]
fn bounded_receipt_command_id_preserves_clean_and_hashes_overflow_or_control() {
    assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, 200);
    assert_eq!(u64::MAX.to_string().len(), 20);
    let is_hex_64 =
        |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));

    // Short clean candidate and exact 200-byte ASCII/UTF-8 candidates stay verbatim.
    assert_eq!(
        bounded_receipt_command_id("k", 7, "k:conv-1:1".to_owned(), &["conv-1", "1"]),
        "k:conv-1:1"
    );
    let exact_ascii = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES);
    assert_eq!(
        bounded_receipt_command_id("k", 7, exact_ascii.clone(), &["s"]),
        exact_ascii
    );
    let exact_utf8 = format!("aa{}", "中".repeat(66));
    assert_eq!(exact_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
    assert_eq!(
        bounded_receipt_command_id("k", 7, exact_utf8.clone(), &["s"]),
        exact_utf8
    );

    // 201-byte ASCII hashes canonical JSON `[kind, owner_user_id, ...scope_parts]`.
    let over_ascii = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES + 1);
    let expected_digest = tofu_bytes_util::sha256_hex(
        &serde_json::to_vec(&json!(["queue-clear", 7_u64, "conv-1", "q-1"])).unwrap(),
    );
    assert_eq!(
        bounded_receipt_command_id("queue-clear", 7, over_ascii.clone(), &["conv-1", "q-1"]),
        format!("queue-clear:7:{expected_digest}")
    );

    // 201-byte UTF-8 and ASCII control bytes hash cleanly.
    let over_utf8 = "中".repeat(67);
    assert_eq!(over_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES + 1);
    for candidate in [
        over_utf8.as_str(),
        "ok\r\nbad",
        "ok\r1",
        "ok\n1",
        "ok\x001",
        "ok\x1f1",
        "ok\x7f1",
    ] {
        let out = bounded_receipt_command_id("kind", 7, candidate.to_owned(), &[candidate]);
        assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{candidate:?}");
        assert!(!out.bytes().any(|b| b.is_ascii_control()), "{candidate:?}");
        assert!(is_hex_64(out.strip_prefix("kind:7:").unwrap()));
    }

    // Distinct owners and JSON-array boundaries yield distinct digests.
    assert_ne!(
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b"])
            .strip_prefix("k:7:")
            .unwrap(),
        bounded_receipt_command_id("k", 8, over_ascii.clone(), &["a", "b"])
            .strip_prefix("k:8:")
            .unwrap(),
    );
    assert_ne!(
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a:b", "c"]),
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b:c"]),
    );
    assert_ne!(
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a,b", "c"]),
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b,c"]),
    );
    assert_ne!(
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a\x001b", "c"]),
        bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b\x001c"]),
    );

    // `safe_kind` boundary against `u64::MAX` (114 kept -> exact 200; 115 / UTF-8 / control / empty -> "cmd").
    let max_kind = "k".repeat(114);
    let at_limit = bounded_receipt_command_id(&max_kind, u64::MAX, over_ascii.clone(), &["s"]);
    assert_eq!(at_limit.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(at_limit.starts_with(&format!("{max_kind}:{}:", u64::MAX)));

    let mk = |k: &str| bounded_receipt_command_id(k, u64::MAX, over_ascii.clone(), &["s"]);
    let (fb_a, fb_b, fb_utf8) = (
        mk(&"a".repeat(115)),
        mk(&"b".repeat(250)),
        mk(&"中".repeat(39)),
    );
    let (fb_ctrl_a, fb_ctrl_b, fb_empty) = (mk("bad\nkind"), mk("bad\x001kind"), mk(""));
    let cmd_prefix = format!("cmd:{}:", u64::MAX);
    for out in [&fb_a, &fb_b, &fb_utf8, &fb_ctrl_a, &fb_ctrl_b, &fb_empty] {
        assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{out}");
        assert!(!out.bytes().any(|b| b.is_ascii_control()), "{out:?}");
        assert!(is_hex_64(out.strip_prefix(&cmd_prefix).unwrap()), "{out}");
    }
    assert_ne!(fb_a, fb_b);
    assert_ne!(fb_ctrl_a, fb_ctrl_b);
}
