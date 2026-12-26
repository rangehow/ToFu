use super::*;
use crate::engine::redaction::ExactValueRedactor;
use std::sync::atomic::AtomicUsize;

struct MultiRoundMockProvider {
    calls: AtomicUsize,
}

impl ProviderPort for MultiRoundMockProvider {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if cancel.is_cancelled() {
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
        }
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        match step {
            0 => {
                let call = ToolCall {
                    id: "sub-read-1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"notes.txt"}"#.into(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 120, "completion_tokens": 20}),
                    reasoning_blocks: Vec::new(),
                }
            }
            _ => {
                let saw_file = request
                    .messages
                    .iter()
                    .any(|m| m.content.contains("subagent-secret-fact"));
                let answer = if saw_file {
                    "Verified: subagent-secret-fact".to_owned()
                } else {
                    "Missing file content".to_owned()
                };
                on_item(StreamItem::Text(answer.clone()));
                ProviderOutcome::Completed {
                    text: answer,
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 180, "completion_tokens": 15}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
    }
}

struct CodingMockProvider {
    calls: AtomicUsize,
    file_name: String,
    content: String,
}

impl ProviderPort for CodingMockProvider {
    fn stream(
        &self,
        _request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if cancel.is_cancelled() {
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
        }
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        match step {
            0 => {
                let call = ToolCall {
                    id: "sub-write-1".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": self.file_name,
                        "content": self.content,
                        "overwrite": true,
                    })
                    .to_string(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 100, "completion_tokens": 30}),
                    reasoning_blocks: Vec::new(),
                }
            }
            _ => {
                let answer = format!("Implemented {}", self.file_name);
                on_item(StreamItem::Text(answer.clone()));
                ProviderOutcome::Completed {
                    text: answer,
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 140, "completion_tokens": 12}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
    }
}

fn init_scratch_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git_cmd_output(dir, &["init", "--initial-branch=main"]).unwrap();
    git_cmd_output(dir, &["config", "user.name", "Swarm Test"]).unwrap();
    git_cmd_output(dir, &["config", "user.email", "swarm@test.local"]).unwrap();
    git_cmd_output(dir, &["config", "commit.gpgsign", "false"]).unwrap();
    std::fs::write(dir.join("README.md"), "base repo\n").unwrap();
    git_cmd_output(dir, &["add", "README.md"]).unwrap();
    git_cmd_output(dir, &["commit", "-m", "initial"]).unwrap();
}

#[test]
fn read_only_subagent_executes_multi_round_tools_with_cost_attribution_and_refuses_writes() {
    let dir = std::env::temp_dir().join(format!(
        "tofu-subagent-test-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("notes.txt"), "subagent-secret-fact").unwrap();

    let client = Arc::new(
        tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
            "127.0.0.1",
            1,
            b"0123456789abcdef0123456789abcdef",
            1,
            None,
        ))
        .unwrap(),
    );
    let registry = ActiveTurnRegistry::new();
    let redactor = ExactValueRedactor::new([]);
    let provider = MultiRoundMockProvider {
        calls: AtomicUsize::new(0),
    };
    let cancel = CancelToken::new();

    let outcome = run_subagent_session(SubagentExecArgs {
        provider: &provider,
        client,
        registry,
        redactor: &redactor,
        owner_user_id: 1,
        conversation_id: "conv-sub",
        workspace: &ws,
        read_only_roots: &[],
        data_root: &dir,
        task_id: "sub-task-1",
        model: "gpt-5.4",
        role: "researcher",
        objective: "Read notes.txt and report the fact.",
        writable: false,
        verification_command: None,
        child_frame_id: None,
        cancel: &cancel,
        claim_check: None,
        progress_binding: None,
    });

    assert_eq!(outcome.status, "completed");
    assert_eq!(
        outcome.final_answer.as_deref(),
        Some("Verified: subagent-secret-fact")
    );
    assert_eq!(outcome.rounds_used, 2);
    assert_eq!(outcome.usage_json["inputTokens"], json!(300));
    assert_eq!(outcome.usage_json["outputTokens"], json!(35));

    // Verify the read-only hook blocks write_file cleanly.
    let hook = crate::engine::subagent_runner::SubagentToolAllowlistHook { writable: false };
    let write_call = ToolCall {
        id: "c-w".into(),
        name: "write_file".into(),
        arguments: r#"{"path":"x.txt","content":"bad"}"#.into(),
    };
    assert!(matches!(
        hook.before_tool(1, &write_call, &cancel),
        HookDecision::Refuse { .. }
    ));
    let read_call = ToolCall {
        id: "c-r".into(),
        name: "read_file".into(),
        arguments: r#"{"path":"notes.txt"}"#.into(),
    };
    assert_eq!(
        hook.before_tool(1, &read_call, &cancel),
        HookDecision::Continue
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writable_coder_subagent_isolates_worktree_auto_checkpoints_and_lands_safely_with_dirty_target() {
    let root = std::env::temp_dir().join(format!(
        "tofu-swarm-coder-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let repo = root.join("other-project");
    let data_root = root.join("data");
    init_scratch_git_repo(&repo);
    // Leave an unrelated dirty edit in the canonical target project.
    std::fs::write(repo.join("README.md"), "base repo\nlocal human edit\n").unwrap();

    let prepared = prepare_swarm_agent_workspace(
        &repo,
        &data_root,
        7,
        "run-abcdef0123456789",
        "coder-api",
        true,
        None,
    )
    .expect("isolated worktree prepared");
    assert!(prepared.managed_worktree);
    assert_ne!(prepared.workspace, repo);
    let branch = prepared.branch.clone().expect("swarm branch");

    let client = Arc::new(
        tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
            "127.0.0.1",
            1,
            b"0123456789abcdef0123456789abcdef",
            7,
            None,
        ))
        .unwrap(),
    );
    let registry = ActiveTurnRegistry::new();
    let redactor = ExactValueRedactor::new([]);
    let provider = CodingMockProvider {
        calls: AtomicUsize::new(0),
        file_name: "feature.rs".into(),
        content: "pub fn answer() -> u32 { 42 }\n".into(),
    };
    let cancel = CancelToken::new();

    let outcome = run_subagent_session(SubagentExecArgs {
        provider: &provider,
        client,
        registry,
        redactor: &redactor,
        owner_user_id: 7,
        conversation_id: "conv-coder",
        workspace: &prepared.workspace,
        read_only_roots: &[],
        data_root: &data_root,
        task_id: "swarm-coder-1",
        model: "gpt-5.4",
        role: "coder",
        objective: "Create feature.rs",
        writable: true,
        verification_command: Some("grep -qx 'pub fn answer() -> u32 { 42 }' feature.rs"),
        child_frame_id: None,
        cancel: &cancel,
        claim_check: None,
        progress_binding: None,
    });
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.verification_passed, Some(true));
    assert_eq!(outcome.verification_runs, 1);
    assert!(prepared.workspace.join("feature.rs").is_file());
    assert!(
        !repo.join("feature.rs").exists(),
        "canonical repo untouched before land"
    );

    let (tip, dirty) =
        settled_worktree_status(&prepared.workspace, Some("coder-api")).expect("checkpoint commit");
    assert!(dirty.is_empty());
    assert_eq!(
        tip,
        git_cmd_output(&prepared.workspace, &["rev-parse", "HEAD"]).unwrap()
    );
    assert_ne!(Some(tip.clone()), prepared.base_commit);

    // Land safely via publication::land — preserves unrelated local edit in README.md!
    let land = land_swarm_agent_branch(
        &repo,
        &data_root,
        7,
        &branch,
        Some(&tip),
        Some(&prepared.workspace),
    )
    .expect("land succeeds");
    assert!(land.landed, "expected landed: {land:?}");
    assert!(land.landed_sha.is_some());
    assert!(land.cleaned_worktree);
    assert!(repo.join("feature.rs").is_file());
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "base repo\nlocal human edit\n",
        "unrelated dirty edit must be preserved"
    );
    assert!(
        !prepared.workspace.exists(),
        "clean worktree must be reclaimed"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn subagent_roster_accepts_coding_multi_project_options_and_rejects_cycles() {
    let valid = json!({
        "project_path": "/tmp/proj-a",
        "auto_land": false,
        "agents": [
            {"agent_id": "a1", "role": "researcher", "objective": "scan", "model_tier": "fast"},
            {"agent_id": "c1", "role": "coder", "objective": "implement API", "depends_on": ["a1"], "auto_land": true},
            {"agent_id": "c2", "role": "worker", "objective": "implement UI", "project_path": "/tmp/proj-b", "runtime": "codex_app_server", "model": "gpt-5.3-codex"},
            {"agent_id": "v1", "role": "verifier", "objective": "verify both", "depends_on": ["c1", "c2"], "verification_command": "cargo test"}
        ]
    });
    let parsed = parse_subagent_roster(&valid).expect("valid coding roster");
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].model_tier, "fast");
    assert!(!parsed[0].is_writable());
    assert!(parsed[1].is_writable());
    assert!(parsed[1].wants_worktree());
    assert!(parsed[1].auto_land);
    assert_eq!(parsed[1].project_path.as_deref(), Some("/tmp/proj-a"));
    assert_eq!(parsed[2].project_path.as_deref(), Some("/tmp/proj-b"));
    assert_eq!(parsed[2].runtime, "codex_app_server");
    assert_eq!(parsed[2].external_model.as_deref(), Some("gpt-5.3-codex"));
    assert!(!parsed[2].auto_land);
    assert!(parsed[3].is_writable());
    assert_eq!(
        parsed[3].verification_command.as_deref(),
        Some("cargo test")
    );

    // Unified external CLI registry drivers are accepted in Swarm rosters.
    let ext_roster = json!({
        "agents": [
            {"agent_id": "ag", "role": "coder", "objective": "fix", "runtime": "acp"},
            {"agent_id": "cmd", "role": "coder", "objective": "fix", "runtime": "command_code_acp"},
            {"agent_id": "qw", "role": "worker", "objective": "check", "runtime": "qwen_acp"},
            {"agent_id": "ki", "role": "worker", "objective": "check", "runtime": "kiro_acp"},
            {"agent_id": "cp", "role": "worker", "objective": "check", "runtime": "copilot_acp"},
            {"agent_id": "gm", "role": "worker", "objective": "check", "runtime": "gemini_acp"}
        ]
    });
    let ext_parsed = parse_subagent_roster(&ext_roster).expect("all registered CLI drivers");
    assert_eq!(ext_parsed.len(), 6);
    assert_eq!(ext_parsed[0].runtime, "acp");
    assert_eq!(ext_parsed[1].runtime, "command_code_acp");
    assert_eq!(ext_parsed[2].runtime, "qwen_acp");

    // Reject missing dependency.
    let bad_dep = json!({
        "agents": [
            {"agent_id": "a1", "role": "researcher", "objective": "scan", "depends_on": ["missing"]}
        ]
    });
    let bad_dep_err = parse_subagent_roster(&bad_dep).unwrap_err();
    assert!(
        bad_dep_err.contains("missing") || bad_dep_err.contains("depends_on"),
        "expected missing dependency error, got: {bad_dep_err}"
    );

    // Reject 2-node dependency cycle (would otherwise deadlock worker threads).
    let cycle = json!({
        "agents": [
            {"agent_id": "a1", "role": "coder", "objective": "step 1", "depends_on": ["a2"]},
            {"agent_id": "a2", "role": "coder", "objective": "step 2", "depends_on": ["a1"]}
        ]
    });
    let err = parse_subagent_roster(&cycle).unwrap_err();
    assert!(err.contains("cyclic"), "got: {err}");
}

#[cfg(unix)]
#[test]
fn resolve_conversation_workspace_uses_derive_messages_false() {
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use tofu_db::protocol::{read_frame, write_frame, Message, Response};

    let root = std::env::temp_dir().join(format!(
        "tofu-swarm-ws-test-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let ws = root.join("project-ws");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_reply = json!({"metadata": {"id": "conv-ws", "settings": {"projectPath": ws}}});

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        let (mut writer, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(writer.try_clone().unwrap());
        let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
            return;
        };
        let _ = write_frame(
            &mut writer,
            &Message::Response(Response {
                correlation_id: hello.correlation_id,
                schema_id: hello.schema_ids[0],
                payload: Vec::new(),
                status: 0,
                error_code: None,
                error_message: None,
                retryable: false,
            }),
        );
        while let Ok(Message::Request(req)) = read_frame(&mut reader) {
            let payload: Value = serde_json::from_slice(&req.payload).unwrap_or(Value::Null);
            seen_srv
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((req.operation.clone(), payload.clone()));
            let bad = req.operation == "conversation.get"
                && (payload.get("include_messages").is_some()
                    || payload.get("derive_messages") != Some(&json!(false)));
            let resp = if bad {
                Response {
                    correlation_id: req.correlation_id,
                    schema_id: req.schema_id,
                    payload: Vec::new(),
                    status: 1,
                    error_code: Some("database_protocol_error".into()),
                    error_message: Some("rejected".into()),
                    retryable: false,
                }
            } else {
                Response {
                    correlation_id: req.correlation_id,
                    schema_id: req.schema_id,
                    payload: serde_json::to_vec(&ws_reply).unwrap(),
                    status: 0,
                    error_code: None,
                    error_message: None,
                    retryable: false,
                }
            };
            if write_frame(&mut writer, &Message::Response(resp)).is_err() {
                break;
            }
        }
    });

    let client = Arc::new(
        tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
            "127.0.0.1",
            port,
            b"0123456789abcdef0123456789abcdef",
            7,
            Some(1),
        ))
        .unwrap(),
    );
    let ctx = super::super::execute_job::settlement_and_queue_tests::test_serve_context(
        client,
        root.clone(),
        7,
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let resolved = resolve_conversation_workspace(&ctx, "conv-ws");
    drop(ctx);
    let _ = TcpStream::connect(("127.0.0.1", port));
    let _ = handle.join();

    assert_eq!(resolved, ws);
    let calls = seen.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "conversation.get");
    assert!(
        calls[0].1.get("include_messages").is_none(),
        "{:?}",
        calls[0].1
    );
    assert_eq!(calls[0].1["derive_messages"], false);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn subagent_progress_hook_skips_progress_update_when_cancelled() {
    let swarms = SwarmSessionRegistry::new();
    let cancel = CancelToken::new();
    swarms.register(SwarmSessionState {
        owner_user_id: 7,
        swarm_id: "sw-cancel".into(),
        swarm_run_id: "run-1".into(),
        task_aliases: Vec::new(),
        active: true,
        terminated: false,
        awaiting_continue: false,
        cancel: cancel.clone(),
        agents: vec![SwarmAgentState {
            agent_id: "a-1".into(),
            role: "researcher".into(),
            status: "pending".into(),
            cancel: cancel.clone(),
        }],
    });
    let hook = SubagentProgressToolHook {
        writable: false,
        swarms: Some(Arc::clone(&swarms)),
        owner_user_id: 7,
        swarm_key: "sw-cancel".into(),
        run_id: "run-1".into(),
        agent_id: "a-1".into(),
    };
    cancel.cancel("user_stop");
    let read_call = ToolCall {
        id: "c-r".into(),
        name: "read_file".into(),
        arguments: r#"{"path":"notes.txt"}"#.into(),
    };
    assert_eq!(
        hook.before_tool(2, &read_call, &cancel),
        HookDecision::Continue
    );
    let status = swarms.status_owned(7, "sw-cancel").expect("swarm status");
    let agent = &status["agents"][0];
    assert_eq!(agent["status"], "pending");
    assert!(agent.get("rounds_used").is_none());
    assert!(agent.get("last_tool").is_none());
}

#[test]
fn bounded_swarm_command_id_preserves_short_and_hashes_oversized_or_control() {
    let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
    assert_eq!(
        super::super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES,
        limit
    );

    let exact_200 = format!("swarm-admitted:{}", "a".repeat(limit - 15));
    assert_eq!(exact_200.len(), limit);
    assert_eq!(
        bounded_swarm_command_id(exact_200.clone(), "swarm-session-start", 7, json!(["x"])),
        exact_200
    );

    let short = "swarm-admitted:att-1:call-1:agent-done:coder".to_owned();
    assert_eq!(
        bounded_swarm_command_id(short.clone(), "swarm-agent-done", 7, json!(["p", "coder"])),
        short
    );

    let prefixes = [
        "swarm-frame-enter",
        "swarm-frame-fold",
        "swarm-retire-prev",
        "swarm-native-h",
        "swarm-session-start",
        "swarm-agent-init",
        "swarm-agent-running",
        "swarm-session-terminate",
        "swarm-agent-done",
        "swarm-agent-archive",
        "swarm-enter-h",
        "swarm-terminal-h",
    ];
    let over_201 = "x".repeat(limit + 1);
    let utf8_over = "测".repeat(67);
    assert_eq!(utf8_over.len(), 201);

    let mut seen = HashSet::new();
    for prefix in prefixes {
        for bad in [
            over_201.as_str(),
            utf8_over.as_str(),
            "short\rbad",
            "short\nbad",
            "short\0bad",
            "short\x7fbad",
        ] {
            let id_a =
                bounded_swarm_command_id(bad.to_owned(), prefix, u64::MAX, json!(["a", bad]));
            let id_b =
                bounded_swarm_command_id(bad.to_owned(), prefix, u64::MAX, json!(["a", bad]));
            assert_eq!(id_a, id_b, "deterministic for {prefix}");
            assert!(id_a.starts_with(&format!("{prefix}:{}:", u64::MAX)));
            assert_eq!(id_a.len(), prefix.len() + 1 + 20 + 1 + 64);
            assert!(id_a.len() <= limit);
            assert!(!id_a.bytes().any(|b| b.is_ascii_control()));
            assert!(tofu_db::receipt::command_receipt_key(&id_a).is_ok());

            let other_owner =
                bounded_swarm_command_id(bad.to_owned(), prefix, 42, json!(["a", bad]));
            assert_ne!(id_a, other_owner, "distinct across owners");
        }
        let op_id = bounded_swarm_command_id(over_201.clone(), prefix, 7, json!(["same"]));
        assert!(seen.insert(op_id), "distinct across ops for {prefix}");
    }

    // Canonical JSON array inputs preserve field boundaries across colons.
    let split_1 =
        bounded_swarm_command_id(over_201.clone(), "swarm-native-h", 7, json!(["a:b", "c"]));
    let split_2 = bounded_swarm_command_id(over_201, "swarm-native-h", 7, json!(["a", "b:c"]));
    assert_ne!(split_1, split_2);
}

#[cfg(unix)]
#[test]
fn allocate_admitted_swarm_key_uses_delete_exact_to_reclaim_terminated_slot() {
    use std::io::{BufRead, BufReader};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("db");
    drop(Engine::initialize(&db_dir).unwrap());
    let secret = b"swarm-delete-exact-test-secret-0123456789";
    let owner = 1u64;
    let cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
    let (lease, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let (ready, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    let worker = std::thread::spawn(move || {
        serve_supervised(cfg, reader, &mut writer).unwrap();
    });
    let mut line = String::new();
    BufReader::new(ready).read_line(&mut line).unwrap();
    let readiness: Value = serde_json::from_str(&line).unwrap();
    let port = readiness["port"].as_u64().unwrap() as u16;
    let client =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1))).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    let swarms = SwarmSessionRegistry::new();
    let registry = ActiveTurnRegistry::new();
    let conv_id = "conv-reclaim-1";
    let canonical = format!("swarm:{owner}:{conv_id}");
    let prev_run = "run-prev-1";

    // 1. Seed a terminated Swarm session + agent outcome via `persist_admitted_agent_outcome`
    //    (read-only / no unlanded branch -> canonical `RUN_RESULT_FIELDS` archive).
    client
        .command(
            "swarm.session.save",
            json!({
                "swarm_key": canonical,
                "conv_id": conv_id,
                "task_id": prev_run,
                "status": "running",
                "specs": [{"id": "r1", "role": "researcher", "objective": "audit"}],
                "config": {"user_id": owner, "run_id": prev_run},
                "now_ms": 1000,
            })
            .as_object(),
            Some("seed-s1"),
            None,
        )
        .unwrap();
    let spec = ParsedSubagentSpec {
        agent_id: "r1".into(),
        role: "researcher".into(),
        objective: "audit".into(),
        depends_on: Vec::new(),
        model_tier: "default".into(),
        project_path: None,
        isolation: "read_only".into(),
        auto_land: false,
        verification_command: None,
        runtime: "native".into(),
        external_model: None,
    };
    let rich_result = json!({
        "status": "completed",
        "final_answer": "all clear",
        "rounds_used": 2,
        "runtime": "native",
        "workspace": "/tmp/ws",
        "model": "gpt-5.4",
    });
    persist_admitted_agent_outcome(
        &client,
        &swarms,
        &registry,
        owner,
        conv_id,
        &canonical,
        prev_run,
        &spec,
        None,
        "completed",
        2,
        &rich_result,
        "wave1",
    )
    .unwrap();
    client
        .command(
            "swarm.session.terminate",
            json!({"swarm_key": canonical, "now_ms": 1005}).as_object(),
            Some("term-s1"),
            None,
        )
        .unwrap();

    // 2. Allocating for Wave 2 must retire Wave 1 via `swarm.session.delete_exact`
    //    and reclaim the canonical slot cleanly (no `database_conflict`!).
    let allocated = allocate_admitted_swarm_key(
        &client,
        &swarms,
        owner,
        conv_id,
        "att-wave-2",
        "abcdef1234567890",
        "wave2",
    );
    assert_eq!(
        allocated, canonical,
        "terminated canonical slot must be reclaimed cleanly via swarm.session.delete_exact"
    );
    let after_session = client
        .query(
            "swarm.session.get",
            json!({"swarm_key": canonical, "user_id": owner, "include_agents": false}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        after_session.is_null(),
        "old session header must be deleted"
    );
    let sealed_archive = client
        .query(
            "record.get",
            json!({
                "namespace": swarm_archive::NAMESPACE,
                "key": swarm_archive::key(owner as i64, prev_run, "r1"),
                "user_id": owner as i64,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        sealed_archive["value"]["sealedByTeardown"],
        json!(true),
        "swarm.session.delete_exact must seal the prior run's archive"
    );

    drop(client);
    drop(lease);
    let _ = worker.join();
}

#[test]
fn swarm_worker_routes_keep_every_authorized_source_for_failover() {
    use crate::engine::provider_routing::seal_secret;
    use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
    use base64::engine::general_purpose::URL_SAFE;
    use base64::Engine as _;

    const OWNER_ID: u64 = 7;
    const MODEL_ID: &str = "gpt-5.6-luna";
    let key_bytes = URL_SAFE.encode([0x42u8; 32]).into_bytes();
    let seal = |plaintext: &str, record_id: &str| {
        seal_secret(
            plaintext,
            OWNER_ID,
            record_id,
            &key_bytes,
            [7u8; 16],
            1_800_000_000,
        )
        .unwrap()
    };
    let secrets = HashMap::from([
        ("sec-alpha".to_owned(), seal("sk-alpha", "sec-alpha")),
        ("sec-beta".to_owned(), seal("sk-beta", "sec-beta")),
    ]);
    let authority = json!({
        "revision": 1,
        "document": {
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{
                "creator_id": "openai",
                "model_id": MODEL_ID,
                "display_name": "Luna",
                "capabilities": ["text"],
                "context_window": 128000,
                "registration_state": "ready"
            }],
            "providers": [
                {"provider_id": "alpha", "name": "Alpha", "scope": "owner"},
                {"provider_id": "beta", "name": "Beta", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-alpha", "provider_id": "alpha", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-beta", "provider_id": "beta", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {
                    "connection_id": "conn-alpha",
                    "provider_access_id": "pa-alpha",
                    "base_url": "https://alpha.example/v1",
                    "protocol": "openai_chat",
                    "enabled": true,
                    "priority": 10,
                    "extra_headers": {}
                },
                {
                    "connection_id": "conn-beta",
                    "provider_access_id": "pa-beta",
                    "base_url": "https://beta.example/v1",
                    "protocol": "openai_chat",
                    "enabled": true,
                    "priority": 20,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "cred-alpha",
                    "provider_access_id": "pa-alpha",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-alpha",
                    "authorization": {
                        "connection_ids": ["conn-alpha"],
                        "models": [{"creator_id": "openai", "model_id": MODEL_ID}]
                    }
                },
                {
                    "credential_id": "cred-beta",
                    "provider_access_id": "pa-beta",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-beta",
                    "authorization": {
                        "connection_ids": ["conn-beta"],
                        "models": [{"creator_id": "openai", "model_id": MODEL_ID}]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "off-alpha",
                    "provider_access_id": "pa-alpha",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": MODEL_ID},
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 10
                },
                {
                    "offering_id": "off-beta",
                    "provider_access_id": "pa-beta",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": MODEL_ID},
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 20
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep-alpha",
                    "offering_id": "off-alpha",
                    "connection_id": "conn-alpha",
                    "wire_model_id": MODEL_ID,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep-beta",
                    "offering_id": "off-beta",
                    "connection_id": "conn-beta",
                    "wire_model_id": MODEL_ID,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                }
            ],
            "revocation_history": []
        }
    });
    let get_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let secret_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let get_calls_mock = Arc::clone(&get_calls);
    let secret_calls_mock = Arc::clone(&secret_calls);
    let mut mock = MockStorage::start("swarm-route-failover", move |req, _idx| {
        match req.operation.as_str() {
            "model_routing.get" => {
                get_calls_mock.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                MockReply::Ok(authority.clone())
            }
            "model_routing.secret.get" => {
                secret_calls_mock.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let reference = req
                    .payload
                    .get("secret_reference")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match secrets.get(reference) {
                    Some(ciphertext) => MockReply::Ok(json!({"ciphertext": ciphertext})),
                    None => MockReply::Ok(Value::Null),
                }
            }
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    mock.enable_owner_scoped_capability(tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY);
    let ctx = mock.ctx();
    std::fs::write(
        ctx.data_root.join("config").join(".secret_encryption.key"),
        &key_bytes,
    )
    .unwrap();

    let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client)));
    // Simulate Group A prefetching the model-routing authority once per Turn.
    routing_store
        .get_authority(ctx.owner_user_id, "")
        .expect("prefetch authority")
        .expect("authority present");
    let gets_before_prepare = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let secrets_before_prepare = secret_calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(gets_before_prepare, 1);
    assert_eq!(secrets_before_prepare, 0);

    let claim = WorkerClaim {
        worker_id: "worker-test".into(),
        fencing_token: 1,
    };
    let port = prepare(
        ctx,
        &Map::new(),
        MODEL_ID,
        "conv-a",
        "turn-a",
        "attempt-a",
        &claim,
        Arc::clone(&routing_store),
        false,
    )
    .expect("launch port prepared");
    // Critical Wave-2 invariant: `prepare()` does zero RPCs and zero secret fetches.
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst),
        gets_before_prepare,
        "prepare() must reuse prefetched authority without extra model_routing.get RPCs"
    );
    assert_eq!(
        secret_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "prepare() must not decrypt or fetch secrets before spawn_agents is invoked"
    );

    let resolved = port.ensure_routes().expect("lazy swarm routes resolved");
    assert!(
        secret_calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "ensure_routes() resolves secrets on demand when spawn_agents is invoked"
    );
    let (model, targets) = LaunchPort::select_route(resolved, "default");
    assert_eq!(model, MODEL_ID);
    assert_eq!(
        targets.len(),
        2,
        "both authorized sources ride the worker provider"
    );
    let providers: HashSet<&str> = targets.iter().map(|t| t.provider_id.as_str()).collect();
    assert!(
        providers.contains("alpha") && providers.contains("beta"),
        "{providers:?}"
    );

    let witness = DirectModelPriceWitness {
        revision: 1,
        offering: "off-alpha".into(),
        deployment: "dep-alpha".into(),
        model: MODEL_ID.into(),
        provider: "alpha".into(),
        tenant_label: String::new(),
        output_tokens: 4096,
        margin: 0.0,
    };
    let bound = bound_targets(ctx, &witness).expect("bound witness routes");
    assert_eq!(bound.len(), 2, "worker-queue witness path also fails over");
    assert_eq!(
        bound[0].provider_id, "alpha",
        "the bound witness stays first"
    );
    assert!(bound.iter().any(|t| t.provider_id == "beta"));
}

#[test]
fn external_subagent_candidates_preserve_explicit_model_and_dedup_tail() {
    assert_eq!(
        external_subagent_candidates(
            "opencode/explicit-free",
            &[
                "opencode/explicit-free".into(),
                " opencode/second-free ".into(),
                "opencode/second-free".into(),
                "".into(),
            ],
        ),
        vec![
            "opencode/explicit-free".to_owned(),
            "opencode/second-free".to_owned()
        ]
    );
    assert_eq!(
        external_subagent_candidates("gemini-4-neon-high", &[]),
        vec!["gemini-4-neon-high".to_owned()],
        "explicit non-free CLI model stays first when no fallback is supplied"
    );
}
