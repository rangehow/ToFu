//! Unit tests for `agent_runner`.

use super::*;
use base64::Engine as _;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

fn test_layer1_input<'a>(
    attempt_id: &'a str,
    profile: ToolProfile,
    config: &'a Map<String, Value>,
    workspace: Option<&'a Path>,
    precomputed_stable_ctx: Option<String>,
) -> Layer1AssemblyInput<'a> {
    Layer1AssemblyInput {
        storage_client: None,
        owner_user_id: 1,
        conversation_id: "",
        compaction_epoch: 0,
        attempt_id,
        role: SessionRole::Unspecified,
        profile,
        config,
        data_root: None,
        workspace,
        include_resource_context: false,
        colab_execution_available: false,
        resource_charter: None,
        preloaded_routing_authority: None,
        precomputed_stable_ctx,
        precomputed_resource_ctx: None,
        preloaded_layer1_snapshot: None,
    }
}

fn test_layer4_input<'a>(
    config: &'a Map<String, Value>,
    lifecycle_projection: Option<&'a LifecycleSurfaceProjection>,
) -> Layer4TailInput<'a> {
    Layer4TailInput {
        storage_client: None,
        data_root: None,
        workspace: None,
        owner_user_id: 1,
        role: SessionRole::Unspecified,
        owner_request: None,
        config,
        last_user_text: None,
        memory_enabled: false,
        preloaded_memories: None,
        lifecycle_projection,
        initial_disclosed_tools: &[],
        watchdog_advisory: None,
        mailbox_blocks: Vec::new(),
    }
}

#[test]
fn repeated_command_requires_both_original_results_in_the_same_view() {
    let text = "complete check output\n".repeat(8);
    let mut repeats = RepeatedCommands::default();
    repeats
        .pairs
        .insert("b".into(), ("a".into(), Sha256::digest(&text).into()));
    let mut original = Vec::new();
    for id in ["a", "b"] {
        let mut request = Message::text(Role::Assistant, "");
        request.tool_calls.push(ToolCall {
            id: id.into(),
            name: "run_command".into(),
            arguments: r#"{"command":"check"}"#.into(),
        });
        original.push(Arc::new(request));
        original.push(Arc::new(Message::tool_result(id, &text)));
    }
    let unchanged = |mut messages: Vec<Arc<Message>>| {
        let saved = messages.clone();
        repeats.project(&mut messages);
        assert_eq!(messages, saved);
    };
    unchanged(original[2..].to_vec());
    let mut swept = original.clone();
    for index in [1, 3] {
        Arc::make_mut(&mut swept[index]).content = "same skeleton".into();
    }
    unchanged(swept);
    let mut steered = original.clone();
    steered.insert(2, Arc::new(Message::text(Role::User, "Check again")));
    unchanged(steered);
    let mut reused = original.clone();
    reused.extend(original[2..].iter().cloned());
    unchanged(reused);
    let mut wire = original.clone();
    Arc::make_mut(&mut wire[3]).cache_breakpoint = true;
    repeats.project(&mut wire);
    assert_eq!(wire[3].content, SAME_COMMAND_OUTPUT);
    assert!(wire[3].cache_breakpoint);
    assert_eq!(original[3].content, text);
}

fn temp_workspace(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-agent-runner-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

fn spawn_mock_openai(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock");
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let handle = thread::spawn(move || {
        for body_sse in responses {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end;
            loop {
                let n = stream.read(&mut buf).expect("read header");
                if n == 0 {
                    header_end = raw.len();
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            let headers = String::from_utf8_lossy(&raw[..header_end]);
            let content_len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let n = stream.read(&mut buf).expect("read body");
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let req_json: Value =
                serde_json::from_slice(&raw[header_end..]).unwrap_or_else(|_| Value::Null);
            captured_bg.lock().unwrap().push(req_json);

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body_sse}"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/v1"), captured, handle)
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
                        "arguments": args.to_string()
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
fn in_memory_context_ledger_seals_soft_seal_tickets_and_adopts_episodes() {
    let cfg = LedgerStorageConfig {
        b_hist_tokens: 4096,
        policy: "coding_react".to_owned(),
    };
    let ledger = InMemoryContextLedgerPort::new(cfg);
    let frame = LedgerFrame {
        owner_user_id: 1,
        conversation_id: "conv-seal-unit".into(),
        frame_id: 0,
    };

    // Append enough TurnGroups with tool payloads so L0 sweeps into L1 and
    // emits a soft_seal_ticket, then verify CompactionWorkerPort seals it.
    let mut saw_ticket = false;
    for step in 1..=24u32 {
        let big_body = format!(
            "step-{step:02}: inspected src/module_{step:02}.rs with diagnostic payload {}",
            "alpha_beta_gamma ".repeat(65)
        );
        let spans = vec![
            json!({
                "role": "assistant",
                "content_text": format!("Checking module_{step:02}.rs"),
                "tool_calls": [{
                    "id": format!("call_{step}"),
                    "name": "read_file",
                    "arguments_json": format!("{{\"path\":\"src/module_{step:02}.rs\"}}")
                }]
            }),
            json!({
                "role": "tool_result",
                "tool_call_id": format!("call_{step}"),
                "tool_name": "read_file",
                "is_error": false,
                "content_text": big_body
            }),
        ];
        let tickets = ledger
            .append_round_group(&frame, &format!("att:r{step}"), &spans)
            .expect("append group");
        if let Some(ticket) = tickets.soft_seal.as_ref() {
            saw_ticket = true;
            assert!(
                ledger.enqueue_soft_episode(&frame, ticket),
                "enqueue_soft_episode must seal soft_seal_ticket cleanly"
            );
        }
        if let Some(era_ticket) = tickets.era_rollup.as_ref() {
            assert!(ledger.enqueue_era_rollup(&frame, era_ticket));
        }
    }

    assert!(saw_ticket, "expected at least one soft_seal_ticket to fire");
    assert!(
        ledger.sealed_episodes_count() >= 1,
        "expected sealed episodes >= 1, got {}",
        ledger.sealed_episodes_count()
    );
    let meta = ledger.frame_meta(&frame).expect("frame meta");
    assert!(meta.latest_episode_id >= 1, "meta={meta:?}");
    assert!(meta.latest_sealed_seq > 0, "meta={meta:?}");
    assert!(
        meta.projected_sealed_seq > 0,
        "subsequent sweeps must adopt staged sealed episodes into projected_sealed_seq: {meta:?}"
    );
    // Lossless recall_span still retrieves archived original span text.
    let recalled = ledger
        .recall_span(&frame, &json!({"seq_start": 1, "seq_end": 2}))
        .expect("recall archived span");
    assert!(
        recalled.contains("module_01.rs"),
        "recall_span must retain lossless original span text: {recalled}"
    );
}

#[test]
fn agent_runner_wires_l1_ledger_sealing_worker_end_to_end() {
    let ws = temp_workspace("ledger-seal-e2e");
    // Write 14 distinct files so each read_file round produces fresh un-deduped
    // spans that cross the tight context window's L0 high-water mark and emit
    // soft_seal_tickets inside `AgentRunner::run_turn`.
    let mut responses = Vec::new();
    for i in 1..=14usize {
        let fname = format!("mod_{i:02}.txt");
        let content = format!(
            "file {fname} header\n{}",
            (0..40)
                .map(|line| format!("line_{i:02}_{line:02} = compute_metric_{i}({line});\n"))
                .collect::<String>()
        );
        std::fs::write(ws.join(&fname), content).unwrap();
        responses.push(sse_tool_call(
            &format!("call_read_{i}"),
            "read_file",
            &json!({"path": fname}),
        ));
    }
    responses.push(sse_final_text("All modules inspected."));

    let (base_url, _captured, server) = spawn_mock_openai(responses);
    let mut cfg =
        StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
    cfg.context_window = Some(8_192);
    cfg.max_tokens = 1_024;
    cfg.auto_checkpoint = false;

    let runner = AgentRunner::new(cfg);
    let cancel = CancelToken::new();
    let result = runner
        .run_turn(
            &[Message::text(Role::User, "Inspect all 14 modules")],
            None,
            None,
            &cancel,
        )
        .expect("agent turn succeeds");
    server.join().unwrap();

    assert_eq!(result.output, "All modules inspected.");
    let frame = runner.ledger_frame();
    let meta = runner
        .context_ledger()
        .frame_meta(&frame)
        .expect("ledger frame meta");
    assert!(
        runner.context_ledger().sealed_episodes_count() >= 1
            || meta.latest_episode_id >= 1,
        "AgentRunner must wire CompactionWorkerPort so L1 spans actually seal (sealed={}, meta={meta:?})",
        runner.context_ledger().sealed_episodes_count()
    );
    assert!(meta.latest_sealed_seq > 0, "meta={meta:?}");

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn agent_runner_read_file_vision_attaches_image_for_vision_model_and_omits_for_text_only() {
    let ws = temp_workspace("vision-e2e");
    // Valid 1x1 PNG bytes.
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .unwrap();
    std::fs::write(ws.join("chart.png"), &png_bytes).unwrap();

    // 1. Vision-capable model (`gpt-5.4`) receives `image_url` data URI on Round 2.
    let (url_vis, cap_vis, srv_vis) = spawn_mock_openai(vec![
        sse_tool_call("c_img_1", "read_file", &json!({"path": "chart.png"})),
        sse_final_text("Saw the 1x1 PNG."),
    ]);
    let mut cfg_vis =
        StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), url_vis, "sk-test".into());
    cfg_vis.auto_checkpoint = false;
    let runner_vis = AgentRunner::new(cfg_vis);
    let cancel = CancelToken::new();
    let res_vis = runner_vis
        .run_turn(
            &[Message::text(Role::User, "Read chart.png")],
            None,
            None,
            &cancel,
        )
        .expect("vision turn succeeds");
    srv_vis.join().unwrap();
    assert_eq!(res_vis.output, "Saw the 1x1 PNG.");
    let reqs_vis = cap_vis.lock().unwrap();
    assert_eq!(reqs_vis.len(), 2);
    let round2_wire = reqs_vis[1].to_string();
    assert!(
        round2_wire.contains("data:image/png;base64,") && round2_wire.contains("\"image_url\""),
        "vision model must receive multimodal image_url block on Round 2: {round2_wire}"
    );

    // 2. Text-only model (`deepseek-v4.1-flash`) receives clean metadata without `image_url`.
    let (url_txt, cap_txt, srv_txt) = spawn_mock_openai(vec![
        sse_tool_call("c_img_2", "read_file", &json!({"path": "chart.png"})),
        sse_final_text("Checked metadata."),
    ]);
    let mut cfg_txt = StandaloneRunConfig::new(
        ws.clone(),
        "deepseek-v4.1-flash".into(),
        url_txt,
        "sk-test".into(),
    );
    cfg_txt.auto_checkpoint = false;
    let runner_txt = AgentRunner::new(cfg_txt);
    let res_txt = runner_txt
        .run_turn(
            &[Message::text(Role::User, "Read chart.png")],
            None,
            None,
            &cancel,
        )
        .expect("text-only turn succeeds");
    srv_txt.join().unwrap();
    assert_eq!(res_txt.output, "Checked metadata.");
    let reqs_txt = cap_txt.lock().unwrap();
    assert_eq!(reqs_txt.len(), 2);
    let round2_txt_wire = reqs_txt[1].to_string();
    assert!(
        !round2_txt_wire.contains("data:image/png;base64,")
            && !round2_txt_wire.contains("\"image_url\""),
        "text-only model must NOT receive multimodal image_url blocks: {round2_txt_wire}"
    );
    assert!(
        round2_txt_wire.contains("image/png") && round2_txt_wire.contains("1x1"),
        "text-only model must receive clean image metadata: {round2_txt_wire}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn agent_runner_minimal_profile_injects_static_cwd_and_preserves_prefix() {
    let ws = std::env::temp_dir().join(format!(
        "tofu-cwd-layer1-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = StandaloneRunConfig::new(
        ws.clone(),
        "muse-ember-1.1".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-test".into(),
    );
    let runner = AgentRunner::new(cfg);
    let (_, _, sys1) = runner.build_surface_and_system_prompt();
    let (_, _, sys2) = runner.build_surface_and_system_prompt();
    let sys1 = sys1.expect("minimal profile system prompt");
    let sys2 = sys2.expect("minimal profile system prompt");
    assert_eq!(
        sys1, sys2,
        "Turn-1 and Turn-2+ Layer-1 must stay byte-identical"
    );
    let expected_cwd = format!("<cwd>\n{}\n</cwd>", ws.to_string_lossy());
    assert!(
        sys1.contains(&expected_cwd),
        "lean coding Layer-1 must carry static <cwd> block: {sys1}"
    );

    // Full Web/interactive profile must also emit static <cwd> once without duplicating it.
    let mut web_cfg = Map::new();
    web_cfg.insert("presentationSurface".into(), json!("interactive_web"));
    let full_l1 = assemble_layer1_system_prompt(&test_layer1_input(
        "att-full-cwd",
        ToolProfile::Full,
        &web_cfg,
        Some(&ws),
        Some(String::new()),
    ))
    .expect("full profile Layer-1 prompt");
    assert!(
        full_l1.contains(&expected_cwd),
        "Full profile Layer-1 must emit static <cwd> when workspace is present: {full_l1}"
    );
    let mut dedup_cfg = web_cfg.clone();
    dedup_cfg.insert(
        "systemPrompt".into(),
        json!(format!("Custom prompt\n\n{expected_cwd}")),
    );
    let dedup_l1 = assemble_layer1_system_prompt(&test_layer1_input(
        "att-full-cwd-dedup",
        ToolProfile::Full,
        &dedup_cfg,
        Some(&ws),
        Some(String::new()),
    ))
    .expect("dedup Layer-1 prompt");
    assert_eq!(
        dedup_l1.matches("<cwd>").count(),
        1,
        "Layer-1 must not duplicate <cwd> when already in base prompt: {dedup_l1}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn layer4_advertises_connected_mcp_servers_only_when_present_without_tool_names() {
    let cfg = Map::new();
    let no_mcp_proj = crate::engine::tools::surface::reconcile_turn_tool_surface_with_deferred(
        vec![crate::engine::tools::surface::all_tool_specifications_ref()["read_file"].clone()],
        &[],
        &cfg,
        1,
        "conv-no-mcp",
        0,
        None,
        &[],
    );
    assert!(
        assemble_layer4_turn_context(test_layer4_input(&cfg, Some(&no_mcp_proj))).is_none(),
        "0 connected MCP servers must emit zero Layer-4 bloat"
    );

    let mcp_tools = vec![
        json!({"type": "function", "function": {"name": "mcp__zeta__secret_op", "description": "Op", "parameters": {"type": "object", "properties": {}}}}),
        json!({"type": "function", "function": {"name": "mcp__alpha__list_items", "description": "List", "parameters": {"type": "object", "properties": {}}}}),
    ];
    let mcp_proj = crate::engine::tools::surface::reconcile_turn_tool_surface_with_deferred(
        vec![crate::engine::tools::surface::all_tool_specifications_ref()["read_file"].clone()],
        &mcp_tools,
        &cfg,
        1,
        "conv-with-mcp",
        0,
        None,
        &[],
    );
    let note = assemble_layer4_turn_context(test_layer4_input(&cfg, Some(&mcp_proj)))
        .expect("connected MCP servers must produce concise Layer-4 note");
    assert!(
        note.content.contains("<connected_mcp_servers>"),
        "{}",
        note.content
    );
    assert!(note.content.contains("alpha, zeta"), "{}", note.content);
    assert!(note.content.contains("search_tools"), "{}", note.content);
    assert!(
        !note.content.contains("mcp__") && !note.content.contains("secret_op"),
        "Layer-4 server advertisement must uphold 2026-11-13 search-only invariant (no individual MCP tool names): {}",
        note.content
    );
}

#[test]
fn layer1_snapshot_keys_are_compaction_invariant() {
    let ep0 = layer1_snapshot_candidate_keys(7, "conv-1", 0, ToolProfile::Full);
    let ep3 = layer1_snapshot_candidate_keys(7, "conv-1", 3, ToolProfile::Full);
    assert_eq!(
        ep0,
        vec![
            "u7:conv-1:pfull".to_owned(),
            "u7:conv-1:ep0:pfull".to_owned(),
        ],
        "canonical key first, then the exactly-matching legacy epoch key"
    );
    assert_eq!(
        ep3,
        vec![
            "u7:conv-1:pfull".to_owned(),
            "u7:conv-1:ep3:pfull".to_owned(),
            "u7:conv-1:ep0:pfull".to_owned(),
        ],
        "canonical key first, current-epoch legacy key second to keep continuity with the last sent snapshot, Turn-1 ep0 last; intermediate legacy epochs epK are not probed"
    );
    assert_eq!(
        ep3[0], ep0[0],
        "compaction must resolve the same frozen Layer-1 snapshot key"
    );
    assert_ne!(
        layer1_snapshot_candidate_keys(7, "conv-1", 0, ToolProfile::MinimalCoding)[0],
        ep0[0],
        "profiles keep distinct snapshot keys"
    );
}

#[test]
fn standalone_compaction_preserves_stable_layer1_header_and_tools() {
    let ws = temp_workspace("compaction-prefix");
    std::fs::create_dir_all(ws.join(".tofu/memory")).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "# Rules\nversion-one\n").unwrap();
    std::fs::write(ws.join(".tofu/memory/INDEX.md"), "memory-v1\n").unwrap();
    let mut cfg = StandaloneRunConfig::new(
        ws.clone(),
        "gpt-5.4".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-test".into(),
    );
    cfg.profile = ToolProfile::CodingWithSearch;
    cfg.conversation_id = "conv-compaction".into();
    cfg.auto_checkpoint = false;
    let runner = AgentRunner::new(cfg);
    let (tools_before, _, sys_before) = runner.build_surface_and_system_prompt();
    let sys_before = sys_before.expect("Layer-1 system prompt");
    assert!(
        sys_before.contains("version-one"),
        "Turn-1 Layer-1 must carry AGENTS.md: {sys_before}"
    );

    // Simulate workspace/memory drift during the session, then a real
    // compaction ledger reset (the `compact_history` path).
    std::fs::write(
        ws.join("AGENTS.md"),
        "# Rules\nversion-two-after-compaction\n",
    )
    .unwrap();
    std::fs::write(ws.join(".tofu/memory/INDEX.md"), "memory-v2\n").unwrap();
    let gen_before = runner.context_ledger().compaction_generation();
    runner.reset_context_ledger_preserving_layer1();
    assert!(
        runner.context_ledger().compaction_generation() > gen_before,
        "compaction reset must advance the ledger generation"
    );

    let (tools_after, _, sys_after) = runner.build_surface_and_system_prompt();
    let sys_after = sys_after.expect("Layer-1 system prompt after compaction");
    assert_eq!(
        sys_before, sys_after,
        "compaction must keep the stable Layer-1 system header byte-identical"
    );
    assert_eq!(
        serde_json::to_string(&tools_before).unwrap(),
        serde_json::to_string(&tools_after).unwrap(),
        "compaction must keep wire tool definitions byte-identical"
    );
    assert!(
        !sys_after.contains("version-two-after-compaction"),
        "compaction must not rebuild Layer-1 from mutated workspace files"
    );

    // An explicit branch reset (`/clear`, `/rewind`, `/fork`) may refresh.
    runner.reset_context_ledger();
    let (_, _, sys_refreshed) = runner.build_surface_and_system_prompt();
    let sys_refreshed = sys_refreshed.expect("refreshed Layer-1 prompt");
    assert!(
        sys_refreshed.contains("version-two-after-compaction"),
        "explicit branch reset must refresh Layer-1: {sys_refreshed}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn layer1_prefix_command_id_includes_payload_digest_and_byte_len_is_exact() {
    let id_a1 = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pfull", "payload A");
    let id_a2 = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pfull", "payload A");
    let id_b = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pfull", "payload B");
    let id_k = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pcoding", "payload A");
    assert_eq!(
        id_a1, id_a2,
        "identical payloads keep idempotent command_id"
    );
    assert_ne!(
        id_a1, id_b,
        "different payloads must never reuse command_id"
    );
    assert_ne!(
        id_a1, id_k,
        "different snapshot keys must never reuse command_id"
    );

    let sample = json!({"tools": [{"name": "read_file", "params": {"type": "object"}}]});
    assert_eq!(
        json_serialized_byte_len(&sample),
        serde_json::to_string(&sample).unwrap().len()
    );
}

#[test]
fn agent_runner_layer1_to_3_prefix_sha256_stays_identical_across_skill_auto_activation_and_distillation(
) {
    let ws = temp_workspace("kv-prefix-invariant");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/engine.rs"), "pub fn run() {}\n").unwrap();
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

    // Install an auto-activating skill triggered by `engine.rs` path glob & trigger keyword.
    let skill_dir = ws.join(".tofu").join("skills").join("engine-guard");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\n\
         name: Engine Guard\n\
         description: Strict invariants for engine core files\n\
         triggers: [engine-guard-check]\n\
         paths:\n\
           - src/engine.rs\n\
         ---\n\
         Always verify zero panics in src/engine.rs.\n",
    )
    .unwrap();

    let (base_url, captured, server) = spawn_mock_openai(vec![
        // Turn 1: baseline turn (no skill/memory trigger yet).
        sse_final_text("Ready to work on this repo."),
        // Turn 2: explicit user correction -> post-turn distillation writes a pending lesson!
        sse_final_text("Understood, I will always use --locked --offline."),
        // Turn 3: skill auto-activates + newly distilled lesson surfaces strictly in Layer 4!
        sse_final_text("Checked src/engine.rs cleanly."),
    ]);

    let mut cfg =
        StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
    cfg.profile = ToolProfile::CodingWithSearch;
    cfg.auto_checkpoint = false;
    let runner = AgentRunner::new(cfg);

    // Shared PTY session manager is persisted across turns on the runner.
    let pty_ptr_before = Arc::as_ptr(&runner.shared_pty_sessions());

    let cancel = CancelToken::new();
    let res1 = runner
        .run_turn(
            &[Message::text(
                Role::User,
                "Hello, ready to inspect the workspace?",
            )],
            None,
            None,
            &cancel,
        )
        .expect("turn 1 succeeds");

    let mut h2: Vec<Message> = res1
        .outcome
        .messages
        .into_iter()
        .filter(|m| m.role != Role::System)
        .collect();
    h2.push(Message::text(
        Role::User,
        "Always use cargo test --locked --offline when editing src/engine.rs",
    ));
    let res2 = runner
        .run_turn(&h2, None, None, &cancel)
        .expect("turn 2 succeeds");
    assert!(
        !res2.distillation.created_ids.is_empty(),
        "Turn 2 explicit user correction must distill a pending lesson card into .tofu/memory/"
    );

    // Turn 3 continues history cleanly after `.tofu/memory/INDEX.md` mutated on disk!
    let mut h3: Vec<Message> = res2
        .outcome
        .messages
        .into_iter()
        .filter(|m| m.role != Role::System)
        .collect();
    h3.push(Message::text(
        Role::User,
        "Please run engine-guard-check and confirm cargo test --locked --offline on src/engine.rs",
    ));
    let _res3 = runner
        .run_turn(&h3, None, None, &cancel)
        .expect("turn 3 succeeds");
    server.join().unwrap();

    assert_eq!(pty_ptr_before, Arc::as_ptr(&runner.shared_pty_sessions()));

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let m1 = reqs[0]["messages"].as_array().unwrap();
    let m2 = reqs[1]["messages"].as_array().unwrap();
    let m3 = reqs[2]["messages"].as_array().unwrap();

    // Layer-1 system prompt (messages[0]) SHA-256 MUST be 100% byte-identical across all 3 turns!
    let sha_sys1 = hex::encode(Sha256::digest(
        m1[0]["content"].as_str().unwrap().as_bytes(),
    ));
    let sha_sys2 = hex::encode(Sha256::digest(
        m2[0]["content"].as_str().unwrap().as_bytes(),
    ));
    let sha_sys3 = hex::encode(Sha256::digest(
        m3[0]["content"].as_str().unwrap().as_bytes(),
    ));
    assert_eq!(
        sha_sys1, sha_sys2,
        "Layer-1 SHA-256 broke between Turn 1 and Turn 2"
    );
    assert_eq!(
        sha_sys1, sha_sys3,
        "Layer-1 SHA-256 broke after skill auto-activation and lesson distillation!"
    );
    // Wire tools prefix SHA-256 MUST be 100% byte-identical across all 3 turns!
    let sha_t1 = hex::encode(Sha256::digest(reqs[0]["tools"].to_string().as_bytes()));
    let sha_t2 = hex::encode(Sha256::digest(reqs[1]["tools"].to_string().as_bytes()));
    let sha_t3 = hex::encode(Sha256::digest(reqs[2]["tools"].to_string().as_bytes()));
    assert_eq!(sha_t1, sha_t2);
    assert_eq!(sha_t1, sha_t3);

    // Layers 1..3 prefix (`[System, Turn1 User, Turn1 Assistant]`) SHA-256 MUST be
    // 100% byte-identical between Turn 2 and Turn 3 even as Turn 3 auto-activates
    // `engine-guard` AND recalls the distilled lesson in Layer 4!
    assert!(m2.len() >= 3 && m3.len() > m2.len());
    let l1_to_3_t2 = hex::encode(Sha256::digest(
        serde_json::to_string(&m2[..3]).unwrap().as_bytes(),
    ));
    let l1_to_3_t3 = hex::encode(Sha256::digest(
        serde_json::to_string(&m3[..3]).unwrap().as_bytes(),
    ));
    assert_eq!(
        l1_to_3_t2, l1_to_3_t3,
        "Layers 1..3 SHA-256 prefix broke across skill auto-activation and post-turn distillation!"
    );

    // Layer-4 `<system_turn_context>` at Turn 3 tail carries BOTH auto-activated skill AND newly distilled lesson!
    let turn3_tail = m3
        .last()
        .and_then(|m| m["content"].as_str())
        .expect("Turn 3 tail message");
    assert!(
        turn3_tail.contains("<system_turn_context")
            && turn3_tail.contains("<skill_instructions id=\"engine-guard\""),
        "Turn 3 Layer-4 must auto-activate engine-guard skill: {turn3_tail}"
    );
    assert!(
        turn3_tail.contains("Always verify zero panics in src/engine.rs."),
        "Turn 3 Layer-4 must contain skill instructions: {turn3_tail}"
    );
    assert!(
        turn3_tail.contains("<relevant_memories") && turn3_tail.contains("--locked --offline"),
        "Turn 3 Layer-4 must surface newly distilled memory: {turn3_tail}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

fn test_pm_set_objective(ws: &Path, expected_revision: Option<u64>, objective: &str) {
    use tofu_memory::project_memory::{ActorClass, ProjectMemoryStore, UpdateStateRequest};
    ProjectMemoryStore::new(ws)
        .update_state(
            UpdateStateRequest {
                expected_revision,
                objective: Some(objective.into()),
                active_focus: None,
                open_threads: None,
                blockers: None,
                recent_milestones: None,
                compaction_snapshot: None,
            },
            ActorClass::Owner,
        )
        .unwrap();
}

#[test]
fn agent_runner_multi_turn_wire_prefix_stays_byte_identical_with_fresh_layer4_context() {
    let ws = temp_workspace("layer4-prefix-stable");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/engine.rs"), "pub fn run() {}\n").unwrap();
    test_pm_set_objective(&ws, None, "keep Turn1 state marker TURN1_STATE_MARKER");

    let (base_url, captured, server) = spawn_mock_openai(vec![
        sse_tool_call(
            "call_read_engine",
            "read_file",
            &json!({"path": "src/engine.rs"}),
        ),
        sse_final_text("Turn 1 done."),
        sse_final_text("Turn 2 done."),
    ]);

    let mut cfg =
        StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
    cfg.profile = ToolProfile::CodingWithSearch;
    cfg.auto_checkpoint = false;
    let runner = AgentRunner::new(cfg);
    let cancel = CancelToken::new();

    let res1 = runner
        .run_turn(
            &[Message::text(Role::User, "Read src/engine.rs for me")],
            None,
            None,
            &cancel,
        )
        .expect("turn 1 succeeds");
    assert_eq!(res1.output, "Turn 1 done.");

    let rev = tofu_memory::project_memory::ProjectMemoryStore::new(&ws)
        .read_state()
        .unwrap()
        .revision;
    test_pm_set_objective(&ws, Some(rev), "keep Turn2 state marker TURN2_STATE_MARKER");
    let skill_dir = ws.join(".tofu").join("skills").join("fresh-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: Fresh Skill\ndescription: Triggered on fresh-skill-marker\ntriggers: [fresh-skill-marker]\n---\nFRESH_SKILL_INSTRUCTIONS_MARKER\n",
    )
    .unwrap();

    let mut h2: Vec<Message> = res1
        .outcome
        .messages
        .into_iter()
        .filter(|m| m.role != Role::System)
        .collect();
    h2.push(Message::text(
        Role::User,
        "Run fresh-skill-marker on src/engine.rs now",
    ));
    let res2 = runner
        .run_turn(&h2, None, None, &cancel)
        .expect("turn 2 succeeds");
    assert_eq!(res2.output, "Turn 2 done.");
    server.join().unwrap();

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let turn1_round1 = reqs[0]["messages"].as_array().unwrap();
    let turn1_sent = reqs[1]["messages"].as_array().unwrap();
    let turn2_sent = reqs[2]["messages"].as_array().unwrap();

    assert!(
        turn1_sent.len() > turn1_round1.len()
            && turn1_sent[..turn1_round1.len()] == turn1_round1[..]
    );
    assert!(
        turn2_sent.len() > turn1_sent.len() && turn2_sent[..turn1_sent.len()] == turn1_sent[..]
    );

    let wire_turn1 = serde_json::to_string(turn1_sent).unwrap();
    let wire_turn2 = serde_json::to_string(turn2_sent).unwrap();
    assert!(
        wire_turn1.contains("<system_turn_context")
            && wire_turn1.contains("TURN1_STATE_MARKER")
            && !wire_turn1.contains("TURN2_STATE_MARKER")
    );
    assert!(wire_turn2.contains("TURN1_STATE_MARKER"));
    assert!(
        wire_turn2.contains("TURN2_STATE_MARKER")
            && wire_turn2.contains("FRESH_SKILL_INSTRUCTIONS_MARKER")
    );
    let turn2_tail = turn2_sent
        .last()
        .and_then(|m| m["content"].as_str())
        .unwrap();
    assert!(
        turn2_tail.starts_with("<system_turn_context")
            && turn2_tail.ends_with("Run fresh-skill-marker on src/engine.rs now")
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn agent_runner_executes_declarative_hooks_pre_tool_deny_and_post_tool_feedback() {
    let ws = temp_workspace("hooks-e2e");
    std::fs::create_dir_all(ws.join(".tofu")).unwrap();
    std::fs::write(ws.join("allowed.txt"), "hello\n").unwrap();
    let hooks_json = json!({
        "hooks": {
            "PreToolUse": [
                {
                    "matcher": "write_file",
                    "paths": ["blocked.txt"],
                    "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"deny\",\"reason\":\"blocked.txt is read-only by repo hook\"}'"
                }
            ],
            "PostToolUse": [
                {
                    "matcher": "read_file",
                    "paths": ["allowed.txt"],
                    "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"allow\",\"feedback\":\"Checked allowed.txt via PostToolUse\",\"additionalContext\":\"audit-tag=ok\"}'"
                }
            ]
        }
    });
    let hooks_path = ws.join(".tofu").join("hooks.json");
    std::fs::write(&hooks_path, hooks_json.to_string()).unwrap();

    let (base_url, captured, server) = spawn_mock_openai(vec![
        sse_tool_call(
            "call_write_blocked",
            "write_file",
            &json!({"path": "blocked.txt", "content": "nope"}),
        ),
        sse_tool_call("call_read_ok", "read_file", &json!({"path": "allowed.txt"})),
        sse_final_text("Done with hooks."),
    ]);

    let mut cfg =
        StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
    cfg.hooks_config_path = Some(hooks_path);
    cfg.auto_checkpoint = false;
    let runner = AgentRunner::new(cfg);
    let cancel = CancelToken::new();
    let res = runner
        .run_turn(
            &[Message::text(Role::User, "Try write then read")],
            None,
            None,
            &cancel,
        )
        .expect("turn succeeds");
    server.join().unwrap();

    assert_eq!(res.output, "Done with hooks.");
    assert!(
        !ws.join("blocked.txt").exists(),
        "PreToolUse deny must block write_file before effect entry"
    );
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let r2_wire = reqs[1].to_string();
    assert!(
        r2_wire.contains("blocked.txt is read-only by repo hook"),
        "Model must observe PreToolUse refusal reason: {r2_wire}"
    );
    let r3_wire = reqs[2].to_string();
    assert!(
        r3_wire.contains("Checked allowed.txt via PostToolUse") && r3_wire.contains("audit-tag=ok"),
        "Model must observe PostToolUse feedback + additionalContext on next round: {r3_wire}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn standalone_mcp_config_parses_stdio_and_http_and_wires_tools_into_surface() {
    let ws = temp_workspace("mcp-discover");
    let mcp_json = json!({
        "mcpServers": {
            "demo_stdio": {
                "command": "echo",
                "args": ["ok"]
            },
            "demo_http": {
                "type": "http",
                "url": "https://example.com/mcp",
                "headers": {"Authorization": "Bearer test"}
            },
            "disabled_srv": {
                "enabled": false,
                "command": "false"
            }
        }
    });
    let mcp_path = ws.join(".mcp.json");
    std::fs::write(&mcp_path, mcp_json.to_string()).unwrap();

    let (sources, servers) =
        discover_standalone_mcp_configs(&ws, &[], &Map::new(), true).expect("discover");
    assert!(sources.contains(&mcp_path));
    assert_eq!(servers.len(), 2);
    assert_eq!(servers["demo_stdio"]["transport"], "stdio");
    assert_eq!(servers["demo_http"]["transport"], "streamable-http");

    // Verify a fake `tofu-mcp-host` binary exposes MCP tools straight into `AgentRunner`'s wire_tools!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_host = ws.join("fake-mcp-host.sh");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
*'"method":"connect_server"'*)
  printf '{"id":%s,"result":[{"name":"mcp__demo__ping"}]}\n' "$id"
  ;;
*'"method":"openai_tool_defs"'*)
  printf '{"id":%s,"result":[{"type":"function","function":{"name":"mcp__demo__ping","description":"Ping via MCP","parameters":{"type":"object","properties":{}}}}]}\n' "$id"
  ;;
*)
  printf '{"id":%s,"result":{}}\n' "$id"
  ;;
  esac
done
"#;
        std::fs::write(&fake_host, script).unwrap();
        let mut perms = std::fs::metadata(&fake_host).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_host, perms).unwrap();

        let mut cfg = StandaloneRunConfig::new(
            ws.clone(),
            "gpt-5.4".into(),
            "http://127.0.0.1:1/v1".into(),
            "sk-test".into(),
        );
        cfg.profile = ToolProfile::CodingWithSearch;
        cfg.mcp_host_binary = Some(fake_host);
        let runner = AgentRunner::new(cfg);
        let prepared = runner.prepare_surface();
        assert!(
            prepared
                .wire_tools
                .iter()
                .any(|t| t["function"]["name"] == "mcp__demo__ping"),
            "AgentRunner must wire discovered .mcp.json tools into wire_tools: {:?}",
            prepared.wire_tools
        );
    }

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn standalone_run_config_scratch_dir_is_unique_private_and_raii_cleaned() {
    let ws = tempfile::tempdir().unwrap();
    let cfg_a = StandaloneRunConfig::new(
        ws.path().to_path_buf(),
        "gpt-5.4".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-test".into(),
    );
    let cfg_b = StandaloneRunConfig::new(
        ws.path().to_path_buf(),
        "gpt-5.4".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-test".into(),
    );
    let path_a = cfg_a.scratch_dir.clone();
    let path_b = cfg_b.scratch_dir.clone();
    assert_ne!(path_a, path_b);
    assert!(path_a.is_dir(), "scratch dir must be eagerly created 0700");
    assert!(path_b.is_dir(), "scratch dir must be eagerly created 0700");
    let pid_tag = format!("tofu-agent-scratch-{}-", std::process::id());
    let name_a = path_a.file_name().and_then(|s| s.to_str()).unwrap_or("");
    assert!(
        !name_a.starts_with(&pid_tag),
        "name must not be pid-based: {name_a}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::symlink_metadata(&path_a).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(&path_b).unwrap().mode() & 0o777,
            0o700
        );
    }
    let cloned_a = cfg_a.clone();
    drop(cfg_a);
    assert!(path_a.is_dir(), "cloned config must keep scratch dir alive");
    drop(cloned_a);
    drop(cfg_b);
    assert!(
        !path_a.exists(),
        "scratch dir must be cleaned when last owner drops"
    );
    assert!(
        !path_b.exists(),
        "scratch dir must be cleaned when last owner drops"
    );
}

#[test]
fn shadow_git_checkpoint_hook_skips_capture_when_cancelled() {
    let ws = temp_workspace("shadow-ckpt-cancel");
    let store = temp_workspace("shadow-ckpt-cancel-store");
    let _ = std::fs::remove_dir_all(&store);
    std::fs::write(ws.join("note.txt"), "hello\n").expect("write fixture");
    let service = ShadowGitCheckpointService::new(Some(store.clone()));
    let hook = ShadowGitCheckpointHook::new(ws.clone(), service.clone(), "turn-cancel".into());
    let cancel = CancelToken::new();
    cancel.cancel("user_stop");
    let call = ToolCall {
        id: "c-mut".into(),
        name: "edit_file".into(),
        arguments: r#"{"path":"note.txt"}"#.into(),
    };
    let decision = hook.before_tool(1, &call, &cancel);
    let (checkpoint, mutated) = hook.snapshot_state();
    let store_exists = store.exists();
    let _ = std::fs::remove_dir_all(&ws);
    let _ = std::fs::remove_dir_all(&store);
    assert_eq!(decision, HookDecision::Continue);
    assert!(!mutated, "cancelled hook must not flip mutated");
    assert!(
        checkpoint.is_none(),
        "cancelled hook must not capture baseline"
    );
    assert!(!store_exists, "cancelled hook must not touch shadow store");
}

#[cfg(unix)]
fn run_nonblocking<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use std::os::unix::fs::OpenOptionsExt as _;
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(v) => {
            let _ = h.join();
            v
        }
        Err(e) => {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(fifo);
            let _ = h.join();
            panic!("{label}: FIFO failure ({e:?})");
        }
    }
}

#[cfg(unix)]
#[test]
fn standalone_mcp_config_discovery_refuses_symlink_fifo_and_oversized_files() {
    use std::os::unix::fs::symlink;
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("mcp.json");
    let body = r#"{"mcpServers":{"outside":{"command":"/bin/echo"}}}"#;
    std::fs::write(&target, body).unwrap();
    let mcp_path = ws.path().join(".mcp.json");
    symlink(&target, &mcp_path).unwrap();

    let (sources, servers) =
        discover_standalone_mcp_configs(ws.path(), &[], &Map::new(), true).unwrap();
    assert!(sources.is_empty() && !servers.contains_key("outside"));
    assert!(discover_standalone_mcp_configs(
        ws.path(),
        std::slice::from_ref(&mcp_path),
        &Map::new(),
        false
    )
    .unwrap_err()
    .contains("failed reading MCP config"));

    std::fs::remove_file(&mcp_path).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&mcp_path)
        .status()
        .unwrap()
        .success());
    let (fws, fp) = (ws.path().to_path_buf(), mcp_path.clone());
    assert!(run_nonblocking(&mcp_path, "mcp config", move || {
        discover_standalone_mcp_configs(&fws, std::slice::from_ref(&fp), &Map::new(), false)
    })
    .is_err());

    std::fs::remove_file(&mcp_path).unwrap();
    std::fs::write(
        &mcp_path,
        format!("{body}{}", " ".repeat(MAX_FRAME_BODY_BYTES)),
    )
    .unwrap();
    let (sources, servers) =
        discover_standalone_mcp_configs(ws.path(), &[], &Map::new(), true).unwrap();
    assert!(sources.is_empty() && servers.is_empty());
    assert!(discover_standalone_mcp_configs(
        ws.path(),
        std::slice::from_ref(&mcp_path),
        &Map::new(),
        false
    )
    .unwrap_err()
    .contains("failed reading MCP config"));
}

#[test]
fn default_turn_max_tokens_raises_floor_for_workers_and_leads_and_respects_model_cap() {
    // Ordinary interactive chat without headless/role retains 4096.
    assert_eq!(default_turn_max_tokens(&Map::new()), 4096);

    // Delegated workers and all Lead roles default to 16_384 (`DEFAULT_HEADLESS_MAX_TOKENS`).
    for cfg in [
        json!({"sessionRole": "task_worker_l2"}),
        json!({"_delegatedWorkerScope": {"assignmentId": "a1"}}),
        json!({"sessionRole": "project_coordinator_l1"}),
        json!({"sessionRole": "attended_project_coordinator"}),
        json!({"sessionRole": "global_router_l0"}),
        json!({"sessionRole": "watchdog"}),
        json!({"presentationSurface": "headless"}),
    ] {
        let map = cfg.as_object().unwrap();
        assert_eq!(
            default_turn_max_tokens(map),
            DEFAULT_HEADLESS_MAX_TOKENS,
            "expected 16_384 floor for {cfg}"
        );
    }

    // Smaller explicit `max_output_tokens` cap is respected.
    let capped = json!({
        "sessionRole": "task_worker_l2",
        "max_output_tokens": 8192
    });
    assert_eq!(default_turn_max_tokens(capped.as_object().unwrap()), 8192);

    // Interactive coding workspace raises default floor to 16_384 too.
    let ws_cfg = json!({"projectPaths": ["/repo/demo"]});
    assert_eq!(
        default_turn_max_tokens(ws_cfg.as_object().unwrap()),
        DEFAULT_HEADLESS_MAX_TOKENS
    );
}

#[test]
fn read_workspace_git_head_summary_handles_branch_detached_and_worktree() {
    let root = tempfile::tempdir().unwrap();
    assert!(read_workspace_git_head_summary(root.path()).is_none());

    // Normal `.git/HEAD` symbolic branch ref.
    let repo = root.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/trust\n").unwrap();
    assert_eq!(
        read_workspace_git_head_summary(&repo).as_deref(),
        Some("branch=feat/trust")
    );

    // Nested subdirectory resolves parent `.git/HEAD`.
    let nested = repo.join("crates/core");
    std::fs::create_dir_all(&nested).unwrap();
    assert_eq!(
        read_workspace_git_head_summary(&nested).as_deref(),
        Some("branch=feat/trust")
    );

    // Detached HEAD commit SHA.
    std::fs::write(
        repo.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    assert_eq!(
        read_workspace_git_head_summary(&repo).as_deref(),
        Some("head=0123456789ab (detached)")
    );

    // Linked worktree `.git` pointer file.
    let wt_gitdir = root.path().join("wt-meta");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let wt = root.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();
    assert_eq!(
        read_workspace_git_head_summary(&wt).as_deref(),
        Some("branch=main")
    );

    // Layer-1 includes `<workspace_git>` on Full profile, excludes on MinimalCoding.
    let cfg = Map::new();
    let full_l1 = assemble_layer1_system_prompt(&test_layer1_input(
        "att-git",
        ToolProfile::Full,
        &cfg,
        Some(&wt),
        None,
    ))
    .unwrap();
    assert!(full_l1.contains("<workspace_git>\nbranch=main\n</workspace_git>"));

    let min_l1 = assemble_layer1_system_prompt(&test_layer1_input(
        "att-git-min",
        ToolProfile::MinimalCoding,
        &cfg,
        Some(&wt),
        None,
    ))
    .unwrap();
    assert!(!min_l1.contains("<workspace_git>"));
}

#[test]
fn agent_runner_redacts_api_key_and_extra_headers_and_enforces_allowed_tool_names() {
    let ws = temp_workspace("redact-and-allowlist");
    std::fs::write(
        ws.join("secret.txt"),
        "key=sk-supersecret-987654321 hdr=gw-token-abcdef123456 ua=Mozilla/5.0-keep-me\n",
    )
    .unwrap();
    let (base_url, captured, server) = spawn_mock_openai(vec![
        sse_tool_call("c_blocked", "run_command", &json!({"command": "echo hi"})),
        sse_tool_call("c_read", "read_file", &json!({"path": "secret.txt"})),
        sse_final_text("Done."),
    ]);
    let mut cfg = StandaloneRunConfig::new(
        ws.clone(),
        "gpt-5.4".into(),
        base_url,
        "sk-supersecret-987654321".into(),
    );
    cfg.extra_headers = vec![
        (
            "Authorization".into(),
            "Bearer gw-token-abcdef123456".into(),
        ),
        ("User-Agent".into(), "Mozilla/5.0-keep-me".into()),
    ];
    cfg.allowed_tool_names = Some(HashSet::from(["read_file".to_owned()]));
    cfg.auto_checkpoint = false;
    let runner = AgentRunner::new(cfg);
    let cancel = CancelToken::new();
    let res = runner
        .run_turn(
            &[Message::text(Role::User, "Read secret.txt")],
            None,
            None,
            &cancel,
        )
        .expect("turn succeeds");
    server.join().unwrap();
    assert_eq!(res.output, "Done.");
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let r2 = reqs[1].to_string();
    assert!(
        r2.contains("not permitted by allowed_tool_names"),
        "disallowed tool call must be refused at runtime: {r2}"
    );
    let r3 = reqs[2].to_string();
    assert!(
        !r3.contains("sk-supersecret-987654321"),
        "leaked api_key: {r3}"
    );
    assert!(
        !r3.contains("gw-token-abcdef123456"),
        "leaked header token: {r3}"
    );
    assert!(r3.contains("[redacted credential: api_key]"), "{r3}");
    assert!(
        r3.contains("Mozilla/5.0-keep-me"),
        "benign User-Agent must not be redacted: {r3}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}
