use super::channel_threads::channel_role_gate;
use super::watchdog_snapshot::{
    compact_signal_projection, format_once_schedule_utc, is_conversation_turn_fault_signal,
    parse_iso_utc_to_ms, parse_timestamp_value_to_ms, signal_conversation_id, signal_last_seen_ms,
};
use super::{
    auto_resolve_conversation_fault_signals, drain_pending_watchdog_messages,
    emit_watchdog_fault_signal, record_watchdog_review_watermark, tool_channel_threads,
    tool_router_instruction_cancel, tool_router_instruction_create, tool_router_instruction_list,
    tool_router_portfolio, tool_watchdog_message, tool_watchdog_notify_router,
    tool_watchdog_snapshot,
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
    assert_eq!(
        channel_role_gate(SessionRole::Unspecified, false),
        Ok(false)
    );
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

    let ToolRun::Finished {
        output: cr_out,
        is_error: false,
    } = tool_router_instruction_create(
        &cc_l0,
        &json!({"trigger": "nightly CI fails", "action": "alert owner"}),
    )
    else {
        panic!("instruction create must succeed");
    };
    let cr_val: Value = serde_json::from_str(&cr_out).unwrap();
    let instr_id = cr_val["instruction_id"].as_str().unwrap().to_owned();
    assert_eq!(
        cr_val["instruction"]["text"],
        "When nightly CI fails: alert owner"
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
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "conv-router-1",
                "user_id": 7,
                "title": "Global Router",
                "created_at": 1_700_000_000_000u64,
                "settings": {"model": "test-model"},
            })
            .as_object(),
            Some("create-conv-router-1"),
            None,
        )
        .unwrap();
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
    assert!(is_ephemeral_probe_conversation_id("probe-smoke-1"));
    assert!(is_ephemeral_probe_conversation_id("ag-auto-99"));
    assert!(is_ephemeral_probe_conversation_id("codex-live-verify-42"));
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
        "worker-real-1",
        "upstream_error",
        "real worker error",
    );
    let rows = record_list_all(&client, 7, WATCHDOG_SIGNALS_NAMESPACE, Some("sig:")).unwrap();
    assert_eq!(rows.len(), 1, "only real worker signal should be stored");
    assert_eq!(rows[0]["value"]["conversation_id"], "worker-real-1");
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
