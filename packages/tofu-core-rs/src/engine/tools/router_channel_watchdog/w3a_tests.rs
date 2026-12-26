use std::io::{BufRead, BufReader, PipeWriter};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde_json::{json, Value};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

use super::super::channel_threads::channel_role_gate;
use super::super::{
    tool_channel_configure_thread, tool_channel_outbox, tool_channel_outbox_approve,
    tool_channel_send, tool_router_instruction_cancel, tool_router_instruction_create,
    tool_router_instruction_list, tool_router_portfolio, tool_watchdog_schedule_recheck,
    CHANNELS_NAMESPACE,
};
use crate::engine::tools::coordination_runtime::{record_get, record_put, CoordinationContext};
use crate::engine::tools::storage_tools::StorageToolContext;
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

const RCW_W3A_SECRET: &[u8] = b"w3a-rcw-test-secret-0123456789abcdef";
static RCW_W3A_SEQ: AtomicU64 = AtomicU64::new(1);

struct RcwW3aDb {
    root: PathBuf,
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner: u64,
}

impl RcwW3aDb {
    fn start(label: &str, owner: u64) -> Self {
        let seq = RCW_W3A_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("tofu-w3a-rcw-{label}-{}-{seq}", std::process::id()));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&root).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut RCW_W3A_SECRET.to_vec()).unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            let _ = serve_supervised(cfg, reader, &mut writer);
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let info: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            lease: Some(lease),
            worker: Some(worker),
            port: info["port"].as_u64().unwrap() as u16,
            owner,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                RCW_W3A_SECRET,
                self.owner,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for RcwW3aDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn parse_tool_json(run: ToolRun) -> (bool, Value) {
    match run {
        ToolRun::Finished { output, is_error } => {
            let val = serde_json::from_str(&output).unwrap_or_else(|_| json!({"raw": output}));
            (is_error, val)
        }
        ToolRun::RefusedBeforeEntry { reason } => (true, json!({"refused": reason})),
        other => (true, json!({"other": format!("{other:?}")})),
    }
}

fn seed_turn_pair(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    cmd_id: &str,
    input_projection: Value,
    input_actor: Option<&str>,
) -> (String, String) {
    let mut payload = json!({
        "conversation_id": conv_id,
        "user_id": owner,
        "command_id": cmd_id,
        "input_projection": input_projection,
        "config": {"model": "test-model", "sessionRole": "global_router_l0"},
        "now": 1_750_000_000_000u64,
        "conversation_defaults": {"allowCreate": true, "title": conv_id, "settings": {}},
    });
    if let Some(actor) = input_actor {
        payload["input_actor"] = json!(actor);
    }
    let res = client
        .command("turn.create_pair", payload.as_object(), Some(cmd_id), None)
        .unwrap();
    let human_tid = res["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let reply_tid = res["turn"]["turnId"].as_str().unwrap().to_owned();
    (human_tid, reply_tid)
}

#[test]
fn channel_send_id_authority_review_confinement_approval_and_thread_mode_invariants() {
    // 1. SessionRole::Unspecified is refused channel access.
    assert!(matches!(
        channel_role_gate(SessionRole::Unspecified, false),
        Err(ToolRun::RefusedBeforeEntry { .. })
    ));
    assert!(matches!(
        channel_role_gate(SessionRole::Unspecified, true),
        Err(ToolRun::RefusedBeforeEntry { .. })
    ));

    let owner = 61u64;
    let db = RcwW3aDb::start("ch-sec", owner);
    let client = db.client();
    let conv_id = "router-ch-61";

    // Seed account + auto-reply thread `dx:gid:101` + draft thread `dx:gid:202`.
    record_put(
        &client,
        owner,
        CHANNELS_NAMESPACE,
        &format!("u{owner}/account/dx"),
        json!({
            "channel": "dx",
            "enabled": true,
            "identity": {"id": "u-61", "name": "Owner"},
            "commandChat": "dx:uid:900",
        }),
        Some(0),
        "seed-acc-61",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        CHANNELS_NAMESPACE,
        &format!("u{owner}/thread/dx:gid:101"),
        json!({"key": "dx:gid:101", "kind": "gid", "title": "Team", "mode": "watch", "replyPolicy": "auto", "outboxSeq": 0}),
        Some(0),
        "seed-th-101",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        CHANNELS_NAMESPACE,
        &format!("u{owner}/thread/dx:gid:202"),
        json!({"key": "dx:gid:202", "kind": "gid", "title": "Other", "mode": "watch", "replyPolicy": "draft", "outboxSeq": 0}),
        Some(0),
        "seed-th-202",
    )
    .unwrap();

    fn make_cc<'a>(
        client: &'a Arc<StorageV2Client>,
        owner: u64,
        conv_id: &'a str,
        turn_id: &'a str,
        call_id: &'a str,
        root: &'a std::path::Path,
    ) -> (StorageToolContext<'a>, &'a std::path::Path) {
        let storage = StorageToolContext {
            client,
            owner_user_id: owner,
            conversation_id: conv_id,
            task_id: "t-ch-61",
            turn_id,
            call_id,
            frame_id: 0,
            pending_subframe_folds: None,
        };
        (storage, root)
    }

    // 2. Nonhuman turn CANNOT spoof `authority: "owner"` onto an `auto` thread; ID matches `outbox_item_id`.
    let (st_nh, ws) = make_cc(
        &client,
        owner,
        conv_id,
        "missing-turn-id",
        "c-spoof",
        db.root.as_path(),
    );
    let cc_nh = CoordinationContext {
        storage: &st_nh,
        workspace: ws,
        data_root: Some(ws),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let (err, spoofed) = parse_tool_json(tool_channel_send(
        &cc_nh,
        &json!({
            "thread": "dx:gid:101",
            "text": "Trying to spoof owner authority",
            "idempotency_key": "idem-spoof-1",
            "authority": "owner",
        }),
    ));
    assert!(!err, "{spoofed}");
    let expected_id = tofu_channels_router::channels::runtime::outbox_item_id(
        owner as i64,
        "dx:gid:101",
        "idem-spoof-1",
    );
    assert_eq!(spoofed["item_id"], json!(expected_id));
    assert_eq!(expected_id.len(), 34);
    assert_eq!(
        spoofed["state"],
        json!("draft"),
        "spoofed owner authority on nonhuman turn must stay draft: {spoofed}"
    );
    let draft_id = spoofed["item_id"].as_str().unwrap().to_owned();
    let code = spoofed["approval_code"].as_str().unwrap().to_owned();

    // 3. Self-approval without human turn / approval code MUST fail closed.
    let (err, self_appr) = parse_tool_json(tool_channel_outbox_approve(
        &cc_nh,
        &json!({"item_id": draft_id, "decision": "approve"}),
    ));
    assert!(
        err && self_appr["error"] == json!("approval_code_required"),
        "{self_appr}"
    );

    // Human turn NOT naming the approval code MUST also fail closed.
    let conv_nc = "router-ch-61-nc";
    let (_, reply_no_code) = seed_turn_pair(
        &client,
        owner,
        conv_nc,
        "pair-no-code",
        json!({"content": "looks good to me", "origin": {"initiator": "human"}}),
        None,
    );
    let (st_nc, ws) = make_cc(
        &client,
        owner,
        conv_nc,
        &reply_no_code,
        "c-nc",
        db.root.as_path(),
    );
    let cc_nc = CoordinationContext {
        storage: &st_nc,
        workspace: ws,
        data_root: Some(ws),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let (err, no_code_res) = parse_tool_json(tool_channel_outbox_approve(
        &cc_nc,
        &json!({"item_id": draft_id, "decision": "approve"}),
    ));
    assert!(
        err && no_code_res["error"] == json!("approval_code_required"),
        "{no_code_res}"
    );

    // Genuine human turn naming the approval code succeeds with `decision.by == "owner_message"`.
    let conv_ok = "router-ch-61-ok";
    let (human_ok_tid, reply_ok_tid) = seed_turn_pair(
        &client,
        owner,
        conv_ok,
        "pair-with-code",
        json!({"content": format!("批准 {code}"), "origin": {"initiator": "human"}}),
        None,
    );
    let (st_ok, ws) = make_cc(
        &client,
        owner,
        conv_ok,
        &reply_ok_tid,
        "c-ok",
        db.root.as_path(),
    );
    let cc_ok = CoordinationContext {
        storage: &st_ok,
        workspace: ws,
        data_root: Some(ws),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let (err, approved) = parse_tool_json(tool_channel_outbox_approve(
        &cc_ok,
        &json!({"item_id": draft_id, "decision": "approve"}),
    ));
    assert!(!err, "{approved}");
    assert_eq!(approved["item"]["state"], json!("queued"));
    let raw_item = record_get(
        &client,
        owner,
        CHANNELS_NAMESPACE,
        &format!("u{owner}/outbox/{draft_id}"),
    )
    .unwrap()["value"]
        .clone();
    assert_eq!(raw_item["decision"]["by"], json!("owner_message"));
    assert_eq!(raw_item["decision"]["turnId"], json!(human_ok_tid));

    // 4. Third-party channel review turn rejects unfiltered `channel_outbox` and cross-thread sends.
    let conv_rev = "router-ch-61-rev";
    let (_, reply_rev_tid) = seed_turn_pair(
        &client,
        owner,
        conv_rev,
        "pair-channel-rev",
        json!({
            "content": "External message from Bob",
            "origin": {
                "initiator": "channel",
                "channel": {
                    "channel": "dx",
                    "thread": "dx:gid:101",
                    "eventIds": ["dx:gid:101/999"],
                    "title": "Team"
                }
            }
        }),
        Some("virtual_user"),
    );
    let (st_rev, ws) = make_cc(
        &client,
        owner,
        conv_rev,
        &reply_rev_tid,
        "c-rev",
        db.root.as_path(),
    );
    let cc_rev = CoordinationContext {
        storage: &st_rev,
        workspace: ws,
        data_root: Some(ws),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let (err, unfiltered) = parse_tool_json(tool_channel_outbox(&cc_rev, &json!({})));
    assert!(
        err && unfiltered["error"] == json!("outside_review"),
        "{unfiltered}"
    );
    let (err, wrong_thread) = parse_tool_json(tool_channel_outbox(
        &cc_rev,
        &json!({"thread": "dx:gid:202"}),
    ));
    assert!(
        err && wrong_thread["error"] == json!("outside_review"),
        "{wrong_thread}"
    );
    let (err, ok_thread) = parse_tool_json(tool_channel_outbox(
        &cc_rev,
        &json!({"thread": "dx:gid:101"}),
    ));
    assert!(!err, "{ok_thread}");
    let (err, att_refused) = parse_tool_json(tool_channel_send(
        &cc_rev,
        &json!({
            "thread": "dx:gid:101",
            "text": "Reply with attachment",
            "attachments": [{"path": "/tmp/a.txt"}]
        }),
    ));
    assert!(
        err && att_refused["error"] == json!("attachments_not_allowed"),
        "{att_refused}"
    );

    // 5. `channel_configure_thread` strictly enforces contract `watch|mentions|ignore`.
    for bad_mode in ["auto", "off", "mention"] {
        let (err, res) = parse_tool_json(tool_channel_configure_thread(
            &cc_ok,
            &json!({"thread": "dx:gid:101", "mode": bad_mode}),
        ));
        assert!(
            err && res["error"] == json!("invalid_mode"),
            "{bad_mode}: {res}"
        );
    }
    for good_mode in ["watch", "mentions", "ignore"] {
        let (err, res) = parse_tool_json(tool_channel_configure_thread(
            &cc_ok,
            &json!({"thread": "dx:gid:101", "mode": good_mode}),
        ));
        assert!(!err, "{good_mode}: {res}");
    }
}

#[test]
fn router_governance_enforces_roles_finality_portfolio_invariants_and_watchdog_utc_schedule() {
    let owner = 62u64;
    let db = RcwW3aDb::start("gov-wd", owner);
    let client = db.client();
    let conv_id = "router-gov-62";

    let (human_tid, reply_tid) = seed_turn_pair(
        &client,
        owner,
        conv_id,
        "pair-gov-1",
        json!({"content": "Always notify owner on P0 incidents.", "origin": {"initiator": "human"}}),
        None,
    );

    let st_l0 = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: conv_id,
        task_id: "t-gov-62",
        turn_id: &reply_tid,
        call_id: "c-gov-1",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_l0 = CoordinationContext {
        storage: &st_l0,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let cc_l1 = CoordinationContext {
        storage: &st_l0,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };

    // 1. Non-L0 refused on portfolio & instruction tools.
    for run in [
        tool_router_portfolio(&cc_l1, &json!({"action": "list"})),
        tool_router_instruction_list(&cc_l1, &json!({})),
        tool_router_instruction_cancel(&cc_l1, &json!({"instruction_id": "any"})),
    ] {
        assert!(matches!(run, ToolRun::RefusedBeforeEntry { .. }), "{run:?}");
    }

    // 2. Cancelled instruction CANNOT be resurrected via `resume`.
    let (err, created) = parse_tool_json(tool_router_instruction_create(
        &cc_l0,
        &json!({"text": "Always notify owner on P0 incidents.", "source_turn_id": human_tid}),
    ));
    assert!(!err, "{created}");
    let iid = created["instruction_id"].as_str().unwrap().to_owned();
    let (err, cancelled) = parse_tool_json(tool_router_instruction_cancel(
        &cc_l0,
        &json!({"instruction_id": iid, "action": "cancel"}),
    ));
    assert!(!err, "{cancelled}");
    let (err, resurrected) = parse_tool_json(tool_router_instruction_cancel(
        &cc_l0,
        &json!({"instruction_id": iid, "action": "resume"}),
    ));
    assert!(
        err && resurrected["error"] == json!("instruction_already_cancelled"),
        "{resurrected}"
    );

    // 3. Portfolio enforces approval.required, killCondition, and terminal finality.
    let (err, opp) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({
            "action": "upsert",
            "opportunity_id": "opp-gov-1",
            "title": "Latency optimization",
            "approval": {"required": true},
            "killCondition": {"metric": "p99_ms", "comparator": ">", "threshold": 200.0},
        }),
    ));
    assert!(!err, "{opp}");

    // Starting before human approval MUST fail.
    let (err, unapproved_start) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({"action": "update_state", "opportunity_id": "opp-gov-1", "state": "started"}),
    ));
    assert!(
        err && unapproved_start["error"] == json!("owner_approval_required"),
        "{unapproved_start}"
    );

    // Approve with genuine human turn -> start succeeds.
    let (err, approved) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({"action": "approve", "opportunity_id": "opp-gov-1", "source_turn_id": human_tid}),
    ));
    assert!(!err, "{approved}");
    let (err, started) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({"action": "update_state", "opportunity_id": "opp-gov-1", "state": "started"}),
    ));
    assert!(!err, "{started}");

    // Transitioning directly to `delivered` when `killCondition` triggers MUST fail.
    let (err, killed) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({
            "action": "update_state",
            "opportunity_id": "opp-gov-1",
            "state": "delivered",
            "metric_value": 350.0,
        }),
    ));
    assert!(
        err && killed["error"] == json!("kill_condition_triggered"),
        "{killed}"
    );

    // `settle` when `killCondition` triggers closes as terminal `negative`; subsequent mutation MUST fail.
    let (err, settled_neg) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({
            "action": "settle",
            "opportunity_id": "opp-gov-1",
            "metric_value": 350.0,
        }),
    ));
    assert!(!err, "{settled_neg}");
    assert_eq!(settled_neg["opportunity"]["state"], json!("negative"));
    assert_eq!(
        settled_neg["opportunity"]["outcome"]["reason"],
        json!("kill_condition")
    );
    let (err, mutated_terminal) = parse_tool_json(tool_router_portfolio(
        &cc_l0,
        &json!({"action": "update_state", "opportunity_id": "opp-gov-1", "state": "started"}),
    ));
    assert!(
        err && mutated_terminal["error"] == json!("opportunity_terminal"),
        "{mutated_terminal}"
    );

    // 4. Watchdog recheck emits explicit UTC epoch-ms `@once:<ms>` + `due_at_utc` AND keeps dedup.
    let st_wd = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: "wd-62",
        task_id: "t-wd-62",
        turn_id: "turn-wd-62",
        call_id: "c-wd-1",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc_wd = CoordinationContext {
        storage: &st_wd,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::Watchdog,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let (err, rc1) = parse_tool_json(tool_watchdog_schedule_recheck(
        &cc_wd,
        &json!({"delay_minutes": 15, "reason": "check recovery", "idempotency_key": "k-utc"}),
    ));
    assert!(!err, "{rc1}");
    let sched = rc1["recheck"]["schedule"].as_str().unwrap();
    assert!(
        sched.starts_with("@once:"),
        "expected @once:<ms>, got {sched}"
    );
    let due_ms: u64 = sched.strip_prefix("@once:").unwrap().parse().unwrap();
    assert!(due_ms > 1_700_000_000_000);
    assert!(rc1["recheck"]["due_at_utc"]
        .as_str()
        .unwrap()
        .ends_with('Z'));

    let (err, rc2) = parse_tool_json(tool_watchdog_schedule_recheck(
        &cc_wd,
        &json!({"delay_minutes": 25, "reason": "covered by earlier wake"}),
    ));
    assert!(!err, "{rc2}");
    assert_eq!(rc2["deduplicated"], json!(true));
    assert_eq!(rc2["recheck"]["task_id"], rc1["recheck"]["task_id"]);
}
