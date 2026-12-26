use super::*;
use crate::execution_host::ops::TaskIdentity;
use tofu_storage_client::{ClientConfig, StorageBackend};

#[test]
fn sqlite_backend_attaches_unified_context_ledger() {
    let mut cfg = ClientConfig::new("127.0.0.1", 1, b"0123456789abcdef0123456789abcdef", 7, None);
    cfg.backend = StorageBackend::Sqlite;
    let client = Arc::new(StorageV2Client::new(cfg).unwrap());
    let dir = std::env::temp_dir().join(format!("tofu-sqlite-ledger-gate-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: dir.clone(),
        storage_client: Some(client),
        default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
        default_provider_api_key: Some("k".into()),
        default_protocol: Some("openai".into()),
    });
    let task = StartRequest {
        identity: TaskIdentity {
            owner_user_id: 7,
            task_id: "t1".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
        },
        model: "gpt-4.1".into(),
        fallback_model: None,
        auto_turn_retry_max: 0,
        messages: Vec::new(),
        content: String::new(),
        base_revision: 0,
        context: json!({"frameId": 4}),
    };
    let ports = factory.ports(&task).unwrap();
    assert!(
        ports.ledger.is_some() && ports.compaction.is_some(),
        "SQLite storage backend must attach the unified context ledger"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn provider_transport_is_shared_across_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: dir.path().into(),
        storage_client: None,
        default_provider_base_url: None,
        default_provider_api_key: None,
        default_protocol: None,
    });
    let t1 = factory.shared_provider_transport(7).unwrap();
    let t2 = factory.shared_provider_transport(7).unwrap();
    assert!(
        Arc::ptr_eq(&t1, &t2),
        "provider tasks must share one pooled HttpStreamingTransport"
    );
    assert!(!Arc::ptr_eq(
        &t1,
        &factory.shared_provider_transport(8).unwrap()
    ));
    let other = factory.with_model_routing_config_dir(dir.path().join("other"));
    assert!(!Arc::ptr_eq(
        &t1,
        &other.shared_provider_transport(7).unwrap()
    ));
}

#[test]
fn provider_reconciles_deferred_mcp_tools_into_wire_extras() {
    let dir = std::env::temp_dir().join(format!("tofu-storage-wire-extras-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: dir.clone(),
        storage_client: None,
        default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
        default_provider_api_key: Some("k".into()),
        default_protocol: Some("openai".into()),
    });
    let task = StartRequest {
        identity: TaskIdentity {
            owner_user_id: 7,
            task_id: "t-mcp".into(),
            conversation_id: "conv-mcp".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
        },
        model: "gpt-4.1".into(),
        fallback_model: None,
        auto_turn_retry_max: 0,
        messages: Vec::new(),
        content: String::new(),
        base_revision: 0,
        context: json!({
            "provider": {
                "tools": [
                    {
                        "type": "function",
                        "function": {
                            "name": "mcp__demo__search",
                            "description": "Search demo MCP",
                            "parameters": {"type": "object", "properties": {}}
                        }
                    }
                ]
            }
        }),
    };
    let projection = factory
        .provider_with_projection(&task, true)
        .unwrap()
        .lifecycle_projection;
    let (proj, _) = projection.expect("lifecycle projection attached for non-empty tools");
    assert!(proj.search_gateway_active);
    assert!(proj.wire_extras.contains_key("_executable_tool_catalog"));
    assert!(proj.wire_extras.contains_key("_tool_wire_catalog"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lazy_compaction_summarizer_defers_resolution_and_strips_messages_and_tools() {
    let cfg = ClientConfig::new("127.0.0.1", 1, b"0123456789abcdef0123456789abcdef", 7, None);
    let client = Arc::new(StorageV2Client::new(cfg).unwrap());
    let dir = std::env::temp_dir().join(format!("tofu-lazy-compaction-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: dir.clone(),
        storage_client: Some(Arc::clone(&client)),
        default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
        default_provider_api_key: Some("k".into()),
        default_protocol: Some("openai".into()),
    });
    let task = StartRequest {
        identity: TaskIdentity {
            owner_user_id: 7,
            task_id: "t-lazy".into(),
            conversation_id: "conv-lazy".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
        },
        model: "gpt-4.1".into(),
        fallback_model: Some("gpt-4.1-mini".into()),
        auto_turn_retry_max: 0,
        messages: vec![tofu_core_rs::engine::types::Message::text(
            tofu_core_rs::engine::types::Role::User,
            "large prompt body that must never be cloned into compaction spec",
        )],
        content: "large assistant body".into(),
        base_revision: 0,
        context: json!({
            "provider": {
                "baseUrl": "http://127.0.0.1:1/v1",
                "reasoning": {"effort": "high"},
                "tools": [{"type": "function", "function": {"name": "read_file"}}]
            }
        }),
    };
    let spec = LazyCompactionSpec::capture(&factory, &task, &client);
    assert!(spec.fallback_context["provider"].get("tools").is_none());
    assert!(spec.fallback_context["provider"].get("reasoning").is_none());
    assert_eq!(spec.fallback_context["provider"]["maxTokens"], 2048);

    let lazy = LazyCompactionSummarizer::new(spec);
    // Resolution must remain uninitialized until a compaction ticket runs.
    assert!(lazy.resolved.get().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[test]
fn tool_baseline_command_id_changes_with_payload_or_version_and_is_idempotent() {
    let p1 = json!({
        "namespace": "tool_wire_baseline_v1",
        "key": "u7:conv-1",
        "value": {"tools": ["read_file"], "epoch": 1},
        "expected_version": 0,
    });
    let p1_reordered = json!({
        "expected_version": 0,
        "value": {"epoch": 1, "tools": ["read_file"]},
        "key": "u7:conv-1",
        "namespace": "tool_wire_baseline_v1",
    });
    let p2 = json!({
        "namespace": "tool_wire_baseline_v1",
        "key": "u7:conv-1",
        "value": {"tools": ["read_file", "write_file"], "epoch": 1},
        "expected_version": 0,
    });
    let (_, id_a) = tool_baseline_command_id(7, "att-1", 0, p1.clone());
    let (_, id_a_repeat) = tool_baseline_command_id(7, "att-1", 0, p1_reordered);
    let (_, id_b) = tool_baseline_command_id(7, "att-1", 0, p2);
    let (_, id_v1) = tool_baseline_command_id(7, "att-1", 1, p1.clone());
    let (_, id_owner) = tool_baseline_command_id(8, "att-1", 0, p1.clone());
    let (_, id_other_key) = tool_baseline_command_id(
        7,
        "att-1",
        0,
        json!({
            "namespace": "tool_wire_baseline_v1",
            "key": "u7:conv-2",
            "value": {"tools": ["read_file"], "epoch": 1},
            "expected_version": 0,
        }),
    );
    assert_eq!(id_a, id_a_repeat, "key insertion order must not change id");
    assert!(is_lower_hex_of_len(
        id_a.strip_prefix("tool-baseline:att-1:0:").expect("prefix"),
        16
    ));
    assert_ne!(id_a, id_b);
    assert_ne!(id_a, id_v1);
    assert_ne!(id_a, id_owner);
    assert_ne!(id_a, id_other_key);
    assert_ne!(next_command_nonce(), next_command_nonce());

    // Exact 200 vs 201 byte boundary: "tool-baseline:" (14) + attempt + ":0:" (3) + 16 = 33 + attempt.
    let limit = crate::dispatch_effects::MAX_RECEIPT_COMMAND_ID_BYTES;
    let exact_attempt = "a".repeat(limit - 33);
    let (_, at_200) = tool_baseline_command_id(7, &exact_attempt, 0, p1.clone());
    assert_eq!(at_200.len(), limit);
    assert!(at_200.starts_with(&format!("tool-baseline:{exact_attempt}:0:")));

    let over_attempt = "a".repeat(limit + 1 - 33);
    for bad in [
        over_attempt.clone(),
        "b".repeat(limit + 1 - 33),
        "会".repeat(80),
        "att\rbad".to_owned(),
        "att\nbad".to_owned(),
        "att\0bad".to_owned(),
    ] {
        let (_, fb) = tool_baseline_command_id(7, &bad, 0, p1.clone());
        assert!(fb.len() <= limit, "fallback exceeds {limit} bytes: {fb}");
        assert!(
            !fb.bytes().any(|b| b.is_ascii_control()),
            "control byte: {fb:?}"
        );
        let expected_prefix = format!(
            "tool-baseline:7:0:{}:",
            tofu_bytes_util::sha256_hex(bad.as_bytes())
        );
        let digest = fb
            .strip_prefix(&expected_prefix)
            .unwrap_or_else(|| panic!("unexpected tool-baseline fallback {fb}"));
        assert!(is_lower_hex_of_len(digest, 64));
    }
    let (_, fb_a) = tool_baseline_command_id(7, &over_attempt, 0, p1.clone());
    let (_, fb_b) = tool_baseline_command_id(7, &"b".repeat(limit + 1 - 33), 0, p1.clone());
    assert_ne!(fb_a, fb_b, "distinct oversized attempts must not collide");

    let (_, extreme) = tool_baseline_command_id(u64::MAX, &"x".repeat(250), u64::MAX, p1);
    assert!(extreme.len() <= limit);
}

#[test]
fn compaction_usage_and_channel_outbox_wake_command_ids_are_canonical_and_bounded() {
    let limit = crate::dispatch_effects::MAX_RECEIPT_COMMAND_ID_BYTES;
    let usage_a = json!({
        "namespace": "compaction_usage_v1",
        "key": "u7:conv-1:1700000000000",
        "value": {"taskId": "task-1", "promptTokens": 10, "completionTokens": 2},
    });
    let usage_b = json!({
        "value": {"completionTokens": 2, "promptTokens": 10, "taskId": "task-1"},
        "key": "u7:conv-1:1700000000000",
        "namespace": "compaction_usage_v1",
    });
    let (_, u1) = compaction_usage_command_id(7, "task-1", 1_700_000_000_000, 3, usage_a.clone());
    let (_, u2) = compaction_usage_command_id(7, "task-1", 1_700_000_000_000, 3, usage_b);
    let (_, u_owner) =
        compaction_usage_command_id(8, "task-1", 1_700_000_000_000, 3, usage_a.clone());
    let (_, u_nonce) =
        compaction_usage_command_id(7, "task-1", 1_700_000_000_000, 4, usage_a.clone());
    assert_eq!(
        u1, u2,
        "key insertion order must not change compaction-usage id"
    );
    assert!(is_lower_hex_of_len(
        u1.strip_prefix("compaction-usage:task-1:1700000000000:3:")
            .expect("prefix"),
        16
    ));
    assert_ne!(u1, u_owner);
    assert_ne!(u1, u_nonce);

    // Exact 200 vs 201 byte boundary: "compaction-usage:" (17) + task + ":1700000000000:3:" (17) + 16 = 50 + task.
    let exact_task = "t".repeat(limit - 50);
    let (_, u_at_200) =
        compaction_usage_command_id(7, &exact_task, 1_700_000_000_000, 3, usage_a.clone());
    assert_eq!(u_at_200.len(), limit);
    assert!(u_at_200.starts_with(&format!("compaction-usage:{exact_task}:1700000000000:3:")));

    for bad in [
        "t".repeat(limit + 1 - 50),
        "会".repeat(80),
        "task\rbad".to_owned(),
        "task\nbad".to_owned(),
        "task\0bad".to_owned(),
    ] {
        let mut p = usage_a.clone();
        p["value"]["taskId"] = json!(bad);
        let (_, fb) = compaction_usage_command_id(7, &bad, 1_700_000_000_000, 3, p);
        assert!(fb.len() <= limit, "fallback exceeds {limit} bytes: {fb}");
        assert!(!fb.bytes().any(|b| b.is_ascii_control()));
        let digest = fb
            .strip_prefix("compaction-usage:7:1700000000000:3:")
            .unwrap_or_else(|| panic!("unexpected compaction-usage fallback {fb}"));
        assert!(is_lower_hex_of_len(digest, 64));
    }
    let (_, u_extreme) =
        compaction_usage_command_id(u64::MAX, &"t".repeat(250), u64::MAX, u64::MAX, usage_a);
    assert!(u_extreme.len() <= limit);

    let wake_a = json!({
        "namespace": "channels.v1",
        "user_id": 7,
        "key": "u7/outbox-wake",
        "value": {"owner": 7, "updatedAtMs": 1_700_000_000_000_i64},
    });
    let wake_b = json!({
        "value": {"updatedAtMs": 1_700_000_000_000_i64, "owner": 7},
        "key": "u7/outbox-wake",
        "user_id": 7,
        "namespace": "channels.v1",
    });
    let mut wake_diff = wake_a.clone();
    wake_diff["value"]["updatedAtMs"] = json!(1_700_000_000_001_i64);
    let (_, w1) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 9, wake_a.clone());
    let (_, w2) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 9, wake_b);
    let (_, w_diff) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 9, wake_diff);
    let (_, w_nonce) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 10, wake_a.clone());
    assert_eq!(w1, w2, "key insertion order must not change wake id");
    assert!(is_lower_hex_of_len(
        w1.strip_prefix("channel-outbox-wake:7:1700000000000:42:9:")
            .expect("prefix"),
        16
    ));
    assert_ne!(
        w1, w_diff,
        "different payload must produce different wake id"
    );
    assert_ne!(w1, w_nonce);

    let (_, w_extreme) =
        channel_outbox_wake_command_id(u64::MAX, i64::MIN, u32::MAX, u64::MAX, wake_a);
    assert!(w_extreme.len() <= limit);
    assert!(!w_extreme.bytes().any(|b| b.is_ascii_control()));
}

#[test]
fn native_factory_gates_read_vision_by_model_and_profile() {
    use tofu_core_rs::engine::cancel::CancelToken;
    use tofu_core_rs::engine::types::{ToolCall, ToolRun};

    let ws = tempfile::tempdir().unwrap();
    let gif = b"GIF89a\x04\x00\x05\x00\x80\x00\x00\x00\x00\x00\xFF\xFF\xFF\x3B";
    std::fs::write(ws.path().join("dot.gif"), gif).unwrap();
    let data_root = tempfile::tempdir().unwrap();
    let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: data_root.path().to_path_buf(),
        storage_client: None,
        default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
        default_provider_api_key: Some("k".into()),
        default_protocol: Some("openai".into()),
    });
    let make_task = |model: &str, ctx: Value| StartRequest {
        identity: TaskIdentity {
            owner_user_id: 7,
            task_id: format!("t-vis-{model}"),
            conversation_id: "conv-vis".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
        },
        model: model.into(),
        fallback_model: None,
        auto_turn_retry_max: 0,
        messages: Vec::new(),
        content: String::new(),
        base_revision: 0,
        context: ctx,
    };
    let ws_str = ws.path().to_string_lossy().to_string();
    let read_call = ToolCall {
        id: "r1".into(),
        name: "read_file".into(),
        arguments: json!({"path": "dot.gif"}).to_string(),
    };
    let cancel = CancelToken::new();

    // Vision model stages image bytes through `ProductionToolPort`.
    let vis_ports = factory
        .ports(&make_task("gpt-5.4", json!({"workspace": ws_str})))
        .unwrap();
    let ToolRun::Finished {
        is_error: false, ..
    } = vis_ports.tools.run(&read_call, &cancel)
    else {
        panic!("expected read_file ok");
    };
    assert_eq!(vis_ports.tools.drain_pending_tool_images().len(), 1);

    // Known text-only model skips staging image bytes.
    let txt_ports = factory
        .ports(&make_task("deepseek-r1", json!({"workspace": ws_str})))
        .unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = txt_ports.tools.run(&read_call, &cancel)
    else {
        panic!("expected read_file ok");
    };
    assert!(output.contains("does not support vision"), "{output}");
    assert!(txt_ports.tools.drain_pending_tool_images().is_empty());

    // Explicit inference_profile.vision = false overrides model name.
    let prof_ports = factory
        .ports(&make_task(
            "gpt-5.4",
            json!({
                "workspace": ws_str,
                "provider": {"inferenceProfile": {"vision": false}}
            }),
        ))
        .unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = prof_ports.tools.run(&read_call, &cancel)
    else {
        panic!("expected read_file ok");
    };
    assert!(output.contains("does not support vision"), "{output}");
    assert!(prof_ports.tools.drain_pending_tool_images().is_empty());
}

#[test]
fn native_factory_discovers_workspace_hooks_and_skips_restricted_contexts() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".tofu")).unwrap();
    std::fs::write(
        ws.path().join(".tofu/hooks.json"),
        json!({"PreToolUse": [{"matcher": "write_file", "command": "exit 0"}]}).to_string(),
    )
    .unwrap();
    let data_root = tempfile::tempdir().unwrap();
    let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: data_root.path().to_path_buf(),
        storage_client: None,
        default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
        default_provider_api_key: Some("k".into()),
        default_protocol: Some("openai".into()),
    });
    let ws_str = ws.path().to_string_lossy().to_string();
    let task_with = |ctx: Value| StartRequest {
        identity: TaskIdentity {
            owner_user_id: 7,
            task_id: "t-hook".into(),
            conversation_id: "conv-hook".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
        },
        model: "gpt-5.4".into(),
        fallback_model: None,
        auto_turn_retry_max: 0,
        messages: Vec::new(),
        content: String::new(),
        base_revision: 0,
        context: ctx,
    };

    assert!(factory
        .declarative_hooks(&task_with(json!({"workspace": ws_str})))
        .is_some());
    assert!(factory
        .declarative_hooks(&task_with(
            json!({"workspace": ws_str, "enableAutoHooks": false})
        ))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(
            json!({"workspace": ws_str, "toolProfile": "minimal"})
        ))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(
            json!({"workspace": ws_str, "sessionRole": "watchdog"})
        ))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(
            json!({"workspace": ws_str, "plannerMode": true})
        ))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(json!({"workspace": ws_str, "planMode": true})))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(
            json!({"workspace": ws_str, "headlessCheckpoint": {}})
        ))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(
            json!({"workspace": ws_str, PROJECT_CONSULTATION_MARKER: "c1"})
        ))
        .is_none());
    assert!(factory
        .declarative_hooks(&task_with(json!({
            "workspace": ws_str,
            tofu_contracts::project_file_grant::MARKER: "g1"
        })))
        .is_none());
    assert!(factory.declarative_hooks(&task_with(json!({}))).is_none());
}
