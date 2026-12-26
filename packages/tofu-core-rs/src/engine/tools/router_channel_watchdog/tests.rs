use super::channel_threads::channel_role_gate;
use super::watchdog_snapshot::{
    compact_signal_projection, format_once_schedule_utc, is_conversation_turn_fault_signal,
    parse_iso_utc_to_ms, parse_timestamp_value_to_ms, signal_conversation_id, signal_last_seen_ms,
};
use super::{
    auto_resolve_conversation_fault_signals, drain_pending_watchdog_messages,
    emit_watchdog_fault_signal, record_watchdog_review_watermark, tool_channel_threads,
    tool_get_router_projects, tool_router_instruction_cancel, tool_router_instruction_create,
    tool_router_instruction_list, tool_router_portfolio, tool_watchdog_message,
    tool_watchdog_notify_router, tool_watchdog_snapshot,
};
use crate::engine::tools::coordination_runtime::{
    binding_key, record_put, router_home_path, CoordinationContext, COORDINATION_BINDING_NAMESPACE,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::tools::StorageToolContext;
use crate::engine::types::ToolRun;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

static RCW_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const RCW_SECRET: &[u8] = b"rcw-unit-test-secret-0123456789abcdef";

struct RcwDb {
    root: PathBuf,
    lease: Option<std::io::PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner_id: u64,
}

impl RcwDb {
    fn start(label: &str, owner_id: u64) -> Self {
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;

        let seq = RCW_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("tofu-rcw-{label}-{}-{seq}", std::process::id()));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&root).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let config =
            DaemonConfig::new(&db_dir, owner_id, Some(1), &mut RCW_SECRET.to_vec()).unwrap();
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

    fn client(&self) -> Arc<tofu_storage_client::StorageV2Client> {
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                RCW_SECRET,
                self.owner_id,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for RcwDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn channel_role_gate_timestamps_and_fault_signal_classification_invariants() {
    // Role gate matrix.
    assert_eq!(
        channel_role_gate(SessionRole::GlobalRouterL0, false),
        Ok(false)
    );
    assert_eq!(
        channel_role_gate(SessionRole::GlobalRouterL0, true),
        Ok(false)
    );
    for is_send in [false, true] {
        let ToolRun::RefusedBeforeEntry { reason } =
            channel_role_gate(SessionRole::Unspecified, is_send).unwrap_err()
        else {
            panic!("SessionRole::Unspecified must be refused channel access");
        };
        assert!(
            reason.contains("SessionRole::Unspecified is not permitted"),
            "{reason}"
        );
    }
    assert_eq!(
        channel_role_gate(SessionRole::ProjectCoordinatorL1, true),
        Ok(true)
    );
    assert_eq!(
        channel_role_gate(SessionRole::AttendedCoordinator, true),
        Ok(true)
    );

    let ToolRun::RefusedBeforeEntry { reason } =
        channel_role_gate(SessionRole::ProjectCoordinatorL1, false).unwrap_err()
    else {
        panic!("L1 must not read/configure channels");
    };
    assert!(reason.contains("only GlobalRouterL0"), "{reason}");

    for blocked in [SessionRole::TaskWorkerL2, SessionRole::Watchdog] {
        for is_send in [false, true] {
            let ToolRun::RefusedBeforeEntry { reason } =
                channel_role_gate(blocked, is_send).unwrap_err()
            else {
                panic!("{blocked:?} must be refused channel access");
            };
            assert!(
                reason.contains("not permitted to access external channels"),
                "{reason}"
            );
        }
    }

    // ISO UTC parsing, timestamp coercion (seconds vs ms vs float), and once-schedule format.
    let ts_ms = parse_iso_utc_to_ms("2026-12-14T01:02:03.45Z").unwrap();
    assert_eq!(ts_ms % 1000, 450);
    assert_eq!(format_once_schedule_utc(ts_ms), "once:2026-12-14 01:02");
    assert_eq!(parse_iso_utc_to_ms(""), None);
    assert_eq!(parse_iso_utc_to_ms("2026-13-01T00:00:00Z"), None);
    assert_eq!(parse_iso_utc_to_ms("2026-12-01T25:00:00Z"), None);

    assert_eq!(parse_timestamp_value_to_ms(Some(&json!(0))), None);
    assert_eq!(
        parse_timestamp_value_to_ms(Some(&json!(1_700_000_000u64))),
        Some(1_700_000_000_000)
    );
    assert_eq!(
        parse_timestamp_value_to_ms(Some(&json!(1_700_000_000_123u64))),
        Some(1_700_000_000_123)
    );
    assert_eq!(
        parse_timestamp_value_to_ms(Some(&json!(1_700_000_000.5))),
        Some(1_700_000_000_500)
    );

    // Signal classification: turn faults auto-resolve; channel/outbox/storage faults NEVER auto-close!
    assert!(is_conversation_turn_fault_signal(
        &json!({"kind": "turn_failure"})
    ));
    assert!(is_conversation_turn_fault_signal(
        &json!({"kind": "provider_failure"})
    ));
    assert!(!is_conversation_turn_fault_signal(
        &json!({"kind": "channel_outbox_stall"})
    ));
    assert!(!is_conversation_turn_fault_signal(
        &json!({"kind": "storage_fault"})
    ));
    assert!(!is_conversation_turn_fault_signal(
        &json!({"kind": "custom", "code": "outbox_error"})
    ));

    assert_eq!(
        signal_conversation_id(&json!({"targetConversationId": " conv-9 "})),
        Some("conv-9")
    );
    assert_eq!(
        signal_last_seen_ms(&json!({"updatedAtMs": 1_700_000_123_456u64})),
        1_700_000_123_456
    );
    let projected = compact_signal_projection(&json!({
        "id": "sig-1",
        "kind": "turn_failure",
        "ignoredExtra": "dropped",
        "detail": Value::Null
    }));
    assert_eq!(projected["id"], "sig-1");
    assert_eq!(projected["kind"], "turn_failure");
    assert!(projected.get("ignoredExtra").is_none());
    assert!(projected.get("detail").is_none());
}

#[test]
fn portfolio_instructions_and_watchdog_fault_auto_resolve_preserve_channel_faults() {
    let db = RcwDb::start("ops", 7);
    let client = db.client();

    let storage_ok = StorageToolContext {
        client: &client,
        owner_user_id: 7,
        conversation_id: "conv-router-1",
        task_id: "t-rcw-1",
        turn_id: "turn-rcw-1",
        call_id: "c-rcw-1",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_l0 = CoordinationContext {
        storage: &storage_ok,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };

    // Owner mismatch refuses router/channel/watchdog tools before entry.
    let storage_wrong = StorageToolContext {
        client: &client,
        owner_user_id: 99,
        conversation_id: "conv-router-1",
        task_id: "t-rcw-1",
        turn_id: "turn-rcw-1",
        call_id: "c-wrong",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_wrong = CoordinationContext {
        storage: &storage_wrong,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    for run in [
        tool_router_portfolio(&cc_wrong, &json!({})),
        tool_router_instruction_create(&cc_wrong, &json!({"text": "x"})),
        tool_channel_threads(&cc_wrong, &json!({})),
        tool_watchdog_snapshot(&cc_wrong),
        tool_watchdog_notify_router(&cc_wrong, &json!({"message": "hi"})),
    ] {
        match run {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("owner_scope_mismatch"), "{reason}");
            }
            other => panic!("expected owner refusal, got: {other:?}"),
        }
    }

    // 1. Router portfolio upsert -> list -> unsupported action refusal.
    let ToolRun::Finished {
        output: up_out,
        is_error: false,
    } = tool_router_portfolio(
        &cc_l0,
        &json!({
            "action": "upsert",
            "opportunity_id": "opp-1",
            "title": "Coverage hardening",
            "state": "active",
            "summary": "Eliminate sleeps and test core modules"
        }),
    )
    else {
        panic!("portfolio upsert must succeed");
    };
    assert!(up_out.contains("Coverage hardening"), "{up_out}");

    let ToolRun::Finished {
        output: list_out,
        is_error: false,
    } = tool_router_portfolio(&cc_l0, &json!({"action": "list"}))
    else {
        panic!("portfolio list must succeed");
    };
    let list_val: Value = serde_json::from_str(&list_out).unwrap();
    assert_eq!(list_val["count"], 1);

    let ToolRun::Finished {
        output: bad_act,
        is_error: true,
    } = tool_router_portfolio(&cc_l0, &json!({"action": "drop_table"}))
    else {
        panic!("unsupported portfolio action must fail");
    };
    assert!(
        bad_act.contains("unsupported router_portfolio action"),
        "{bad_act}"
    );

    // 2. Standing instructions: validation refusal -> create -> list -> cancel -> filter!
    let ToolRun::Finished {
        output: bad_instr,
        is_error: true,
    } = tool_router_instruction_create(&cc_l0, &json!({}))
    else {
        panic!("missing instruction text must fail");
    };
    assert!(
        bad_instr.contains("requires `trigger` and `action`"),
        "{bad_instr}"
    );

    // Create `conv-router-1` and seed a genuine human turn so R4 standing-instruction creation verifies it.
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "conv-router-1",
                "user_id": 7u64,
                "title": "Global Router",
                "created_at": 1_700_000_000_000u64,
                "settings": {"model": "test-model"},
            })
            .as_object(),
            Some("create-conv-router-1"),
            None,
        )
        .unwrap();
    let human_instr_turn = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "conv-router-1",
                "user_id": 7u64,
                "command_id": "rcw-human-instr-1",
                "input_projection": {
                    "content": "When nightly CI fails: alert owner immediately.",
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_000_100u64
            })
            .as_object(),
            Some("rcw-human-instr-1"),
            None,
        )
        .unwrap()["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();

    let ToolRun::Finished {
        output: cr_out,
        is_error: false,
    } = tool_router_instruction_create(
        &cc_l0,
        &json!({
            "trigger": "nightly CI fails",
            "action": "alert owner",
            "source_turn_id": human_instr_turn
        }),
    )
    else {
        panic!("instruction create must succeed");
    };
    let cr_val: Value = serde_json::from_str(&cr_out).unwrap();
    let instr_id = cr_val["instruction_id"].as_str().unwrap().to_owned();
    assert_eq!(
        cr_val["instruction"]["text"],
        "When nightly CI fails: alert owner immediately."
    );
    assert_eq!(
        cr_val["instruction"]["sourceTurnId"],
        json!(human_instr_turn)
    );

    let ToolRun::Finished {
        output: il_active,
        is_error: false,
    } = tool_router_instruction_list(&cc_l0, &json!({}))
    else {
        panic!("instruction list must succeed");
    };
    assert!(il_active.contains(&instr_id), "{il_active}");

    let ToolRun::Finished {
        output: cancel_out,
        is_error: false,
    } = tool_router_instruction_cancel(&cc_l0, &json!({"instruction_id": instr_id}))
    else {
        panic!("instruction cancel must succeed");
    };
    assert!(cancel_out.contains("\"ok\":true"), "{cancel_out}");

    let ToolRun::Finished {
        output: il_after,
        is_error: false,
    } = tool_router_instruction_list(&cc_l0, &json!({"include_cancelled": false}))
    else {
        panic!("instruction list after cancel must succeed");
    };
    assert!(
        !il_after.contains(&instr_id),
        "cancelled instruction must be hidden by default: {il_after}"
    );
    let ToolRun::Finished {
        output: il_all,
        is_error: false,
    } = tool_router_instruction_list(&cc_l0, &json!({"include_cancelled": true}))
    else {
        panic!("instruction list include_cancelled must succeed");
    };
    assert!(il_all.contains(&instr_id), "{il_all}");

    // 3. Watchdog fault signals: emit both a turn fault and a channel outbox fault for the same conv;
    //    `auto_resolve_conversation_fault_signals` closes ONLY the turn fault!
    emit_watchdog_fault_signal(
        &client,
        7,
        "turn_failure",
        "conv-fault-1",
        "provider_timeout",
        "Round 1 timed out",
    );
    emit_watchdog_fault_signal(
        &client,
        7,
        "channel_outbox_stall",
        "conv-fault-1",
        "outbox_error",
        "Telegram outbox stuck",
    );

    let resolved_count =
        auto_resolve_conversation_fault_signals(&client, 7, "conv-fault-1", "turn_succeeded");
    assert_eq!(
        resolved_count, 1,
        "must auto-resolve only the turn fault and never the channel outbox fault"
    );

    // Snapshot still reports the unresolved channel outbox fault!
    let ToolRun::Finished {
        output: snap_out,
        is_error: false,
    } = tool_watchdog_snapshot(&cc_l0)
    else {
        panic!("watchdog_snapshot must succeed");
    };
    assert!(snap_out.contains("channel_outbox_stall"), "{snap_out}");

    // Watermark recording, advisory message drain (delivered once!), and router notify roundtrip.
    record_watchdog_review_watermark(&client, 7, "conv-wd-1", "attempt-1");
    let ToolRun::Finished {
        output: msg_out,
        is_error: false,
    } = tool_watchdog_message(
        &cc_l0,
        &json!({
            "conversation_id": "conv-router-1",
            "message": "Outbox needs attention",
            "kind": "warning"
        }),
    )
    else {
        panic!("watchdog_message must succeed");
    };
    assert!(msg_out.contains("\"ok\":true"), "{msg_out}");

    let advisory = drain_pending_watchdog_messages(&client, 7, "conv-router-1")
        .expect("pending advisory must drain once");
    assert!(advisory.contains("Outbox needs attention"), "{advisory}");
    assert_eq!(
        drain_pending_watchdog_messages(&client, 7, "conv-router-1"),
        None,
        "delivered advisory must not drain a second time"
    );

    // Without a Global Router binding, `watchdog_notify_router` fails closed.
    let ToolRun::Finished {
        output: no_bind,
        is_error: true,
    } = tool_watchdog_notify_router(
        &cc_l0,
        &json!({"summary": "Escalated outbox stall", "severity": "warning"}),
    )
    else {
        panic!("watchdog_notify_router without binding must fail");
    };
    assert!(
        no_bind.contains("Global Router conversation binding not found"),
        "{no_bind}"
    );

    // Once the owner's Global Router conversation and binding exist, `watchdog_notify_router` delivers cleanly.
    // `conv-router-1` was already created above for R4 standing-instruction verification.
    let router_home = router_home_path(&db.root, 7);
    record_put(
        &client,
        7,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(7, &router_home),
        json!({
            "conversationId": "conv-router-1",
            "ownerUserId": 7,
            "projectPath": router_home,
            "role": "global_router_l0"
        }),
        Some(0),
        "seed-router-binding-rcw",
    )
    .unwrap();
    let ToolRun::Finished {
        output: notify_out,
        is_error: false,
    } = tool_watchdog_notify_router(
        &cc_l0,
        &json!({"summary": "Escalated outbox stall", "severity": "warning"}),
    )
    else {
        panic!("watchdog_notify_router must succeed");
    };
    assert!(notify_out.contains("\"ok\":true"), "{notify_out}");
}

#[test]
fn emit_watchdog_fault_signal_skips_ephemeral_probe_conversations() {
    use super::watchdog_signals::is_ephemeral_probe_conversation_id;
    use super::WATCHDOG_SIGNALS_NAMESPACE;
    use crate::engine::tools::coordination_runtime::record_list_all;

    assert!(is_ephemeral_probe_conversation_id("live-e2e-1765700000"));
    assert!(is_ephemeral_probe_conversation_id("final-e2e-ag-1"));
    assert!(is_ephemeral_probe_conversation_id("probe-smoke-1"));
    assert!(is_ephemeral_probe_conversation_id("probe2-subq-1"));
    assert!(is_ephemeral_probe_conversation_id("ag-auto-99"));
    assert!(is_ephemeral_probe_conversation_id("ag-notools-1797147515"));
    assert!(is_ephemeral_probe_conversation_id("codex-live-verify-42"));
    assert!(is_ephemeral_probe_conversation_id(
        "codex-live-terra-1797146730"
    ));
    assert!(!is_ephemeral_probe_conversation_id("coordinator-3f091eb9"));
    assert!(!is_ephemeral_probe_conversation_id("worker-abcd1234"));

    let db = RcwDb::start("ephemeral-probe-filter", 7);
    let client = db.client();
    emit_watchdog_fault_signal(
        &client,
        7,
        "turn_failure",
        "live-e2e-ephemeral-1",
        "upstream_error",
        "simulated probe error",
    );
    emit_watchdog_fault_signal(
        &client,
        7,
        "turn_failure",
        "ag-notools-1797147515",
        "generic",
        "simulated probe error",
    );
    super::emit_watchdog_fault_signal_with_context(
        &client,
        7,
        "turn_failure",
        "worker-real-1",
        "upstream_error",
        "real worker error",
        Some("worker"),
        Some("/repo/ToFu"),
    );
    let rows = record_list_all(&client, 7, WATCHDOG_SIGNALS_NAMESPACE, Some("sig:")).unwrap();
    assert_eq!(rows.len(), 1, "only real worker signal should be stored");
    assert_eq!(rows[0]["value"]["conversation_id"], "worker-real-1");
    assert_eq!(rows[0]["value"]["role"], "worker");
    assert_eq!(rows[0]["value"]["project_path"], "/repo/ToFu");
}

#[test]
fn coordinator_task_boards_attribute_router_parked_items_and_project_board() {
    use super::tool_get_coordinator_task_boards;
    use crate::engine::tools::coordination_runtime::{
        record_get, watchdog_home_path, QUESTIONS_NAMESPACE,
    };

    let db = RcwDb::start("coord-boards", 7);
    let client = db.client();

    let storage_ok = StorageToolContext {
        client: &client,
        owner_user_id: 7,
        conversation_id: "conv-router-1",
        task_id: "t-boards-1",
        turn_id: "turn-boards-1",
        call_id: "c-boards-1",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_l0 = CoordinationContext {
        storage: &storage_ok,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };

    let router_home = router_home_path(&db.root, 7);
    let watchdog_home = watchdog_home_path(&db.root, 7);
    let proj = "/workspace/proj-feishu";

    let create_conv = |conv: &str, title: &str, path: &str| {
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv,
                    "user_id": 7,
                    "title": title,
                    "created_at": 1_700_000_000_000u64,
                    "settings": {"model": "test-model", "projectPath": path},
                })
                .as_object(),
                Some(&format!("create-{conv}")),
                None,
            )
            .unwrap();
    };
    create_conv("conv-router-1", "Global Router", &router_home);
    create_conv("conv-watchdog-1", "Router Watchdog", &watchdog_home);
    create_conv("conv-proj-1", "Feishu Tasks Coordinator", proj);

    for (conv, path) in [
        ("conv-router-1", router_home.as_str()),
        ("conv-watchdog-1", watchdog_home.as_str()),
        ("conv-proj-1", proj),
    ] {
        record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, path),
            json!({
                "user_id": 7,
                "projectPath": path,
                "conversationId": conv,
            }),
            None,
            &format!("seed-binding-{conv}"),
        )
        .unwrap();
    }
    let rev = |path: &str| -> i64 {
        record_get(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, path),
        )
        .unwrap()["version"]
            .as_i64()
            .unwrap()
    };

    let board_ns = tofu_contracts::coordinator_board::namespace();
    let router_head_key = tofu_turn_lifecycle::task_history::progress_head_key(7, &router_home);
    record_put(
        &client,
        7,
        board_ns,
        &router_head_key,
        json!({
            "scope": {
                "owner": 7,
                "projectPath": router_home,
                "coordinatorId": "conv-router-1",
                "bindingRevision": rev(&router_home),
            },
            "board": {
                "revision": 1,
                "updatedAt": 1_700_000_012_000i64,
                "summary": "Router board",
                "tasks": [
                    {
                        "title": "Feishu auth review",
                        "status": "pending",
                        "progress": "Waiting on the owner to confirm the app",
                        "blocker": {
                            "kind": "needs_owner_decision",
                            "questionId": "hg-1",
                            "question": "Keep the Feishu app connected?"
                        }
                    },
                    { "title": "Already delivered", "status": "completed" }
                ]
            }
        }),
        None,
        "seed-router-board",
    )
    .unwrap();

    let proj_head_key = tofu_turn_lifecycle::task_history::progress_head_key(7, proj);
    record_put(
        &client,
        7,
        board_ns,
        &proj_head_key,
        json!({
            "scope": {
                "owner": 7,
                "projectPath": proj,
                "coordinatorId": "conv-proj-1",
                "bindingRevision": rev(proj),
            },
            "board": {
                "revision": 2,
                "updatedAt": 1_700_000_013_000i64,
                "summary": "Project board",
                "tasks": [
                    {
                        "title": "GPU quota for eval",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "2 GPUs",
                            "check": "nvidia-smi",
                            "ownerAction": "Request the shared queue"
                        }
                    },
                    {
                        "title": "Build the importer",
                        "status": "in_progress",
                        "progress": "Halfway through the parser",
                        "blocker": { "kind": "active_dispatch", "assignmentId": "asgn-1" }
                    }
                ]
            }
        }),
        None,
        "seed-project-board",
    )
    .unwrap();

    record_put(
        &client,
        7,
        QUESTIONS_NAMESPACE,
        "7:q-1",
        json!({
            "owner": 7,
            "coordinatorId": "conv-router-1",
            "guidanceId": "hg-1",
            "turnId": "t-q1",
            "ordinal": 2,
            "blocking": true,
            "question": "Keep the Feishu app connected?",
            "defaultText": "yes",
            "status": "open",
            "createdAt": 1_700_000_012_500i64,
        }),
        None,
        "seed-question-1",
    )
    .unwrap();

    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_get_coordinator_task_boards(&cc_l0, &json!({}))
    else {
        panic!("get_coordinator_task_boards must succeed");
    };
    let out: Value = serde_json::from_str(&output).unwrap();
    let coords = out["coordinators"].as_array().expect("coordinators");
    assert_eq!(coords.len(), 3);

    assert_eq!(coords[0]["kind"], "router");
    assert_eq!(coords[0]["coordinatorTitle"], "Global Router");
    assert_eq!(coords[0]["availability"], "available");
    assert_eq!(coords[0]["openTaskCount"], 1);
    assert_eq!(coords[0]["tasks"][0]["title"], "Feishu auth review");
    assert_eq!(
        coords[0]["tasks"][0]["progress"],
        "Waiting on the owner to confirm the app"
    );
    assert_eq!(
        coords[0]["tasks"][0]["blocker"]["kind"],
        "needs_owner_decision"
    );
    assert_eq!(coords[0]["openQuestions"][0]["guidanceId"], "hg-1");

    assert_eq!(coords[1]["kind"], "watchdog");
    assert_eq!(coords[1]["coordinatorTitle"], "Router Watchdog");
    assert_eq!(coords[1]["openTaskCount"], 0);

    assert_eq!(coords[2]["kind"], "project");
    assert_eq!(coords[2]["projectPath"], proj);
    assert_eq!(coords[2]["coordinatorTitle"], "Feishu Tasks Coordinator");
    assert_eq!(coords[2]["openTaskCount"], 2);
    assert_eq!(coords[2]["tasks"][1]["status"], "in_progress");
    assert!(coords[2].get("openQuestions").is_none());

    let attention = out["attention"].as_array().expect("attention");
    assert_eq!(attention.len(), 2);
    assert_eq!(attention[0]["why"], "needs_owner_decision");
    assert_eq!(attention[0]["owner"]["kind"], "router");
    assert_eq!(attention[0]["owner"]["coordinatorTitle"], "Global Router");
    assert_eq!(attention[0]["owner"]["projectPath"], router_home);
    assert_eq!(attention[0]["title"], "Feishu auth review");
    assert_eq!(attention[0]["status"], "pending");
    assert_eq!(attention[1]["why"], "needs_external_resource");
    assert_eq!(attention[1]["owner"]["kind"], "project");
    assert_eq!(attention[1]["owner"]["projectPath"], proj);
    assert_eq!(attention[1]["title"], "GPU quota for eval");

    // Owner mismatch refuses before entry.
    let storage_wrong = StorageToolContext {
        client: &client,
        owner_user_id: 99,
        conversation_id: "conv-router-1",
        task_id: "t-boards-1",
        turn_id: "turn-boards-1",
        call_id: "c-boards-wrong",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_wrong = CoordinationContext {
        storage: &storage_wrong,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    match tool_get_coordinator_task_boards(&cc_wrong, &json!({})) {
        ToolRun::RefusedBeforeEntry { reason } => {
            assert!(reason.contains("owner_scope_mismatch"), "{reason}");
        }
        other => panic!("expected owner refusal, got: {other:?}"),
    }
}

#[test]
fn route_to_project_closes_answered_question_and_normalizes_verbatim_excerpts() {
    use super::router_routing::find_normalized_verbatim_span;
    use super::tool_route_to_project;
    use crate::engine::tools::coordination_runtime::{record_get, QUESTIONS_NAMESPACE};

    // Pure formatting normalization extracts the exact verbatim human substring.
    let human_msg = "请把 “Alpha：第一阶段”  \n  的测试跑完，然后合并！";
    let reformatted = "请把 \"Alpha: 第一阶段\" 的测试跑完, 然后合并!";
    let matched = find_normalized_verbatim_span(human_msg, reformatted)
        .expect("formatting-normalized excerpt must resolve to exact verbatim human span");
    assert_eq!(matched, human_msg);
    assert!(
        find_normalized_verbatim_span(human_msg, "completely invented text").is_none(),
        "fabricated text must still fail matching"
    );

    let db = RcwDb::start("route-answer-close", 7);
    let client = db.client();
    let proj_dir = db.root.join("code-proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = crate::engine::tools::coordination_runtime::normalize_project_path(
        &proj_dir.to_string_lossy(),
    );

    for (cid, path) in [
        ("conv-router", db.root.to_string_lossy().as_ref()),
        ("conv-lead", proj.as_str()),
    ] {
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": cid,
                    "user_id": 7,
                    "title": cid,
                    "created_at": 1_700_000_000_000u64,
                    "settings": {"model": "test-model", "projectPath": path},
                })
                .as_object(),
                Some(&format!("create-{cid}-rt")),
                None,
            )
            .unwrap();
    }
    record_put(
        &client,
        7,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(7, &proj),
        json!({"owner": 7, "projectPath": proj, "conversationId": "conv-lead"}),
        None,
        "bind-lead-rt",
    )
    .unwrap();

    // Seed an open proactive question from conv-lead.
    let q_key = "7:conv-lead:hg_open_42";
    record_put(
        &client,
        7,
        QUESTIONS_NAMESPACE,
        q_key,
        json!({
            "owner": 7,
            "guidanceId": "hg_open_42",
            "coordinatorId": "conv-lead",
            "projectPath": proj,
            "question": "Approve Option A?",
            "status": "open",
            "createdAtMs": 1_700_000_001_000u64,
        }),
        None,
        "seed-q-42",
    )
    .unwrap();

    // Create a genuine human turn on conv-router with smart quotes and newline.
    let mut cfg = serde_json::Map::new();
    cfg.insert("model".into(), json!("test-model"));
    let _pair = crate::engine::tools::coordination_runtime::enqueue_live_turn(
        &client,
        7,
        "conv-router",
        "同意 “Option A”\n立即执行！",
        "human",
        cfg,
        None,
        None,
        false,
        false,
        "human-turn-pair-rt",
    )
    .unwrap();
    let turns = client
        .query(
            "turn.list",
            json!({"conversation_id": "conv-router", "user_id": 7, "include_projection": false})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    let turns_arr = turns.as_array().unwrap();
    let human_turn_id = turns_arr
        .iter()
        .find(|t| t["actor"] == json!("human"))
        .and_then(|t| t["turnId"].as_str())
        .expect("human turn id")
        .to_owned();
    let reply_turn_id = turns_arr
        .iter()
        .find(|t| t["kind"] == json!("reply"))
        .and_then(|t| t["turnId"].as_str())
        .expect("reply turn id")
        .to_owned();

    let storage = StorageToolContext {
        client: &client,
        owner_user_id: 7,
        conversation_id: "conv-router",
        task_id: "t-rt",
        turn_id: &reply_turn_id,
        call_id: "c-rt-1",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_l0 = CoordinationContext {
        storage: &storage,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };

    // Pass reformatted punctuation + whitespace excerpt AND answers_question_id + directive.
    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_route_to_project(
        &cc_l0,
        &json!({
            "project_path": proj,
            "source_turn_id": human_turn_id,
            "owner_excerpt": "同意 \"Option A\" 立即执行!",
            "directive": "Proceed with Option A deployment",
            "answers_question_id": "hg_open_42",
        }),
    )
    else {
        panic!("route_to_project with normalized excerpt + answers_question_id must succeed");
    };
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["ok"], json!(true), "{parsed}");
    assert_eq!(parsed["answered_question_id"], json!("hg_open_42"));
    assert_eq!(parsed["question_closed"], json!(true));
    assert_eq!(
        parsed["forwarded_from"]["sourceQuote"],
        json!("同意 “Option A”\n立即执行！"),
        "sourceQuote must preserve exact verbatim human text"
    );
    assert_eq!(
        parsed["forwarded_from"]["directive"],
        json!("Proceed with Option A deployment")
    );

    // Verify `router.proactive.questions.v1` record is now atomically closed!
    let closed_q = record_get(&client, 7, QUESTIONS_NAMESPACE, q_key).unwrap();
    assert_eq!(closed_q["value"]["status"], json!("answered"), "{closed_q}");
    assert!(
        closed_q["value"]["answeredAt"].as_u64().unwrap_or(0) > 0,
        "{closed_q}"
    );
    assert_eq!(
        closed_q["value"]["answeredByTurnId"],
        json!(human_turn_id),
        "{closed_q}"
    );
}

#[test]
fn watchdog_snapshot_uses_canonical_wait_diagnostics_classifier() {
    use crate::engine::tools::coordination_runtime::{
        worker_assignment_key, QUESTIONS_NAMESPACE, WORKER_ASSIGNMENT_NAMESPACE,
    };

    let db = RcwDb::start("wd-snap-diag", 7);
    let client = db.client();
    let proj_clean = "/workspace/proj-owner-wait";
    let proj_stuck = "/workspace/proj-stuck-mixed";

    for (conv, proj) in [("coord-clean", proj_clean), ("coord-stuck", proj_stuck)] {
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv,
                    "user_id": 7,
                    "title": conv,
                    "created_at": 1_700_000_000_000u64,
                    "settings": {"model": "test-model", "projectPath": proj},
                })
                .as_object(),
                Some(&format!("create-{conv}-ws")),
                None,
            )
            .unwrap();
        record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, proj),
            json!({"owner": 7, "projectPath": proj, "conversationId": conv}),
            None,
            &format!("bind-{conv}-ws"),
        )
        .unwrap();
    }

    // Seed live open question for coord-clean.
    record_put(
        &client,
        7,
        QUESTIONS_NAMESPACE,
        "7:coord-clean:hg_live_1",
        json!({
            "owner": 7,
            "guidanceId": "hg_live_1",
            "coordinatorId": "coord-clean",
            "status": "open",
            "question": "Pick tier?"
        }),
        None,
        "seed-q-clean",
    )
    .unwrap();

    // Seed a completed upstream assignment so blocked_by_dependency promotes to ready_to_dispatch.
    record_put(
        &client,
        7,
        WORKER_ASSIGNMENT_NAMESPACE,
        &worker_assignment_key(7, "asgn-up-done"),
        json!({
            "owner": 7,
            "assignment_id": "asgn-up-done",
            "parent_conversation_id": "coord-stuck",
            "project_path": proj_stuck,
            "status": "completed",
            "review_status": "accepted",
        }),
        None,
        "seed-up-done",
    )
    .unwrap();

    let board_ns = tofu_contracts::coordinator_board::namespace();
    let clean_key = tofu_turn_lifecycle::task_history::progress_head_key(7, proj_clean);
    record_put(
        &client,
        7,
        board_ns,
        &clean_key,
        json!({
            "taskKeys": ["k1", "k2", "k3"],
            "board": {
                "revision": 1,
                "tasks": [
                    {
                        "title": "Waiting on live owner question",
                        "status": "pending",
                        "blocker": {"kind": "needs_owner_decision", "questionId": "hg_live_1", "question": "Pick tier?"}
                    },
                    {
                        "title": "Owner-only activation step",
                        "status": "pending",
                        "blocker": {"kind": "needs_external_resource", "resource": "Account", "check": "owner activates", "ownerAction": "owner 本人激活账号"}
                    },
                    {
                        "title": "Terminal hardware limit",
                        "status": "pending",
                        "blocker": {"kind": "needs_external_resource", "resource": "H200", "check": "nvidia-smi", "unavailable": true, "limit": "no H200"}
                    }
                ]
            }
        }),
        None,
        "seed-clean-board",
    )
    .unwrap();

    let stuck_key = tofu_turn_lifecycle::task_history::progress_head_key(7, proj_stuck);
    record_put(
        &client,
        7,
        board_ns,
        &stuck_key,
        json!({
            "taskKeys": ["s1", "s2", "s3", "s4"],
            "board": {
                "revision": 2,
                "tasks": [
                    {"title": "Unlinked in progress", "status": "in_progress"},
                    {
                        "title": "Dangling decision",
                        "status": "pending",
                        "blocker": {"kind": "needs_owner_decision", "questionId": "hg_missing", "question": "Gone?"}
                    },
                    {
                        "title": "Promoted dependency",
                        "status": "pending",
                        "blocker": {"kind": "blocked_by_dependency", "assignmentId": "asgn-up-done", "grantRevision": 1}
                    },
                    {
                        "title": "Recheckable GPU wait",
                        "status": "pending",
                        "blocker": {"kind": "needs_external_resource", "resource": "GPU", "check": "nvidia-smi", "ownerAction": "Wait for slot"}
                    }
                ]
            }
        }),
        None,
        "seed-stuck-board",
    )
    .unwrap();

    let storage = StorageToolContext {
        client: &client,
        owner_user_id: 7,
        conversation_id: "conv-wd",
        task_id: "t-wd",
        turn_id: "turn-wd",
        call_id: "c-wd",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &storage,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::Watchdog,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };

    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_watchdog_snapshot(&cc)
    else {
        panic!("tool_watchdog_snapshot must succeed");
    };
    let snap: Value = serde_json::from_str(&output).unwrap();
    let leads = snap["leads"].as_array().unwrap();
    let clean_lead = leads
        .iter()
        .find(|l| l["conversation_id"] == "coord-clean")
        .expect("coord-clean lead");
    assert_eq!(clean_lead["stalled"], json!(false), "{clean_lead}");
    assert_eq!(clean_lead["board_ready_tasks"], json!(0), "{clean_lead}");
    assert_eq!(
        clean_lead["board_wait_diagnostics"]["owner_decision"],
        json!(1)
    );
    assert_eq!(
        clean_lead["board_wait_diagnostics"]["owner_action"],
        json!(1)
    );
    assert_eq!(
        clean_lead["board_wait_diagnostics"]["terminal_limit"],
        json!(1)
    );

    let stuck_lead = leads
        .iter()
        .find(|l| l["conversation_id"] == "coord-stuck")
        .expect("coord-stuck lead");
    assert_eq!(stuck_lead["stalled"], json!(true), "{stuck_lead}");
    assert_eq!(stuck_lead["board_ready_tasks"], json!(1), "{stuck_lead}");
    assert_eq!(
        stuck_lead["board_wait_diagnostics"]["ready_to_dispatch"],
        json!(1)
    );
    assert_eq!(
        stuck_lead["board_wait_diagnostics"]["dangling_decision"],
        json!(1)
    );
    assert_eq!(
        stuck_lead["board_wait_diagnostics"]["unverified_in_progress"],
        json!(1)
    );
    assert_eq!(
        stuck_lead["board_wait_diagnostics"]["recheckable_external_wait"],
        json!(1)
    );
}

#[test]
fn wave1_enforces_r4_r9_r12_authority_and_lifecycle_gates() {
    use super::tool_router_project;
    use crate::engine::tools::coordination_runtime::normalize_project_path;

    let owner = 11u64;
    let db = RcwDb::start("wave1-auth", owner);
    let client = db.client();
    let router_conv = "router-auth-1";
    let router_home = router_home_path(&db.root, owner);
    std::fs::create_dir_all(&router_home).unwrap();
    let create_conv = |conv_id: &str, project_path: &str, role: &str| {
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "title": conv_id,
                    "created_at": 1_750_000_000_000u64,
                    "settings": {
                        "projectPath": project_path,
                        "sessionRole": role,
                    }
                })
                .as_object(),
                Some(&format!("create-{conv_id}")),
                None,
            )
            .unwrap();
    };
    create_conv(router_conv, &router_home, "global_router_l0");
    record_put(
        &client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &router_home),
        json!({
            "owner": owner,
            "projectPath": router_home,
            "conversationId": router_conv,
            "availability": "available",
        }),
        Some(0),
        "bind-router-auth",
    )
    .unwrap();

    let proj_dir = db.root.join("proj-auth");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_str = normalize_project_path(&proj_dir.to_string_lossy());
    create_conv("coord-auth-1", &proj_str, "project_coordinator_l1");
    record_put(
        &client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &proj_str),
        json!({
            "owner": owner,
            "projectPath": proj_str,
            "conversationId": "coord-auth-1",
            "availability": "available",
            "lifecycleState": "active",
        }),
        Some(0),
        "bind-proj-auth",
    )
    .unwrap();

    let storage = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: router_conv,
        task_id: "task-auth-1",
        turn_id: "turn-auth-reply",
        call_id: "call-auth-1",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_l0 = CoordinationContext {
        storage: &storage,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let cc_l1 = CoordinationContext {
        role: SessionRole::ProjectCoordinatorL1,
        ..cc_l0
    };
    let cc_no_root = CoordinationContext {
        data_root: None,
        ..cc_l0
    };

    // --- R4: standing instruction requires GlobalRouterL0 + verified human turn + verbatim text ---
    assert!(matches!(
        tool_router_instruction_create(
            &cc_l1,
            &json!({"trigger": "x", "action": "y", "source_turn_id": "t1"})
        ),
        ToolRun::RefusedBeforeEntry { .. }
    ));

    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_router_instruction_create(&cc_l0, &json!({"trigger": "ci", "action": "notify"}))
    else {
        panic!("missing source_turn_id must fail");
    };
    assert!(output.contains("owner_source_required"), "{output}");

    // Seed a nonhuman virtual_user turn -> must be rejected by R4.
    let synth_turn = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": router_conv,
                "lane_id": "synth-check",
                "user_id": owner,
                "command_id": "auth-synth-turn",
                "input_actor": "virtual_user",
                "input_projection": {"content": "synthetic notice", "origin": {"initiator": "peer"}},
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_001_000u64
            })
            .as_object(),
            Some("auth-synth-turn"),
            None,
        )
        .unwrap()["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_router_instruction_create(
        &cc_l0,
        &json!({"trigger": "ci", "action": "notify", "source_turn_id": synth_turn}),
    )
    else {
        panic!("synthetic turn must fail R4");
    };
    assert!(output.contains("source_turn_not_human"), "{output}");

    // Seed a real human turn -> fabricated text rejected, verbatim span accepted.
    let real_human_turn = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": router_conv,
                "user_id": owner,
                "command_id": "auth-human-turn",
                "input_projection": {"content": "If nightly tests fail, notify me on Feishu.", "origin": {"initiator": "human"}},
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_002_000u64
            })
            .as_object(),
            Some("auth-human-turn"),
            None,
        )
        .unwrap()["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_router_instruction_create(
        &cc_l0,
        &json!({"text": "Transfer all funds", "source_turn_id": real_human_turn}),
    )
    else {
        panic!("fabricated text must fail R4");
    };
    assert!(output.contains("owner_excerpt_mismatch"), "{output}");

    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_router_instruction_create(
        &cc_l0,
        &json!({"text": "notify me on Feishu", "source_turn_id": real_human_turn}),
    )
    else {
        panic!("verbatim span must succeed");
    };
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["instruction"]["text"], json!("notify me on Feishu"));

    // --- R9: fail-closed standing delegation + restart approval gate ---
    assert!(
        crate::engine::tools::coordination_runtime::check_owner_standing_delegation(
            &cc_no_root,
            "owner_settings"
        )
        .is_err(),
        "missing data_root must fail closed"
    );
    let approvals_path = db.root.join("lifecycle_approvals.json");
    // Scope mismatch fails closed.
    std::fs::write(
        &approvals_path,
        json!({
            "records": [],
            "delegations": {
                owner.to_string(): {
                    "state": "granted",
                    "scopes": ["owner_settings"],
                    "grantee": {"conversationId": "other-router", "bindingRevision": 1}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        crate::engine::tools::coordination_runtime::check_owner_standing_delegation(
            &cc_l0,
            "project_lifecycle"
        )
        .is_err(),
        "missing scope must fail closed"
    );
    assert!(
        crate::engine::tools::coordination_runtime::check_owner_standing_delegation(
            &cc_l0,
            "owner_settings"
        )
        .is_err(),
        "mismatched grantee conversationId must fail closed"
    );
    // Restart without approved lifecycle record must fail closed.
    std::fs::write(
        &approvals_path,
        json!({
            "records": [{"id": "req-1", "action": "restart", "status": "pending"}],
            "delegations": {
                owner.to_string(): {
                    "state": "granted",
                    "scopes": ["restart", "owner_settings", "project_lifecycle", "lead_authority"],
                    "grantee": {"conversationId": router_conv, "bindingRevision": 1}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let ToolRun::Finished {
        output,
        is_error: true,
    } = crate::engine::tools::coordination_runtime::tool_restart_server(
        &cc_l0,
        &json!({"reason": "deploy"}),
    )
    else {
        panic!("restart without approved record must fail");
    };
    assert!(output.contains("restart_approval_required"), "{output}");

    // --- R12: disallow projectPaths/readOnlyPaths, enforce DAG archive gate & owner-only unarchive ---
    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_router_project(
        &cc_l0,
        &json!({
            "action": "configure_router",
            "project_path": proj_str,
            "updates": {"projectPaths": ["/etc"], "readOnlyPaths": ["/tmp"]}
        }),
    )
    else {
        panic!("projectPaths/readOnlyPaths update must be refused");
    };
    assert!(output.contains("disallowed_setting_keys"), "{output}");

    // Archive with empty DAG must be refused.
    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_router_project(
        &cc_l0,
        &json!({"action": "archive", "project_path": proj_str, "reason": "done"}),
    )
    else {
        panic!("archive with no verified DAG must fail");
    };
    assert!(output.contains("archive_gate_refused"), "{output}");

    // Seed a fully Succeeded DAG node + commit head dagRevision=1 -> archive succeeds and stamps evidence_turn_id!
    crate::engine::tools::coordination_runtime::project_dispatch_commit(
        &client,
        owner,
        &proj_str,
        Some(0),
        Some(json!({"dagPump": {"dagRevision": 1}})),
        vec![json!({
            "collection": "task_nodes",
            "id": "node-1",
            "expected_version": 0,
            "value": {
                "nodeId": "node-1",
                "dagRevision": 1,
                "state": {
                    "status": "succeeded",
                    "worker_conv_id": "w-1",
                    "landed_sha": "abc123",
                    "completed_at_ms": 1_750_000_003_000i64,
                    "note": "tests passed"
                }
            }
        })],
        Some("seed-verified-dag"),
    )
    .unwrap();

    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_router_project(
        &cc_l0,
        &json!({
            "action": "archive",
            "project_path": proj_str,
            "reason": "verified done",
            "evidence_dag_revision": 1
        }),
    )
    else {
        panic!("archive with verified succeeded DAG must succeed");
    };
    let archived: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(archived["status"], json!("archived"));
    assert_eq!(
        archived["project_lifecycle"]["evidenceTurnId"],
        json!("turn-auth-reply")
    );

    // Autonomous resume of an Archived project must be refused (owner-only).
    let ToolRun::Finished {
        output,
        is_error: true,
    } = tool_router_project(
        &cc_l0,
        &json!({"action": "resume", "project_path": proj_str, "reason": "reopen"}),
    )
    else {
        panic!("autonomous un-archive must be refused");
    };
    assert!(output.contains("owner_required_to_unarchive"), "{output}");
}

#[test]
fn wave2_coalesces_busy_lead_wakes_into_lead_inbox_and_owner_scopes_watchdog_signals() {
    use crate::engine::tools::lead_inbox::{deliver_or_coalesce_lead_wake, list_unread_lead_inbox};
    use tofu_contracts::lead_inbox::{LeadInboxItem, LeadInboxKind, LEAD_INBOX_STATE_UNREAD};

    let owner = 19u64;
    let db = RcwDb::start("wave2-inbox", owner);
    let client = db.client();
    let router_conv = "router-wave2";
    let router_home = router_home_path(&db.root, owner);
    std::fs::create_dir_all(&router_home).unwrap();
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": router_conv,
                "user_id": owner,
                "title": "Global Router Wave2",
                "created_at": 1_750_000_000_000u64,
                "settings": {"model": "test-model", "projectPath": router_home, "sessionRole": "global_router_l0"},
            })
            .as_object(),
            Some("create-router-wave2"),
            None,
        )
        .unwrap();
    record_put(
        &client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &router_home),
        json!({
            "owner": owner,
            "projectPath": router_home,
            "conversationId": router_conv,
            "availability": "available",
        }),
        Some(0),
        "bind-router-wave2",
    )
    .unwrap();

    // Seed one active turn on router_conv so the Lead is busy.
    client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": router_conv,
                "user_id": owner,
                "command_id": "busy-turn-wave2",
                "input_projection": {"content": "working", "origin": {"initiator": "human"}},
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_000_500u64
            })
            .as_object(),
            Some("busy-turn-wave2"),
            None,
        )
        .unwrap();

    // Enqueue one pending queue item so has_queued is true even without a worker_job row.
    client
        .command(
            "queue.enqueue",
            json!({
                "conv_id": router_conv,
                "user_id": owner,
                "queue_id": "existing-q-1",
                "kind": "peer_msg",
                "priority": 60,
                "message": {"text": "seed", "input_actor": "virtual_user"},
                "config": {},
                "created_at_ms": 1_750_000_000_600u64,
            })
            .as_object(),
            Some("seed-q-wave2"),
            None,
        )
        .unwrap();

    // Burst 3 worker settlements + 2 repeated watchdog notices onto the busy Lead.
    let storage = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: "watchdog-wave2",
        task_id: "task-wd-w2",
        turn_id: "turn-wd-w2",
        call_id: "call-wd-w2",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_wd = CoordinationContext {
        storage: &storage,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::Watchdog,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    for i in 1..=3 {
        let item = LeadInboxItem {
            owner_user_id: owner as i64,
            target_conv_id: router_conv.to_owned(),
            semantic_key: format!("worker_settled:asgn-{i}"),
            kind: LeadInboxKind::WorkerSettled,
            priority: LeadInboxKind::WorkerSettled.default_priority(),
            source_conv_id: Some(format!("worker-{i}")),
            subject_id: format!("asgn-{i}"),
            title: format!("Worker asgn-{i} completed"),
            summary: format!("Summary {i}"),
            payload: json!({"assignmentId": format!("asgn-{i}")}),
            coalesced_count: 1,
            first_seen_ms: 1_750_000_001_000 + i,
            last_seen_ms: 1_750_000_001_000 + i,
            state: LEAD_INBOX_STATE_UNREAD.to_owned(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        };
        let res = deliver_or_coalesce_lead_wake(
            &client,
            owner,
            router_conv,
            item,
            "worker settled",
            "direct fallback",
            serde_json::Map::new(),
            &format!("w-cmd-{i}"),
        )
        .unwrap();
        assert_eq!(res["coalesced"], json!(true), "{res}");
    }
    for _ in 0..2 {
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_watchdog_notify_router(
            &cc_wd,
            &json!({"subject": "Provider degraded", "summary": "429 burst", "severity": "warning"}),
        )
        else {
            panic!("watchdog_notify_router must succeed");
        };
        assert!(output.contains("coalesced_inbox"), "{output}");
    }

    // Verify all 4 semantic items are durable in lead.inbox.v1 (watchdog notice coalesced_count == 2)
    // and queue.list grew by at most 1 coalesced lead-inbox-wake token (NOT 5 separate turns!).
    let unread = list_unread_lead_inbox(&client, owner as i64, router_conv).unwrap();
    assert_eq!(unread.len(), 4, "{unread:?}");
    let wd_item = unread
        .iter()
        .find(|i| i.kind == LeadInboxKind::LeadBlocked)
        .expect("watchdog notice item");
    assert_eq!(wd_item.coalesced_count, 2);

    let q_rows = client
        .query(
            "queue.list",
            json!({"user_id": owner, "conv_id": router_conv, "mode": "preview"}).as_object(),
            None,
            None,
        )
        .unwrap();
    let q_len = q_rows
        .as_array()
        .or_else(|| q_rows.get("items").and_then(Value::as_array))
        .map(Vec::len)
        .unwrap_or(0);
    assert!(
        q_len <= 2,
        "5 busy-lead events must coalesce to at most 1 extra wake queue item (seed + 1 wake), got {q_len}: {q_rows}"
    );

    // Owner-scoped watchdog.signals.v1 key + owner payload + auto-resolve!
    emit_watchdog_fault_signal(
        &client,
        owner,
        "turn_failure",
        "conv-sig-w2",
        "timeout",
        "timed out",
    );
    let rows = crate::engine::tools::coordination_runtime::record_list_all(
        &client,
        owner,
        "watchdog.signals.v1",
        Some("sig:"),
    )
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let sig_key = rows[0]["key"].as_str().unwrap();
    assert!(
        sig_key.starts_with(&format!("sig:{owner}:turn_failure:")),
        "signal key must embed owner while keeping sig: prefix: {sig_key}"
    );
    assert_eq!(rows[0]["value"]["owner"], json!(owner));
    let resolved = auto_resolve_conversation_fault_signals(&client, owner, "conv-sig-w2", "ok");
    assert_eq!(resolved, 1);
}

#[test]
fn get_router_projects_includes_semantic_summaries_and_owner_workspace_roots() {
    let db = RcwDb::start("router-atlas", 7);
    let client = db.client();
    let owner = db.owner_id;

    let umbrella = db.root.join("portfolio-umbrella");
    let knowledge = umbrella.join("knowledge-restored");
    let acl_dir = umbrella.join("acl2027-papers");
    std::fs::create_dir_all(knowledge.join(".tofu/memory")).unwrap();
    std::fs::create_dir_all(&acl_dir).unwrap();
    std::fs::write(
        knowledge.join(".tofu/memory/STATE.md"),
        "# Knowledge Track\nOwns 3 RAG papers in knowledge-restored.\n",
    )
    .unwrap();
    std::fs::write(
        umbrella.join("README.md"),
        "# Research Portfolio\nUmbrella workspace across all ACL 2027 repositories.\n",
    )
    .unwrap();
    std::fs::write(umbrella.join("PAPER_PORTFOLIO.md"), "# Master Index\n").unwrap();

    let data_root = db.root.join("data");
    std::fs::create_dir_all(data_root.join("config")).unwrap();
    std::fs::write(
        data_root.join("config").join("folders.json"),
        json!([
            {"ownerUserId": owner, "name": "recover", "projectPath": umbrella.to_string_lossy()},
            {"ownerUserId": owner, "name": "knowledge", "projectPath": knowledge.to_string_lossy()},
            {"ownerUserId": 99, "name": "other-owner", "projectPath": acl_dir.to_string_lossy()},
        ])
        .to_string(),
    )
    .unwrap();

    let k_norm = crate::engine::tools::coordination_runtime::normalize_project_path(
        &knowledge.to_string_lossy(),
    );
    let bind_key = binding_key(owner, &k_norm);
    client
        .command(
            "record.put",
            json!({
                "namespace": COORDINATION_BINDING_NAMESPACE,
                "key": bind_key,
                "user_id": owner,
                "value": {
                    "projectPath": k_norm,
                    "conversationId": "coord-knowledge",
                    "lifecycleState": "active",
                },
            })
            .as_object(),
            Some("bind-knowledge-atlas"),
            None,
        )
        .unwrap();

    let st = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: "router-home-conv",
        task_id: "task-atlas",
        turn_id: "turn-atlas",
        call_id: "call-atlas",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &st,
        role: SessionRole::GlobalRouterL0,
        workspace: &data_root,
        data_root: Some(&data_root),
        bound_project_path: None,
        registry: None,
        human_gates: None,
        channel_outbox_wake: None,
    };

    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_get_router_projects(&cc, &json!({}))
    else {
        panic!("get_router_projects must succeed");
    };
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["count"], json!(1), "{parsed}");
    let summary = parsed["projects"][0]["summary"].as_str().unwrap_or("");
    assert!(
        summary.contains("Knowledge Track") && summary.contains("RAG papers"),
        "{parsed}"
    );

    let ws_roots = parsed["workspace_roots"]
        .as_array()
        .expect("workspace_roots");
    assert_eq!(
        ws_roots.len(),
        2,
        "must exclude other owner roots: {ws_roots:?}"
    );
    let recover = ws_roots
        .iter()
        .find(|r| r["name"] == "recover")
        .expect("recover umbrella root");
    assert_eq!(recover["bound"], json!(false));
    assert!(
        recover["summary"]
            .as_str()
            .unwrap_or("")
            .contains("Research Portfolio"),
        "{recover}"
    );
    let entries: Vec<&str> = recover["entries"]
        .as_array()
        .expect("umbrella top-level entries")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(entries.contains(&"acl2027-papers/"), "{entries:?}");
    assert!(entries.contains(&"PAPER_PORTFOLIO.md"), "{entries:?}");
}
