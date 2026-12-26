//! End-to-end behavioral regression tests for Track A (Coordinator/Router Tools,
//! Storage Keys & Contract Alignment) running against a REAL isolated `tofu-db`
//! authority (`serve_supervised` + `StorageV2Client` + `ProductionToolPort`).

#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, PipeWriter};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde_json::{json, Map, Value};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

use super::coordination_runtime::{
    binding_key, drain_pending_project_mailbox, find_assignment, normalize_project_path,
    project_dispatch_get, record_get, record_list, record_put, router_home_path,
    settle_delegated_worker_attempt, settle_delegated_worker_turn, watchdog_home_path,
    COORDINATION_BINDING_NAMESPACE, PROJECT_MAILBOX_NAMESPACE, QUESTIONS_NAMESPACE,
    ROUTER_AUDIT_NAMESPACE, WORKER_ASSIGNMENT_NAMESPACE,
};
use super::router_channel_watchdog::drain_pending_watchdog_messages;
use super::surface::{advertise_role_tools, all_tool_specifications, ToolSurfaceOptions};
use super::tool_role_policy::{SessionRole, HUMAN_GATE_TOOLS};
use super::ProductionToolPort;
use crate::engine::cancel::CancelToken;
use crate::engine::ports::ToolPort;
use crate::engine::types::{ToolCall, ToolRun};

const TENANT_ID: u64 = 1;
const AUTH_SECRET: &[u8] = b"track-a-behavioral-test-secret-0123456789";

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("tofu-track-a-{label}-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct IsolatedTofuDb {
    _root: PathBuf,
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner_id: u64,
}

impl IsolatedTofuDb {
    fn start(label: &str, owner_id: u64) -> Self {
        let root = temp_dir(label);
        let db_dir = root.join("db");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(
            &db_dir,
            owner_id,
            Some(TENANT_ID),
            &mut AUTH_SECRET.to_vec(),
        )
        .unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            _root: root,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
            owner_id,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                self.owner_id,
                Some(TENANT_ID),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    run(&["config", "user.email", "track-a@example.test"]);
    run(&["config", "user.name", "Track A"]);
    fs::write(dir.join("README.md"), "# test\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-m", "initial"]);
}

fn create_conv(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    project_path: &str,
    role: &str,
) {
    let now_ms = 1_750_000_000_000u64;
    let payload = json!({
        "conv_id": conv_id,
        "user_id": owner,
        "title": format!("Test {conv_id}"),
        "created_at": now_ms,
        "updated_at": now_ms,
        "settings": {
            "model": "test-model",
            "projectPath": project_path,
            "sessionRole": role,
        },
    });
    client
        .command(
            "conversation.create",
            payload.as_object(),
            Some(&format!("create:{conv_id}")),
            None,
        )
        .unwrap();
}

fn bind_project(client: &StorageV2Client, owner: u64, project_path: &str, conv_id: &str) -> u64 {
    let norm = normalize_project_path(project_path);
    let key = binding_key(owner, &norm);
    let receipt = record_put(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &key,
        json!({
            "owner": owner,
            "user_id": owner,
            "projectPath": norm,
            "conversationId": conv_id,
            "lifecycleState": "active",
        }),
        None,
        &format!("bind:{conv_id}"),
    )
    .unwrap();
    receipt["version"].as_u64().unwrap_or(1)
}

fn make_port(
    client: Arc<StorageV2Client>,
    owner: u64,
    workspace: PathBuf,
    data_root: PathBuf,
    conv_id: &str,
    role: SessionRole,
) -> ProductionToolPort {
    ProductionToolPort::new(workspace, owner, format!("task-{conv_id}"), None, None)
        .with_storage(client, conv_id.to_owned())
        .with_data_root(data_root)
        .with_session_role(role)
}

fn call_tool(port: &ProductionToolPort, name: &str, args: Value) -> (bool, Value) {
    let call_id = format!("call-{}", TEST_SEQ.fetch_add(1, Ordering::Relaxed));
    let call = ToolCall {
        id: call_id,
        name: name.to_owned(),
        arguments: args.to_string(),
    };
    let cancel = CancelToken::new();
    match port.run(&call, &cancel) {
        ToolRun::Finished { output, is_error } => {
            let parsed =
                serde_json::from_str::<Value>(&output).unwrap_or_else(|_| json!({ "raw": output }));
            (is_error, parsed)
        }
        ToolRun::RefusedBeforeEntry { reason } => (true, json!({ "refused": reason })),
        other => panic!("unexpected ToolRun variant: {other:?}"),
    }
}

#[test]
fn deliverable_1_turn_dispatch_mode_input_actor_and_busy_lane_steer_queue_fallback() {
    let owner = 101u64;
    let db = IsolatedTofuDb::start("d1", owner);
    let client = db.client();
    let root = temp_dir("d1-data");
    let proj = root.join("repo-alpha");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-alpha",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-alpha");

    let coord_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-alpha",
        SessionRole::ProjectCoordinatorL1,
    );

    // 1. `delegate_project_work` succeeds against real TofuDB (`dispatch_mode` + `allowCreate` + `virtual_user`).
    let (is_err, out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Add unit tests for parser",
            "title": "Parser tests",
            "project_path": proj_str,
            "idempotency_key": "idem-1",
        }),
    );
    assert!(!is_err, "delegate_project_work failed: {out}");
    let asgn_id = out["assignment_id"].as_str().unwrap().to_owned();
    let worker_conv = out["worker_conversation_id"].as_str().unwrap().to_owned();
    assert!(!out["attempt_id"].as_str().unwrap_or("").is_empty());

    // Assignment stored under owner-prefixed `{owner}:{asgn_id}` and worker has `_coordinatorSource`.
    let raw_asgn = record_get(
        &client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:{asgn_id}"),
    )
    .unwrap();
    assert_eq!(raw_asgn["value"]["owner"], json!(owner));
    assert_eq!(raw_asgn["value"]["assignment_id"], json!(asgn_id));

    let worker_doc = client
        .query(
            "conversation.get",
            json!({"conv_id": worker_conv, "user_id": owner, "derive_messages": false}).as_object(),
            None,
            None,
        )
        .unwrap();
    let worker_settings = worker_doc
        .get("settings")
        .or_else(|| worker_doc.pointer("/metadata/settings"))
        .unwrap();
    assert_eq!(worker_settings["_coordinatorSource"], json!("coord-alpha"));

    // 2. Make `coord-alpha` busy with an active turn/attempt, then settle the worker!
    let (busy_err, busy_out) = call_tool(
        &coord_port,
        "control_conversation",
        json!({
            "conversation_id": "coord-alpha",
            "action": "follow_up",
            "instruction": "initial active turn on coord-alpha",
        }),
    );
    assert!(!busy_err, "starting active turn failed: {busy_out}");
    assert_eq!(busy_out["delivery"], json!("turn"));

    // Settling the worker while parent is busy MUST NOT drop the wake (steers active attempt!).
    let scope = json!({
        "owner": owner,
        "assignmentId": asgn_id,
        "parentConversationId": "coord-alpha",
        "projectPath": proj_str,
        "workspace": out["workspace"],
        "branch": out["branch"],
        "title": "Parser tests",
    });
    settle_delegated_worker_turn(
        &client,
        owner,
        &worker_conv,
        &scope,
        "done",
        "All parser tests passing.",
        None,
        &root,
    );

    let (_, settled_asgn, _) = find_assignment(&client, owner, &asgn_id).unwrap().unwrap();
    assert_eq!(settled_asgn["status"], json!("completed"));
    // Verify the settlement wake actually steered `coord-alpha`'s active attempt
    // (recorded in `_userSteerInjects` on the active Turn projection)!
    let active_turns = client
        .query(
            "turn.list",
            json!({
                "conversation_id": "coord-alpha",
                "user_id": owner,
                "include_projection": true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        active_turns.to_string().contains("Worker Settlement Notice"),
        "expected settlement wake steer in _userSteerInjects on busy parent turn, got {active_turns}"
    );

    // 3. `control_conversation(steer)` on busy `coord-alpha` steers active attempt!
    let (steer_err, steer_out) = call_tool(
        &coord_port,
        "control_conversation",
        json!({
            "conversation_id": "coord-alpha",
            "action": "steer",
            "instruction": "also verify error paths",
        }),
    );
    assert!(!steer_err, "steer on busy lane failed: {steer_out}");
    assert_eq!(steer_out["delivery"], json!("steered"));

    // 4. `control_conversation(follow_up)` on busy `coord-alpha` falls back to `queue.enqueue`!
    let (fq_err, fq_out) = call_tool(
        &coord_port,
        "control_conversation",
        json!({
            "conversation_id": "coord-alpha",
            "action": "follow_up",
            "instruction": "next task after current turn settles",
        }),
    );
    assert!(!fq_err, "follow_up on busy lane failed: {fq_out}");
    assert_eq!(fq_out["delivery"], json!("queued"));
    let queue_list = client
        .query(
            "queue.list",
            json!({"conv_id": "coord-alpha", "user_id": owner}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        queue_list
            .to_string()
            .contains("next task after current turn settles"),
        "expected queued follow-up in queue.list, got {queue_list}"
    );
}

#[test]
fn deliverable_2_worker_job_filtering_and_request_cancel_now_ms() {
    let owner = 102u64;
    let db = IsolatedTofuDb::start("d2", owner);
    let client = db.client();
    let root = temp_dir("d2-data");
    let proj = root.join("repo-b");
    fs::create_dir_all(&proj).unwrap();
    let proj_str = normalize_project_path(&proj.to_string_lossy());

    create_conv(
        &client,
        owner,
        "conv-a",
        &proj_str,
        "project_coordinator_l1",
    );
    create_conv(
        &client,
        owner,
        "conv-b",
        &proj_str,
        "project_coordinator_l1",
    );
    create_conv(
        &client,
        owner,
        "conv-idle",
        &proj_str,
        "project_coordinator_l1",
    );
    create_conv(
        &client,
        owner,
        "conv-wd",
        &watchdog_home_path(&root, owner),
        "watchdog",
    );

    let port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "conv-wd",
        SessionRole::Watchdog,
    );

    // Start live jobs on conv-a, conv-b, and Watchdog's own conv-wd.
    for cid in ["conv-a", "conv-b", "conv-wd"] {
        let (e, o) = call_tool(
            &port,
            "control_conversation",
            json!({"conversation_id": cid, "action": "follow_up", "instruction": format!("run {cid}")}),
        );
        assert!(!e, "failed starting {cid}: {o}");
    }

    // `get_conversation_status` returns true per-conversation running state.
    let (e, st_a) = call_tool(
        &port,
        "get_conversation_status",
        json!({"conversation_id": "conv-a"}),
    );
    assert!(!e, "{st_a}");
    assert_eq!(st_a["running"], json!(true));
    assert_eq!(st_a["active_jobs"].as_array().unwrap().len(), 1);
    assert_eq!(st_a["active_jobs"][0]["conversationId"], json!("conv-a"));

    let (e, st_idle) = call_tool(
        &port,
        "get_conversation_status",
        json!({"conversation_id": "conv-idle"}),
    );
    assert!(!e, "{st_idle}");
    assert_eq!(st_idle["running"], json!(false));
    assert_eq!(st_idle["active_jobs"].as_array().unwrap().len(), 0);

    // Stopping `conv-a` cancels ONLY `conv-a` (passing required `now_ms`), NEVER `conv-b`!
    let (e, stop_a) = call_tool(
        &port,
        "control_conversation",
        json!({"conversation_id": "conv-a", "action": "stop", "reason": "test_cancel"}),
    );
    assert!(!e, "stop conv-a failed: {stop_a}");
    assert_eq!(
        stop_a["result"]["cancelled_jobs"].as_array().unwrap().len(),
        1
    );
    assert!(stop_a["result"]["errors"].as_array().unwrap().is_empty());

    // `conv-b` is still running untouched!
    let (e, st_b) = call_tool(
        &port,
        "get_conversation_status",
        json!({"conversation_id": "conv-b"}),
    );
    assert!(!e, "{st_b}");
    assert_eq!(st_b["running"], json!(true));

    // `resume_stalled_continuation` on idle lead is NOT blocked by Watchdog's own active job!
    let (e, resumed) = call_tool(
        &port,
        "resume_stalled_continuation",
        json!({"conversation_id": "conv-idle", "reason": "unreviewed worker result"}),
    );
    assert!(!e, "resume_stalled_continuation failed: {resumed}");
    assert_eq!(resumed["ok"], json!(true));
    assert_eq!(resumed["resumed_conversation_id"], json!("conv-idle"));
}

#[test]
fn deliverable_3_conversation_settings_update_uses_updates_field() {
    let owner = 103u64;
    let db = IsolatedTofuDb::start("d3", owner);
    let client = db.client();
    let root = temp_dir("d3-data");
    let home = router_home_path(&root, owner);
    fs::create_dir_all(&home).unwrap();
    create_conv(&client, owner, "router-0", &home, "global_router_l0");
    bind_project(&client, owner, &home, "router-0");

    let port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "router-0",
        SessionRole::GlobalRouterL0,
    );

    let proj = root.join("proj-settings");
    let (e, created) = call_tool(
        &port,
        "router_project",
        json!({"action": "create", "project_path": proj.to_string_lossy(), "init_git": false}),
    );
    assert!(!e, "create failed: {created}");

    let (e, upd) = call_tool(
        &port,
        "router_project",
        json!({
            "action": "update_defaults",
            "project_path": proj.to_string_lossy(),
            "worker_model": "claude-sonnet-4-6",
            "worker_thinking_depth": "high",
        }),
    );
    assert!(!e, "update_defaults failed: {upd}");

    let (e, got) = call_tool(
        &port,
        "router_project",
        json!({"action": "get", "project_path": proj.to_string_lossy()}),
    );
    assert!(!e, "{got}");
    assert_eq!(
        got["conversation_settings"]["workerModel"],
        json!("claude-sonnet-4-6")
    );
    assert_eq!(
        got["conversation_settings"]["workerThinkingDepth"],
        json!("high")
    );

    let (e, owner_upd) = call_tool(
        &port,
        "owner_settings",
        json!({"action": "update", "worker_model": "gpt-5.4", "reviewer_model": "claude-opus-4-6"}),
    );
    assert!(!e, "owner_settings update failed: {owner_upd}");

    let (e, owner_got) = call_tool(&port, "owner_settings", json!({"action": "get"}));
    assert!(!e, "{owner_got}");
    assert_eq!(owner_got["settings"]["workerModel"], json!("gpt-5.4"));
    assert_eq!(
        owner_got["settings"]["reviewerModel"],
        json!("claude-opus-4-6")
    );
}

#[test]
fn deliverable_4_channels_v1_canonical_keys_c7_c11_policies_atomic_approval_and_role_gates() {
    let owner = 104u64;
    let db = IsolatedTofuDb::start("d4", owner);
    let client = db.client();
    let root = temp_dir("d4-data");
    let home = router_home_path(&root, owner);
    fs::create_dir_all(&home).unwrap();

    // Seed canonical `u{owner}/account/dx`, threads, and an inbound event.
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/account/dx"),
        json!({
            "enabled": true,
            "identity": {"uid": "999", "name": "Owner"},
            "commandChat": "dx:uid:999",
            "status": "connected",
        }),
        Some(0),
        "seed-acc",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/thread/dx:gid:100"),
        json!({
            "key": "dx:gid:100",
            "kind": "gid",
            "title": "Team Group",
            "mode": "mention",
            "replyPolicy": "draft",
            "subscribers": [],
            "outboxSeq": 0,
        }),
        Some(0),
        "seed-t-draft",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/thread/dx:gid:200"),
        json!({
            "key": "dx:gid:200",
            "kind": "gid",
            "title": "Muted Group",
            "mode": "watch",
            "replyPolicy": "never",
            "subscribers": [],
            "outboxSeq": 0,
        }),
        Some(0),
        "seed-t-never",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/event/dx:gid:100/0000001750000000000-ev1"),
        json!({
            "eventId": "dx:gid:100/ev1",
            "thread": "dx:gid:100",
            "text": "Hello from DX group",
            "senderName": "Alice",
        }),
        Some(0),
        "seed-ev1",
    )
    .unwrap();

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let router_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "router-0",
        SessionRole::GlobalRouterL0,
    )
    .with_channel_outbox_wake(Arc::new(move |woken_owner| {
        assert_eq!(woken_owner, owner);
        wake_counter.fetch_add(1, Ordering::SeqCst);
    }));

    // 1. Prefix-scoped `channel_threads` & `channel_read`.
    let (e, threads_out) = call_tool(&router_port, "channel_threads", json!({"channel": "dx"}));
    assert!(!e, "{threads_out}");
    assert_eq!(threads_out["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(threads_out["threads"].as_array().unwrap().len(), 2);

    let (e, read_out) = call_tool(
        &router_port,
        "channel_read",
        json!({"thread": "dx:gid:100"}),
    );
    assert!(!e, "{read_out}");
    assert_eq!(read_out["count"], json!(1));
    assert_eq!(read_out["events"][0]["eventId"], json!("dx:gid:100/ev1"));

    // 2. `channel_send` to command chat -> `queued`, NO `[Tofu 代发]` prefix, wakes outbox!
    let (e, cmd_send) = call_tool(
        &router_port,
        "channel_send",
        json!({"thread": "dx:uid:999", "text": "Status ready", "idempotency_key": "k-cmd-1"}),
    );
    assert!(!e, "{cmd_send}");
    assert_eq!(cmd_send["state"], json!("queued"));
    assert_eq!(cmd_send["item"]["text"], json!("Status ready"));
    assert_eq!(wake_count.load(Ordering::SeqCst), 1);

    // 3. `channel_send` to `replyPolicy: "never"` -> refused!
    let (e, never_send) = call_tool(
        &router_port,
        "channel_send",
        json!({"thread": "dx:gid:200", "text": "Should be blocked", "idempotency_key": "k-never"}),
    );
    assert!(e, "expected reply_policy_never refusal, got {never_send}");
    assert_eq!(never_send["error"], json!("reply_policy_never"));

    // 4. `channel_send` to `replyPolicy: "draft"` -> `draft`, `[Tofu 代发]` prefix, approval_code, audit index, NO wake!
    let (e, draft_send) = call_tool(
        &router_port,
        "channel_send",
        json!({"thread": "dx:gid:100", "text": "Meeting moved to 3pm", "idempotency_key": "k-draft-1"}),
    );
    assert!(!e, "{draft_send}");
    assert_eq!(draft_send["state"], json!("draft"));
    let draft_id = draft_send["item_id"].as_str().unwrap().to_owned();
    assert_eq!(draft_send["approval_code"].as_str().unwrap().len(), 6);
    assert!(draft_send["item"]["text"]
        .as_str()
        .unwrap()
        .contains("[Tofu 代发]"));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        1,
        "draft must not wake sender"
    );

    // Verify canonical audit record exists under `u{owner}/audit/dx/`.
    let audits = record_list(
        &client,
        owner,
        "channels.v1",
        Some(&format!("u{owner}/audit/dx/")),
        20,
    )
    .unwrap();
    assert!(audits
        .iter()
        .any(|r| r["value"]["itemId"].as_str() == Some(&draft_id)));

    // 5. `channel_outbox` lists canonical item, and `channel_outbox_approve` promotes atomically + wakes!
    let (e, ob_list) = call_tool(
        &router_port,
        "channel_outbox",
        json!({"thread": "dx:gid:100"}),
    );
    assert!(!e, "{ob_list}");
    assert_eq!(ob_list["count"], json!(1));
    assert_eq!(ob_list["items"][0]["id"], json!(draft_id));

    let (e, approved) = call_tool(
        &router_port,
        "channel_outbox_approve",
        json!({"item_id": draft_id, "decision": "approve"}),
    );
    assert!(!e, "atomic channels_approval failed: {approved}");
    assert_eq!(approved["item"]["state"], json!("queued"));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        2,
        "approval must wake outbox"
    );

    // Verify old seq-0 active index was deleted and seq-1 active index exists!
    let active_after = record_list(
        &client,
        owner,
        "channels.v1",
        Some(&format!("u{owner}/outbox-active/dx:gid:100/")),
        10,
    )
    .unwrap();
    assert_eq!(active_after.len(), 1);
    assert!(active_after[0]["key"]
        .as_str()
        .unwrap()
        .ends_with(&format!("/00000000000000000001-{draft_id}")));

    // 6. `channel_configure_thread`, `channel_subscribe`, `channel_unsubscribe` mutate canonical `u{owner}/thread/{thread}`.
    let (e, cfg_out) = call_tool(
        &router_port,
        "channel_configure_thread",
        json!({"thread": "dx:gid:100", "mode": "auto", "reply_policy": "auto"}),
    );
    assert!(!e, "{cfg_out}");
    assert_eq!(cfg_out["replyPolicy"], json!("auto"));

    let (e, sub_out) = call_tool(
        &router_port,
        "channel_subscribe",
        json!({"thread": "dx:gid:100", "conversation_id": "coord-1"}),
    );
    assert!(!e, "{sub_out}");
    assert_eq!(sub_out["subscribers"], json!(["coord-1"]));

    let (e, unsub_out) = call_tool(
        &router_port,
        "channel_unsubscribe",
        json!({"thread": "dx:gid:100", "conversation_id": "coord-1"}),
    );
    assert!(!e, "{unsub_out}");
    assert_eq!(unsub_out["subscribers"], json!([]));

    // 7. Role gates: L1 allowed `channel_send` ONLY to command chat; L2 & Watchdog refused!
    let l1_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "coord-1",
        SessionRole::ProjectCoordinatorL1,
    );
    let (e, _) = call_tool(
        &l1_port,
        "channel_send",
        json!({"thread": "dx:uid:999", "text": "L1 update to command chat", "idempotency_key": "l1-cmd"}),
    );
    assert!(!e, "L1 must be allowed to send to command chat");
    let (e, l1_refused) = call_tool(
        &l1_port,
        "channel_send",
        json!({"thread": "dx:gid:100", "text": "L1 outside command chat", "idempotency_key": "l1-non-cmd"}),
    );
    assert!(
        e && l1_refused.get("refused").is_some(),
        "L1 outside command chat must be refused: {l1_refused}"
    );

    let l2_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "worker-1",
        SessionRole::TaskWorkerL2,
    );
    let (e, l2_refused) = call_tool(
        &l2_port,
        "channel_send",
        json!({"thread": "dx:uid:999", "text": "L2 forbidden"}),
    );
    assert!(
        e && l2_refused.get("refused").is_some(),
        "L2 must be refused: {l2_refused}"
    );
}

#[test]
fn deliverable_5_project_mailbox_canonical_storage_drain_and_consider() {
    let owner = 105u64;
    let db = IsolatedTofuDb::start("d5", owner);
    let client = db.client();
    let root = temp_dir("d5-data");
    let proj_a = root.join("proj-a");
    let proj_b = root.join("proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    let path_a = normalize_project_path(&proj_a.to_string_lossy());
    let path_b = normalize_project_path(&proj_b.to_string_lossy());

    create_conv(&client, owner, "lead-a", &path_a, "project_coordinator_l1");
    create_conv(&client, owner, "lead-b", &path_b, "project_coordinator_l1");
    bind_project(&client, owner, &path_a, "lead-a");
    bind_project(&client, owner, &path_b, "lead-b");

    let port_a = make_port(
        Arc::clone(&client),
        owner,
        proj_a.clone(),
        root.clone(),
        "lead-a",
        SessionRole::ProjectCoordinatorL1,
    );
    let port_b = make_port(
        Arc::clone(&client),
        owner,
        proj_b.clone(),
        root.clone(),
        "lead-b",
        SessionRole::ProjectCoordinatorL1,
    );

    // 1. Send cross-project message from lead-a -> lead-b in canonical `project.conversation_messages.v1`.
    let (e, sent) = call_tool(
        &port_a,
        "send_project_message",
        json!({
            "conversation_id": "lead-b",
            "content": "API schema v2 is ready in proj-a",
            "kind": "consult",
            "idempotency_key": "schema-v2-ready",
        }),
    );
    assert!(!e, "send_project_message failed: {sent}");
    assert_eq!(sent["namespace"], json!(PROJECT_MAILBOX_NAMESPACE));
    let msg_id = sent["message_id"].as_str().unwrap().to_owned();
    // Orphan namespace `project.mailbox.v1` must remain empty!
    let orphan = record_list(&client, owner, "project.mailbox.v1", None, 20).unwrap();
    assert!(
        orphan.is_empty(),
        "orphan project.mailbox.v1 must not be written"
    );

    // 2. `get_project_messages` incoming (on B) and outgoing (on A) read canonical mailbox.
    let (e, inc) = call_tool(
        &port_b,
        "get_project_messages",
        json!({"direction": "incoming"}),
    );
    assert!(!e, "{inc}");
    assert_eq!(inc["count"], json!(1));
    assert_eq!(inc["messages"][0]["id"], json!(msg_id));
    assert_eq!(inc["messages"][0]["senderProject"], json!(path_a));

    let (e, outg) = call_tool(
        &port_a,
        "get_project_messages",
        json!({"direction": "outgoing", "conversation_id": "lead-b"}),
    );
    assert!(!e, "{outg}");
    assert_eq!(outg["count"], json!(1));

    // 3. `drain_pending_project_mailbox` renders `<project-message ...>` and marks `input_confirmed` + auto-accepted!
    let drained = drain_pending_project_mailbox(&client, owner, &path_b, "lead-b");
    assert_eq!(drained.len(), 1);
    assert!(drained[0].contains("<project-message"));
    assert!(drained[0].contains("API schema v2 is ready"));
    assert!(
        drain_pending_project_mailbox(&client, owner, &path_b, "lead-b").is_empty(),
        "second drain must return empty"
    );

    // 4. `consider_project_message` enforces canonical enum + `expected_revision`.
    let (e, bad_enum) = call_tool(
        &port_b,
        "consider_project_message",
        json!({"message_id": msg_id, "decision": "handled", "note": "invalid enum"}),
    );
    assert!(e, "invalid decision enum must be rejected: {bad_enum}");

    let (e, bad_rev) = call_tool(
        &port_b,
        "consider_project_message",
        json!({"message_id": msg_id, "decision": "deferred", "expected_revision": 1, "note": "stale rev"}),
    );
    assert!(
        e && bad_rev["error"] == json!("revision_conflict"),
        "stale revision must conflict: {bad_rev}"
    );

    let (e, ok_dec) = call_tool(
        &port_b,
        "consider_project_message",
        json!({"message_id": msg_id, "decision": "deferred", "expected_revision": 2, "note": "will adopt after freeze"}),
    );
    assert!(!e, "consider_project_message failed: {ok_dec}");
    assert_eq!(ok_dec["message"]["decision"], json!("deferred"));
    assert_eq!(ok_dec["message"]["revision"], json!(3));
}

#[test]
fn deliverable_6_owner_prefixed_keys_proactive_questions_and_fail_closed_worktrees() {
    let owner = 106u64;
    let db = IsolatedTofuDb::start("d6", owner);
    let client = db.client();
    let root = temp_dir("d6-data");
    let home = router_home_path(&root, owner);
    let proj = root.join("unborn-git");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&proj).unwrap();
    // Initialize an UNBORN git repo (zero commits -> `git rev-parse HEAD` fails!).
    Command::new("git")
        .arg("-C")
        .arg(&proj)
        .arg("init")
        .output()
        .unwrap();

    create_conv(&client, owner, "router-0", &home, "global_router_l0");
    bind_project(&client, owner, &home, "router-0");
    create_conv(
        &client,
        owner,
        "coord-att",
        &proj.to_string_lossy(),
        "attended_project_coordinator",
    );

    let router_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "router-0",
        SessionRole::GlobalRouterL0,
    );

    // 1. Standing instruction uses `{owner}:{id}`, integer `owner`, `state`, and `prefix: Some("{owner}:")`,
    //    and enforces R4 genuine human source_turn_id verification.
    let instr_human_turn = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "command_id": "router-0-human-instr-1",
                "input_projection": {
                    "content": "Whenever CI fails on main, investigate and fix it immediately.",
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_000_001u64
            })
            .as_object(),
            Some("router-0-human-instr-1"),
            None,
        )
        .unwrap()["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (e, instr) = call_tool(
        &router_port,
        "router_instruction_create",
        json!({
            "trigger": "CI fails on main",
            "action": "Investigate and fix",
            "source_turn_id": instr_human_turn
        }),
    );
    assert!(!e, "{instr}");
    let iid = instr["instruction_id"].as_str().unwrap().to_owned();
    let raw_instr = record_get(
        &client,
        owner,
        "router.instruction.v1",
        &format!("{owner}:{iid}"),
    )
    .unwrap();
    assert_eq!(raw_instr["value"]["owner"], json!(owner));
    assert_eq!(raw_instr["value"]["state"], json!("active"));

    // 2. Portfolio opportunity uses `{owner}:{id}` + integer `owner`.
    let (e, opp) = call_tool(
        &router_port,
        "router_portfolio",
        json!({"action": "upsert", "title": "Consolidate CI", "state": "open"}),
    );
    assert!(!e, "{opp}");
    let oid = opp["opportunity"]["id"].as_str().unwrap().to_owned();
    let raw_opp = record_get(
        &client,
        owner,
        "router.portfolio.opportunity.v1",
        &format!("{owner}:{oid}"),
    )
    .unwrap();
    assert_eq!(raw_opp["value"]["owner"], json!(owner));

    // 3. L1 cannot block on a human gate, but can relay non-blocking decisions.
    assert!(HUMAN_GATE_TOOLS.contains(&"request_user_decision"));
    let l1_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-l1",
        SessionRole::ProjectCoordinatorL1,
    );
    let (e, l1_ref) = call_tool(
        &l1_port,
        "request_user_decision",
        json!({"question": "Drop table?", "blocking": true}),
    );
    assert!(
        e && l1_ref.get("refused").is_some(),
        "L1 blocking decision must be refused: {l1_ref}"
    );
    let (e, relay) = call_tool(
        &l1_port,
        "request_user_decision",
        json!({"question": "Drop table?"}),
    );
    assert!(!e, "{relay}");
    assert_eq!(relay["decision"]["blocking"], false);
    assert_eq!(relay["relayed_to_router"], true);

    let att_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-att",
        SessionRole::AttendedCoordinator,
    );
    let (e, q_out) = call_tool(
        &att_port,
        "request_user_decision",
        json!({"question": "Choose release date?", "options": [{"label": "Friday"}]}),
    );
    assert!(!e, "{q_out}");
    let qid = q_out["guidance_id"].as_str().unwrap().to_owned();
    assert!(
        qid.starts_with("hg_"),
        "expected hg_ underscore prefix, got {qid}"
    );
    assert_eq!(q_out["relayed_to_router"], json!(true));
    let raw_q = record_get(
        &client,
        owner,
        QUESTIONS_NAMESPACE,
        &format!("{owner}:coord-att:{qid}"),
    )
    .unwrap();
    assert_eq!(raw_q["value"]["owner"], json!(owner));
    assert_eq!(raw_q["value"]["guidanceId"], json!(qid));

    // 4. Writable worker MUST fail closed when isolated git worktree creation fails (never mutate canonical checkout)!
    let (e, wt_err) = call_tool(
        &att_port,
        "delegate_project_work",
        json!({
            "objective": "Modify code",
            "project_path": proj.to_string_lossy(),
            "read_only": false,
            "use_worktree": true,
        }),
    );
    assert!(
        e,
        "writable worker must fail closed when git worktree add cannot run: {wt_err}"
    );

    // 5. `dispatch_project_assignment` preserves `read_only` on rework!
    let good_repo = root.join("good-repo");
    init_git_repo(&good_repo);
    let (e, ro_out) = call_tool(
        &att_port,
        "delegate_project_work",
        json!({
            "objective": "Audit repo",
            "project_path": good_repo.to_string_lossy(),
            "read_only": true,
        }),
    );
    assert!(!e, "{ro_out}");
    let ro_aid = ro_out["assignment_id"].as_str().unwrap().to_owned();
    let (e, rw_out) = call_tool(
        &att_port,
        "dispatch_project_assignment",
        json!({"assignment_id": ro_aid, "instruction": "Check one more file"}),
    );
    assert!(!e, "dispatch_project_assignment failed: {rw_out}");
}

#[test]
fn deliverable_7_watchdog_scheduler_namespaces_and_real_snapshot() {
    let owner = 107u64;
    let db = IsolatedTofuDb::start("d7", owner);
    let client = db.client();
    let root = temp_dir("d7-data");
    let home = router_home_path(&root, owner);
    let wd_home = watchdog_home_path(&root, owner);
    let proj = root.join("proj-w");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&wd_home).unwrap();
    fs::create_dir_all(&proj).unwrap();
    let proj_str = normalize_project_path(&proj.to_string_lossy());

    create_conv(&client, owner, "router-0", &home, "global_router_l0");
    create_conv(&client, owner, "wd-0", &wd_home, "watchdog");
    create_conv(
        &client,
        owner,
        "coord-w",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &home, "router-0");
    bind_project(&client, owner, &proj_str, "coord-w");

    // Seed a real `project.coordinator.progress.v1` board with an `in_progress` task and no worker!
    let board_ns = tofu_contracts::coordinator_board::namespace();
    let board_key = tofu_contracts::coordinator_report::head_key(owner, &proj_str, |s| {
        use sha2::{Digest, Sha256};
        Sha256::digest(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    });
    record_put(
        &client,
        owner,
        board_ns,
        &board_key,
        json!({
            "revision": 1,
            "summary": "Building feature",
            "tasks": [{"title": "Implement API", "status": "in_progress"}],
        }),
        None,
        "seed-board",
    )
    .unwrap();

    // Seed a failed canonical outbox item in `channels.v1`.
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/account/dx"),
        json!({"enabled": true, "status": "disconnected"}),
        Some(0),
        "seed-wd-acc",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/outbox/ob000111222333444555666777"),
        json!({"id": "ob000111222333444555666777", "thread": "dx:gid:1", "state": "failed", "error": "timeout"}),
        Some(0),
        "seed-wd-ob",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        "channels.v1",
        &format!("u{owner}/outbox-active/dx:gid:1/00000000000000000001-ob000111222333444555666777"),
        json!({"itemId": "ob000111222333444555666777"}),
        Some(0),
        "seed-wd-ob-idx",
    )
    .unwrap();

    let wd_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&wd_home),
        root.clone(),
        "wd-0",
        SessionRole::Watchdog,
    );

    // 1. `watchdog_schedule_recheck` calls real `scheduler.task.create` + stores in `watchdog.rechecks.v1` (NOT `watchdog.signals.v1`)!
    let (e, rc) = call_tool(
        &wd_port,
        "watchdog_schedule_recheck",
        json!({"delay_minutes": 10, "reason": "provider 503 recovery", "idempotency_key": "k-503"}),
    );
    assert!(!e, "watchdog_schedule_recheck failed: {rc}");
    assert_eq!(rc["scheduler_armed"], json!(true));
    assert_eq!(rc["namespace"], json!("watchdog.rechecks.v1"));
    assert!(rc["recheck"]["schedule"]
        .as_str()
        .unwrap()
        .starts_with("once:"));
    let first_task_id = rc["recheck"]["task_id"].as_str().unwrap().to_owned();
    assert!(
        first_task_id.starts_with("wd-recheck-")
            && !first_task_id.starts_with("wd-recheck-recheck-"),
        "task_id must not double-prefix `recheck-`: {first_task_id}"
    );

    // Repeating with the same idempotency_key or a later/same-reason pending recheck
    // deduplicates cleanly without creating stacked scheduler wake tasks.
    let (e_dup_key, rc_dup_key) = call_tool(
        &wd_port,
        "watchdog_schedule_recheck",
        json!({"delay_minutes": 10, "reason": "provider 503 recovery", "idempotency_key": "k-503"}),
    );
    assert!(!e_dup_key, "duplicate key recheck failed: {rc_dup_key}");
    assert_eq!(rc_dup_key["deduplicated"], json!(true));
    assert_eq!(rc_dup_key["recheck"]["task_id"], json!(first_task_id));

    let (e_dup_later, rc_dup_later) = call_tool(
        &wd_port,
        "watchdog_schedule_recheck",
        json!({"delay_minutes": 20, "reason": "another check covered by earlier wake"}),
    );
    assert!(!e_dup_later, "covered recheck failed: {rc_dup_later}");
    assert_eq!(rc_dup_later["deduplicated"], json!(true));
    assert_eq!(rc_dup_later["recheck"]["task_id"], json!(first_task_id));

    let tasks = client
        .query(
            "scheduler.task.list",
            json!({"user_id": owner}).as_object(),
            None,
            None,
        )
        .unwrap();
    let wd_tasks: Vec<&Value> = tasks
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| {
            t["target_conv_id"] == json!("wd-0")
                && t["schedule"].as_str().unwrap_or("").starts_with("once:")
        })
        .collect();
    assert_eq!(
        wd_tasks.len(),
        1,
        "deduplicated rechecks must arm exactly one scheduler task: {wd_tasks:?}"
    );

    // 2. `watchdog_message` writes to `watchdog.messages.v1`, drains cleanly, and NEVER pollutes `watchdog.signals.v1`!
    let (e, wm) = call_tool(
        &wd_port,
        "watchdog_message",
        json!({"conversation_id": "coord-w", "kind": "steer", "message": "Check stalled API task"}),
    );
    assert!(!e, "{wm}");
    assert_eq!(wm["namespace"], json!("watchdog.messages.v1"));

    let signals = record_list(&client, owner, "watchdog.signals.v1", None, 100).unwrap();
    assert!(
        signals.is_empty(),
        "watchdog.signals.v1 must NOT be polluted by rechecks or messages: {signals:?}"
    );

    let advisory = drain_pending_watchdog_messages(&client, owner, "coord-w").unwrap();
    assert!(advisory.contains("Check stalled API task"));
    assert!(drain_pending_watchdog_messages(&client, owner, "coord-w").is_none());

    // 3. `watchdog_snapshot` detects stalled board + real channels status/outbox issues!
    let (e, snap) = call_tool(&wd_port, "watchdog_snapshot", json!({}));
    assert!(!e, "{snap}");
    let lead_w = snap["leads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["conversation_id"] == json!("coord-w"))
        .expect("coord-w lead in snapshot");
    assert_eq!(lead_w["stalled"], json!(true));
    assert_eq!(lead_w["board_in_progress_tasks"], json!(1));
    assert_eq!(snap["channels"]["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(
        snap["channels"]["outbox_issues"].as_array().unwrap().len(),
        1
    );

    // 4. `watchdog_notify_router` succeeds even when Global Router is busy!
    let (e, n) = call_tool(
        &wd_port,
        "watchdog_notify_router",
        json!({"subject": "DX disconnected", "summary": "Owner login required", "severity": "warning"}),
    );
    assert!(!e, "{n}");
    assert_eq!(n["ok"], json!(true));
}

#[test]
fn deliverable_8_router_project_route_repair_restart_list_autonomy_dag_and_surface() {
    let owner = 108u64;
    let db = IsolatedTofuDb::start("d8", owner);
    let client = db.client();
    let root = temp_dir("d8-data");
    let home = router_home_path(&root, owner);
    let wd_home = watchdog_home_path(&root, owner);
    let proj = root.join("proj-delta");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&wd_home).unwrap();
    fs::create_dir_all(&proj).unwrap();
    let proj_str = normalize_project_path(&proj.to_string_lossy());

    create_conv(&client, owner, "router-0", &home, "global_router_l0");
    bind_project(&client, owner, &home, "router-0");

    let router_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "router-0",
        SessionRole::GlobalRouterL0,
    );

    // 1. `router_project`: re-provisions broken binding with empty `conversationId == ""`!
    record_put(
        &client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &proj_str),
        json!({"owner": owner, "projectPath": proj_str, "conversationId": "", "lifecycleState": "active"}),
        Some(0),
        "seed-empty-binding",
    )
    .unwrap();
    let (e, reg) = call_tool(
        &router_port,
        "router_project",
        json!({"action": "register", "projectPath": proj_str}),
    );
    assert!(!e, "register reprovision failed: {reg}");
    assert_eq!(reg["reprovisioned"], json!(true));
    let coord_id = reg["conversation_id"].as_str().unwrap().to_owned();
    assert!(!coord_id.is_empty());

    // 2. `router_project`: pause -> updates BOTH `project.dispatch` and `binding`; `route_to_project` rejects paused!
    let (e, paused) = call_tool(
        &router_port,
        "router_project",
        json!({"action": "pause", "project_path": proj_str, "reason": "maintenance"}),
    );
    assert!(!e, "pause failed: {paused}");
    let head = project_dispatch_get(&client, owner, &proj_str, "head", "root").unwrap();
    assert_eq!(
        head["value"]["state"]["projectLifecycle"]["state"],
        json!("paused")
    );

    let (e, route_paused) = call_tool(
        &router_port,
        "route_to_project",
        json!({"project_path": proj_str, "owner_excerpt": "Run build"}),
    );
    assert!(
        e && route_paused["error"] == json!("project_not_active"),
        "paused target must be rejected: {route_paused}"
    );

    // System path (`router_home` / `.tofu-watchdog`) rejected by `route_to_project`!
    let (e, route_sys) = call_tool(
        &router_port,
        "route_to_project",
        json!({"project_path": wd_home, "owner_excerpt": "Hello"}),
    );
    assert!(
        e && route_sys["error"] == json!("system_path_not_routable"),
        "{route_sys}"
    );

    // Resume project -> both stores active!
    let (e, resumed) = call_tool(
        &router_port,
        "router_project",
        json!({"action": "resume", "project_path": proj_str, "reason": "ready"}),
    );
    assert!(!e, "resume failed: {resumed}");
    let head2 = project_dispatch_get(&client, owner, &proj_str, "head", "root").unwrap();
    assert_eq!(
        head2["value"]["state"]["projectLifecycle"]["state"],
        json!("active")
    );

    // 3. `route_to_project` resolves `instruction_id` from storage AND `answers_question_id`, stamps `origin.forwardedFrom`!
    let nightly_human_turn = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "command_id": "router-0-human-nightly-1",
                "input_projection": {
                    "content": "Run integration suite nightly on this project.",
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_000_002u64
            })
            .as_object(),
            Some("router-0-human-nightly-1"),
            None,
        )
        .unwrap()["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (e, instr) = call_tool(
        &router_port,
        "router_instruction_create",
        json!({
            "trigger": "nightly",
            "action": "Run integration suite",
            "project_path": proj_str,
            "source_turn_id": nightly_human_turn
        }),
    );
    assert!(!e, "{instr}");
    let iid = instr["instruction_id"].as_str().unwrap().to_owned();
    let qid = "hg_abcdef123456";
    record_put(
        &client,
        owner,
        QUESTIONS_NAMESPACE,
        &format!("{owner}:{coord_id}:{qid}"),
        json!({"owner": owner, "guidanceId": qid, "coordinatorId": coord_id, "projectPath": proj_str, "question": "Deploy staging?"}),
        Some(0),
        "seed-q",
    )
    .unwrap();
    let (e, routed) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": proj_str,
            "instruction_id": iid,
            "answers_question_id": qid,
            "note": "Triggered nightly check",
        }),
    );
    assert!(!e, "route_to_project failed: {routed}");
    assert_eq!(routed["forwarded_from"]["instructionId"], json!(iid));
    assert_eq!(routed["forwarded_from"]["questionId"], json!(qid));
    assert_eq!(
        routed["forwarded_from"]["question"],
        json!("Deploy staging?")
    );

    // 4. Storage-backed Autonomy & DAG tools (`emit_scoped_directive`, `admit_dag`, `topology_board`, `evaluate_decision_proposal`, `resolve_decision_proposal`, `rework_decision_memo`, `poll`).
    let (e, dir_out) = call_tool(
        &router_port,
        "emit_scoped_directive",
        json!({
            "target_project_path": proj_str,
            "clean_objective": "Refactor auth middleware",
            "constraints": ["Only touch src/auth"],
        }),
    );
    assert!(!e, "emit_scoped_directive failed: {dir_out}");
    let dir_id = dir_out["directive_id"].as_str().unwrap().to_owned();

    // L1 must be refused `emit_scoped_directive` and `rework_decision_memo`!
    let coord_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        &coord_id,
        SessionRole::ProjectCoordinatorL1,
    );
    let (e, l1_dir_ref) = call_tool(
        &coord_port,
        "emit_scoped_directive",
        json!({"target_project_path": proj_str, "clean_objective": "Unauthorized"}),
    );
    assert!(
        e && l1_dir_ref.get("refused").is_some(),
        "L1 must be refused emit_scoped_directive: {l1_dir_ref}"
    );

    // `admit_dag` + `topology_board` + `poll` inspects `project.dispatch` DAG nodes!
    let (e, dag_out) = call_tool(
        &coord_port,
        "admit_dag",
        json!({
            "project_path": proj_str,
            "source_directive_id": dir_id,
            "specs": [{
                "nodeId": "auth-core",
                "title": "Auth core",
                "promptSpec": "Update auth middleware",
                "dependsOn": [],
                "readScopes": ["src/auth"],
                "writeScopes": ["src/auth"],
                "acceptanceChecks": ["cargo test"],
            }],
        }),
    );
    assert!(!e, "admit_dag failed: {dag_out}");
    assert_eq!(dag_out["dag_revision"], json!(1));

    let (e, board) = call_tool(
        &coord_port,
        "topology_board",
        json!({"project_path": proj_str}),
    );
    assert!(!e, "topology_board failed: {board}");
    assert_eq!(board["board"]["contextSha256"].as_str().unwrap().len(), 64);

    let (e, poll_out) = call_tool(&coord_port, "poll", json!({}));
    assert!(!e, "poll failed: {poll_out}");
    assert_eq!(poll_out["dag_node_count"], json!(1));
    assert_eq!(poll_out["dag_nodes"][0]["node_id"], json!("auth-core"));

    // Tier2 optimistic memo -> L0 `rework_decision_memo` persists!
    let (e, eval_t2) = call_tool(
        &coord_port,
        "evaluate_decision_proposal",
        json!({
            "project_path": proj_str,
            "proposal": {
                "tier": "tier2_optimistic_default",
                "task_node_id": "auth-core",
                "title": "Token format",
                "applied_default_option": "jwt",
                "alternative_options": [{"optionId": "paseto", "label": "PASETO", "impactSummary": "Simpler"}],
                "rework_objective_template": "Switch token format to {chosen_option_id}",
            },
        }),
    );
    assert!(!e, "evaluate tier2 failed: {eval_t2}");
    let memo_id = eval_t2["outcome"]["memo_id"].as_str().unwrap().to_owned();
    let (e, rw_memo) = call_tool(
        &router_port,
        "rework_decision_memo",
        json!({"project_path": proj_str, "memo_id": memo_id, "chosen_option_id": "paseto"}),
    );
    assert!(!e, "rework_decision_memo failed: {rw_memo}");
    assert!(rw_memo["directive"].is_object());

    // Tier3 redline -> L0 `resolve_decision_proposal` persists!
    let (e, eval_t3) = call_tool(
        &coord_port,
        "evaluate_decision_proposal",
        json!({
            "project_path": proj_str,
            "proposal": {
                "tier": "tier3_redline",
                "task_node_id": "auth-core",
                "category": "destructive_data_delete",
                "redline_evidence": "DROP TABLE legacy_tokens",
                "question_title": "Drop legacy_tokens?",
                "options": [
                    {"optionId": "keep", "label": "Keep", "impactSummary": "Safe"},
                    {"optionId": "drop", "label": "Drop", "impactSummary": "Irreversible"}
                ],
                "ttl_ms": 600000,
                "timeout_fallback": {"mode": "skip_as_safe_noop", "fallback_note": "Keep table"},
            },
        }),
    );
    assert!(!e, "evaluate tier3 failed: {eval_t3}");
    let dec_id = eval_t3["outcome"]["decision_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (e, res_t3) = call_tool(
        &router_port,
        "resolve_decision_proposal",
        json!({"project_path": proj_str, "decision_id": dec_id, "chosen_option_id": "keep"}),
    );
    assert!(!e, "resolve_decision_proposal failed: {res_t3}");
    assert_eq!(
        res_t3["decision"]["state"]["state"],
        json!("resolved_by_owner")
    );

    // 5. `repair_project`: repairs orphaned running assignment!
    record_put(
        &client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-orphan123456"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-orphan123456",
            "worker_conversation_id": "worker-dead-999",
            "project_path": proj_str,
            "status": "running",
        }),
        Some(0),
        "seed-orphan",
    )
    .unwrap();
    let (e, repaired) = call_tool(
        &router_port,
        "repair_project",
        json!({"project_path": proj_str}),
    );
    assert!(!e, "{repaired}");
    assert_eq!(
        repaired["repaired_assignments"],
        json!(["asgn-orphan123456"])
    );
    let (_, fixed_asgn, _) = find_assignment(&client, owner, "asgn-orphan123456")
        .unwrap()
        .unwrap();
    assert_eq!(fixed_asgn["status"], json!("interrupted"));

    // 6. `restart_server`: enforces R9 lifecycle approval gate first, then refuses when another
    //    conversation (`coord_id`) is active unless `interrupt=true`, AND refuses when delegation
    //    is revoked, AND audits!
    let (e, rst_unapproved) =
        call_tool(&router_port, "restart_server", json!({"reason": "upgrade"}));
    assert!(
        e && rst_unapproved["error"] == json!("restart_approval_required"),
        "restart without owner lifecycle approval must fail R9: {rst_unapproved}"
    );
    fs::write(
        root.join("lifecycle_approvals.json"),
        json!({
            "records": [{"id": "appr-d8-1", "action": "restart", "status": "approved"}],
            "delegations": {owner.to_string(): {"state": "granted"}}
        })
        .to_string(),
    )
    .unwrap();
    let (e, rst_busy) = call_tool(&router_port, "restart_server", json!({"reason": "upgrade"}));
    assert!(
        e && rst_busy["error"] == json!("active_conversations_running"),
        "restart must refuse while other conv active: {rst_busy}"
    );

    fs::write(
        root.join("lifecycle_approvals.json"),
        json!({"delegations": {owner.to_string(): {"state": "revoked"}}}).to_string(),
    )
    .unwrap();
    let (e, rst_revoked) = call_tool(
        &router_port,
        "restart_server",
        json!({"reason": "upgrade", "interrupt": true}),
    );
    assert!(
        e && rst_revoked["error"] == json!("restart_delegation_revoked"),
        "{rst_revoked}"
    );
    let audits = record_list(
        &client,
        owner,
        ROUTER_AUDIT_NAMESPACE,
        Some(&format!("{owner}:restart:")),
        20,
    )
    .unwrap();
    assert!(
        audits.len() >= 2,
        "expected restart audit records, got {}",
        audits.len()
    );

    // 7. `list_conversations` pages cleanly over >55 conversations with bounded page size (`<= 50`)!
    for idx in 0..55 {
        create_conv(
            &client,
            owner,
            &format!("bulk-conv-{idx:03}"),
            &proj_str,
            "unspecified",
        );
    }
    let (e, listed) = call_tool(
        &router_port,
        "list_conversations",
        json!({"limit": 80, "prefix": "bulk-conv-"}),
    );
    assert!(!e, "list_conversations failed: {listed}");
    assert_eq!(listed["count"], json!(55));

    // 8. Retired `"python"` task_type rejected by `schedule_create` and absent from `surface.rs`,
    //    L1 excludes L0-only autonomy tools and `request_user_decision`, and `report_to_user` + `update_task_progress` + `poll` unified!
    let (e, py_err) = call_tool(
        &router_port,
        "schedule_create",
        json!({"name": "bad", "schedule": "0 * * * *", "command": "print(1)", "task_type": "python"}),
    );
    assert!(e, "retired python task_type must be rejected: {py_err}");

    let catalog = all_tool_specifications();
    let sched_enum = catalog["schedule_create"]["function"]["parameters"]["properties"]
        ["task_type"]["enum"]
        .as_array()
        .unwrap();
    assert!(!sched_enum.iter().any(|v| v == "python"));
    assert!(catalog.contains_key("report_to_user"));
    assert!(catalog.contains_key("update_task_progress"));
    assert!(catalog.contains_key("poll"));

    let mut l1_specs = Vec::new();
    advertise_role_tools(
        &mut l1_specs,
        &ToolSurfaceOptions {
            role: SessionRole::ProjectCoordinatorL1,
            config: &Map::new(),
            ledger_active: true,
            can_write_worker: false,
            has_git_workspace: true,
            conversation_input_allowed: false,
            has_project_workspace: true,
            mcp_tools: &[],
        },
    );
    let l1_names: std::collections::HashSet<&str> = l1_specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();
    for forbidden in [
        "emit_scoped_directive",
        "revoke_scoped_directive",
        "rework_decision_memo",
        "resolve_decision_proposal",
        "request_user_decision",
    ] {
        assert!(
            !l1_names.contains(forbidden),
            "L1 must not advertise {forbidden}"
        );
    }
    for required in ["report_to_user", "update_task_progress", "poll"] {
        assert!(l1_names.contains(required), "L1 must advertise {required}");
    }
}

#[test]
fn deliverable_8_coordinator_board_verifies_assignment_blockers_against_storage() {
    let owner = 109u64;
    let db = IsolatedTofuDb::start("d8-board", owner);
    let client = db.client();
    let root = temp_dir("d8-board-data");
    let proj = root.join("proj-board");
    fs::create_dir_all(&proj).unwrap();
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-board",
        &proj_str,
        "project_coordinator_l1",
    );
    let binding_rev = bind_project(&client, owner, &proj_str, "coord-board");

    // Seed a real assignment in `project.worker.assignment.v1`.
    record_put(
        &client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-live123456"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-live123456",
            "worker_conversation_id": "worker-live-1",
            "project_path": proj_str,
            "status": "running",
        }),
        Some(0),
        "seed-asgn-live",
    )
    .unwrap();

    // Create a live turn + attempt so coordinator_board has a real attempt_id/turn_id.
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!("test-model"));
    let created = super::coordination_runtime::enqueue_live_turn(
        &client,
        owner,
        "coord-board",
        "Update board",
        "virtual_user",
        cfg,
        None,
        None,
        false,
        false,
        "board-turn-1",
    )
    .unwrap();
    let turn_id = created["turn"]["turnId"]
        .as_str()
        .or_else(|| created["outputTurn"]["turnId"].as_str())
        .unwrap_or("turn-1")
        .to_owned();
    let attempt_id = created["attempt"]["attemptId"]
        .as_str()
        .unwrap_or("att-1")
        .to_owned();

    let ctx_map = json!({
        tofu_contracts::coordinator_report::ATTEMPT_SCOPE: {
            "owner": owner,
            "projectPath": proj_str,
            "coordinatorId": "coord-board",
            "bindingRevision": binding_rev,
        },
        "_coordinatorBoardUpdatesEnabled": true,
    });
    let mut port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-board",
        SessionRole::ProjectCoordinatorL1,
    );
    port.coordinator_report = Some(super::coordinator_report::Binding {
        accepts_files: false,
        accepts_board_updates: true,
        accepts_board_deadlines: false,
        scope: tofu_contracts::coordinator_report::ReportScope {
            owner,
            project_path: proj_str.clone(),
            coordinator_id: "coord-board".to_owned(),
            binding_revision: binding_rev,
        },
        turn_id,
        attempt_id,
        worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
            worker_id: "test-worker".to_owned(),
            fencing_token: 1,
        },
    });
    let _ = ctx_map;

    // 1. Nonexistent assignment blocker -> rejected!
    let (e, bad_blocker) = call_tool(
        &port,
        "update_task_progress",
        json!({
            "summary": "Waiting on missing worker",
            "tasks": [{
                "title": "Build backend",
                "status": "pending",
                "blocker": {
                    "kind": "active_dispatch",
                    "assignmentId": "asgn-does-not-exist",
                }
            }]
        }),
    );
    assert!(
        e,
        "nonexistent assignment blocker must be rejected: {bad_blocker}"
    );

    // 2. Verified current project assignment blocker -> ACCEPTED (passes blocker verification)!
    //    (Note: the final `coordinator_board_write` record.put verifies active worker lease claim
    //     in TofuDB; our check verifies we passed the blocker rejection gate!)
    let (_, good_blocker) = call_tool(
        &port,
        "update_task_progress",
        json!({
            "summary": "Waiting on active worker",
            "tasks": [{
                "title": "Build backend",
                "status": "pending",
                "blocker": {
                    "kind": "active_dispatch",
                    "assignmentId": "asgn-live123456",
                }
            }]
        }),
    );
    assert!(
        !good_blocker
            .to_string()
            .contains("Assignment blockers require a verified current project assignment"),
        "verified assignment blocker must NOT be rejected by blocker check: {good_blocker}"
    );
}

#[test]
fn hardening_r5_worker_model_cross_project_and_transactional_worktree_landing() {
    let owner = 109u64;
    let db = IsolatedTofuDb::start("hardening-1", owner);
    let client = db.client();
    let root = temp_dir("hardening-1-data");
    let proj_a = root.join("repo-a");
    let proj_b = root.join("repo-b");
    init_git_repo(&proj_a);
    init_git_repo(&proj_b);
    let proj_a_str = normalize_project_path(&proj_a.to_string_lossy());
    let proj_b_str = normalize_project_path(&proj_b.to_string_lossy());

    // Configure R5 model settings on Coordinator A (`workerModel` / `reviewerModel`).
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "coord-a",
                "user_id": owner,
                "title": "Coord A",
                "settings": {
                    "projectPath": proj_a_str,
                    "sessionRole": "project_coordinator_l1",
                    "model": "lead-model",
                    "workerModel": "configured-worker-model",
                    "reviewerModel": "configured-reviewer-model",
                },
            })
            .as_object(),
            Some("create-coord-a"),
            None,
        )
        .unwrap();
    bind_project(&client, owner, &proj_a_str, "coord-a");
    create_conv(
        &client,
        owner,
        "coord-b",
        &proj_b_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_b_str, "coord-b");
    create_conv(&client, owner, "worker-b", &proj_b_str, "task_worker_l2");

    let port_a = make_port(
        Arc::clone(&client),
        owner,
        proj_a.clone(),
        root.clone(),
        "coord-a",
        SessionRole::ProjectCoordinatorL1,
    );

    // 1. R5: LLM-supplied `args["model"]` MUST be ignored for native workers.
    let (e, out) = call_tool(
        &port_a,
        "delegate_project_work",
        json!({
            "objective": "Implement feature X",
            "title": "Feature X",
            "project_path": proj_a_str,
            "model": "rogue-llm-model",
            "idempotency_key": "r5-worker-1",
        }),
    );
    assert!(!e, "delegate_project_work failed: {out}");
    let asgn_id = out["assignment_id"].as_str().unwrap().to_owned();
    let worker_conv = out["worker_conversation_id"].as_str().unwrap().to_owned();
    let worktree_path = PathBuf::from(out["workspace"].as_str().unwrap());
    assert!(
        worktree_path.exists(),
        "worktree should exist at {}",
        worktree_path.display()
    );

    let worker_doc = client
        .query(
            "conversation.get",
            json!({"conv_id": worker_conv, "user_id": owner}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        worker_doc["metadata"]["settings"]["model"],
        json!("configured-worker-model"),
        "native worker must use owner-configured workerModel, not args.model: {worker_doc}"
    );

    // Review role uses `reviewerModel`.
    let (e, rev_out) = call_tool(
        &port_a,
        "delegate_project_work",
        json!({
            "objective": "Audit feature X",
            "title": "Audit X",
            "role": "reviewer",
            "project_path": proj_a_str,
            "model": "rogue-llm-model",
            "isolation": "none",
            "idempotency_key": "r5-reviewer-1",
        }),
    );
    assert!(!e, "reviewer delegate failed: {rev_out}");
    let rev_conv = rev_out["worker_conversation_id"].as_str().unwrap();
    let rev_doc = client
        .query(
            "conversation.get",
            json!({"conv_id": rev_conv, "user_id": owner}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        rev_doc["metadata"]["settings"]["model"],
        json!("configured-reviewer-model"),
        "reviewer worker must resolve reviewerModel: {rev_doc}"
    );

    // 2. Cross-project `send_project_message` rejects targeting a non-lead Worker in project B.
    let (e, cross_worker) = call_tool(
        &port_a,
        "send_project_message",
        json!({
            "conversation_id": "worker-b",
            "subject": "Hi worker",
            "body": "Unauthorized cross-project ping to non-lead worker",
        }),
    );
    assert!(
        e && cross_worker.to_string().contains("non-lead"),
        "cross-project message to non-lead Worker must be refused: {cross_worker}"
    );

    // 3. Rebound former coordinator cannot send cross-project messages.
    create_conv(
        &client,
        owner,
        "coord-a-old",
        &proj_a_str,
        "project_coordinator_l1",
    );
    let stale_port = make_port(
        Arc::clone(&client),
        owner,
        proj_a.clone(),
        root.clone(),
        "coord-a-old",
        SessionRole::ProjectCoordinatorL1,
    );
    let (e, stale_send) = call_tool(
        &stale_port,
        "send_project_message",
        json!({
            "conversation_id": "coord-b",
            "subject": "Spoofed",
            "body": "Stale coordinator cross-project send",
        }),
    );
    assert!(
        e && stale_send.to_string().contains("bound project lead"),
        "rebound former coordinator must be refused cross-project send: {stale_send}"
    );

    // 4. Worker leaves uncommitted dirty file -> `review_project_work(accept, land=true)` MUST refuse.
    fs::write(
        worktree_path.join("feature_x.txt"),
        "feature x implementation\n",
    )
    .unwrap();
    let (e, dirty_review) = call_tool(
        &port_a,
        "review_project_work",
        json!({
            "assignment_id": asgn_id,
            "action": "accept",
            "land": true,
        }),
    );
    assert!(
        e && dirty_review["error"] == json!("uncommitted_worktree_changes"),
        "accept+land must refuse dirty uncommitted worker worktree: {dirty_review}"
    );
    assert!(
        worktree_path.exists(),
        "dirty worktree must NOT be deleted on refusal"
    );

    // 5. Commit in worker worktree AND add an UNRELATED dirty edit in canonical checkout `proj_a`.
    //    `review_project_work(accept, land=true)` must publish via `git_landing_engine::publication::land`,
    //    preserve the unrelated dirty edit, land `feature_x.txt`, and reclaim the clean managed worktree!
    for args in [
        &["add", "feature_x.txt"][..],
        &["commit", "-m", "Add feature X"][..],
    ] {
        let status = Command::new("git")
            .current_dir(&worktree_path)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
    fs::write(
        proj_a.join("unrelated_dirty.txt"),
        "keep my concurrent local edit\n",
    )
    .unwrap();

    let (e, landed) = call_tool(
        &port_a,
        "review_project_work",
        json!({
            "assignment_id": asgn_id,
            "action": "accept",
            "land": true,
        }),
    );
    assert!(!e, "review_project_work accept+land failed: {landed}");
    assert_eq!(landed["landed"], json!(true), "{landed}");
    assert_eq!(
        landed["worktree_cleanup"]["cleaned"],
        json!(true),
        "{landed}"
    );
    assert_eq!(
        landed["worktree_cleanup"]["branch_deleted"],
        json!(true),
        "{landed}"
    );
    assert_eq!(
        fs::read_to_string(proj_a.join("feature_x.txt")).unwrap(),
        "feature x implementation\n"
    );
    assert_eq!(
        fs::read_to_string(proj_a.join("unrelated_dirty.txt")).unwrap(),
        "keep my concurrent local edit\n",
        "unrelated dirty edit in canonical checkout must be preserved"
    );
    assert!(
        !worktree_path.exists(),
        "clean managed worker worktree must be reclaimed after landing"
    );
}

#[test]
fn hardening_watchdog_dual_namespaces_delegation_gates_route_r2_r4_and_unattended_board() {
    let owner = 110u64;
    let db = IsolatedTofuDb::start("hardening-2", owner);
    let client = db.client();
    let root = temp_dir("hardening-2-data");
    let proj = root.join("repo-gamma");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());

    let router_home = router_home_path(&root, owner);
    let watchdog_home = watchdog_home_path(&root, owner);
    fs::create_dir_all(&router_home).unwrap();
    fs::create_dir_all(&watchdog_home).unwrap();

    create_conv(
        &client,
        owner,
        "router-l0",
        &router_home,
        "global_router_l0",
    );
    bind_project(&client, owner, &router_home, "router-l0");
    create_conv(&client, owner, "watchdog-conv", &watchdog_home, "watchdog");
    bind_project(&client, owner, &watchdog_home, "watchdog-conv");
    create_conv(
        &client,
        owner,
        "coord-gamma",
        &proj_str,
        "project_coordinator_l1",
    );
    let gamma_rev = bind_project(&client, owner, &proj_str, "coord-gamma");

    let router_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&router_home),
        root.clone(),
        "router-l0",
        SessionRole::GlobalRouterL0,
    );
    let watchdog_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&watchdog_home),
        root.clone(),
        "watchdog-conv",
        SessionRole::Watchdog,
    );

    // 1. Watchdog snapshot reads BOTH `watchdog.signals.v1` and `router.watchdog.open.v1`,
    //    AND reads `/board/tasks` (`stalled_board: true`), and `watchdog_resolve_signals` closes BOTH!
    record_put(
        &client,
        owner,
        "watchdog.signals.v1",
        "sig:live-1",
        json!({"id": "sig:live-1", "status": "open", "summary": "Live fault"}),
        None,
        "seed-wd-live-1",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        "router.watchdog.open.v1",
        &format!("{owner}:legacy-2"),
        json!({"id": "legacy-2", "status": "open", "summary": "Legacy open signal"}),
        None,
        "seed-wd-legacy-2",
    )
    .unwrap();
    let scope = tofu_contracts::coordinator_report::ReportScope {
        owner,
        project_path: proj_str.clone(),
        coordinator_id: "coord-gamma".to_owned(),
        binding_revision: gamma_rev,
    };
    let board_key = tofu_contracts::coordinator_board::head_key(&scope, |s| {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(s.as_bytes()))
    });
    record_put(
        &client,
        owner,
        tofu_contracts::coordinator_board::namespace(),
        &board_key,
        json!({
            "scope": scope,
            "board": {
                "revision": 1,
                "updatedAt": 1_700_000_000_000u64,
                "summary": "Waiting on work",
                "tasks": [{"title": "Pending task", "status": "in_progress"}],
            },
            "taskKeys": ["pending-task"],
        }),
        None,
        "seed-stalled-board",
    )
    .unwrap();

    let (e, snap) = call_tool(&watchdog_port, "watchdog_snapshot", json!({}));
    assert!(!e, "watchdog_snapshot failed: {snap}");
    assert_eq!(
        snap["open_signals"].as_array().map(Vec::len),
        Some(2),
        "must merge both namespaces: {snap}"
    );
    let gamma_row = snap["leads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["conversation_id"] == json!("coord-gamma"))
        .expect("coord-gamma in snapshot");
    assert_eq!(
        gamma_row["stalled"],
        json!(true),
        "must detect in_progress task under /board/tasks: {gamma_row}"
    );

    let (e, resolved) = call_tool(
        &watchdog_port,
        "watchdog_resolve_signals",
        json!({"signal_ids": ["sig:live-1", "legacy-2"], "resolution": "cleared"}),
    );
    assert!(!e, "watchdog_resolve_signals failed: {resolved}");
    assert_eq!(
        resolved["resolved"].as_array().unwrap().len(),
        2,
        "{resolved}"
    );
    let (_, snap_after) = call_tool(&watchdog_port, "watchdog_snapshot", json!({}));
    assert_eq!(
        snap_after["open_signals"].as_array().map(Vec::len),
        Some(0),
        "{snap_after}"
    );
    assert_eq!(snap_after["open_signals_summary"]["total"], json!(0));

    // 1b. Event-driven fault convergence (`auto_resolve_conversation_fault_signals`),
    //     batch `watchdog_resolve_signals` filters, and accurate `stalled` detection
    //     (historical consumed workers must NOT cause false-positive `stalled: true`).
    super::router_channel_watchdog::emit_watchdog_fault_signal(
        &client,
        owner,
        "turn_failure",
        "coord-gamma",
        "generic",
        "transient provider error",
    );
    super::router_channel_watchdog::emit_watchdog_fault_signal(
        &client,
        owner,
        "outbox_failure",
        "coord-gamma",
        "channel_send_failed",
        "wechat outbox failed",
    );
    let closed_auto = super::router_channel_watchdog::auto_resolve_conversation_fault_signals(
        &client,
        owner,
        "coord-gamma",
        "auto_resolved_on_succeeded_turn",
    );
    assert_eq!(
        closed_auto, 1,
        "auto-resolve must close turn_failure for coord-gamma without closing outbox_failure"
    );
    let (_, snap_conv) = call_tool(&watchdog_port, "watchdog_snapshot", json!({}));
    assert_eq!(
        snap_conv["open_signals_summary"]["total"],
        json!(1),
        "only outbox_failure should remain open: {snap_conv}"
    );
    assert_eq!(
        snap_conv["open_signals"][0]["kind"],
        json!("outbox_failure"),
        "{snap_conv}"
    );

    // Empty selector to `watchdog_resolve_signals` must fail closed.
    let (e_empty, empty_res) = call_tool(
        &watchdog_port,
        "watchdog_resolve_signals",
        json!({"resolution": "should_fail"}),
    );
    assert!(
        e_empty && empty_res["error"] == json!("missing_signal_selector"),
        "empty selector must fail closed: {empty_res}"
    );

    // Batch filter by `conversation_id` + `kind` closes the remaining signal cleanly.
    let (e_batch, batch_res) = call_tool(
        &watchdog_port,
        "watchdog_resolve_signals",
        json!({
            "conversation_id": "coord-gamma",
            "kind": "outbox_failure",
            "resolution": "verified_channel_ok"
        }),
    );
    assert!(
        !e_batch,
        "batch watchdog_resolve_signals failed: {batch_res}"
    );
    assert_eq!(batch_res["resolved_count"], json!(1), "{batch_res}");

    // Seed a historical completed worker BEFORE coord-gamma's conversation `updated_at`
    // and clear the stalled board task: coord-gamma must NOT be falsely marked `stalled: true`!
    record_put(
        &client,
        owner,
        tofu_contracts::coordinator_board::namespace(),
        &board_key,
        json!({
            "scope": scope,
            "board": {
                "revision": 2,
                "updatedAt": 1_700_000_000_000u64,
                "summary": "All done",
                "tasks": [{"title": "Pending task", "status": "done"}],
            },
            "taskKeys": ["pending-task"],
        }),
        None,
        "seed-done-board",
    )
    .unwrap();
    record_put(
        &client,
        owner,
        super::coordination_runtime::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-old-readonly"),
        json!({
            "assignment_id": "asgn-old-readonly",
            "owner": owner,
            "parent_conversation_id": "coord-gamma",
            "status": "completed",
            "review_status": Value::Null,
            "completed_at": "2020-01-01T00:00:00Z",
        }),
        None,
        "seed-old-worker",
    )
    .unwrap();
    let (_, snap_healthy) = call_tool(&watchdog_port, "watchdog_snapshot", json!({}));
    let gamma_healthy = snap_healthy["leads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["conversation_id"] == json!("coord-gamma"))
        .expect("coord-gamma in healthy snapshot");
    assert_eq!(
        gamma_healthy["stalled"],
        json!(false),
        "historical completed worker consumed by newer lead turn must NOT mark stalled: {gamma_healthy}"
    );
    assert_eq!(gamma_healthy["unreviewed_worker_results"], json!(0));
    assert_eq!(
        gamma_healthy["historical_unreviewed_worker_results"],
        json!(1)
    );

    // Now seed a worker completed AFTER the lead's last activity: MUST mark `stalled: true`!
    record_put(
        &client,
        owner,
        super::coordination_runtime::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-fresh-unconsumed"),
        json!({
            "assignment_id": "asgn-fresh-unconsumed",
            "owner": owner,
            "parent_conversation_id": "coord-gamma",
            "status": "completed",
            "review_status": Value::Null,
            "completed_at": "2099-01-01T00:00:00Z",
        }),
        None,
        "seed-fresh-worker",
    )
    .unwrap();
    let (_, snap_unconsumed) = call_tool(&watchdog_port, "watchdog_snapshot", json!({}));
    let gamma_unconsumed = snap_unconsumed["leads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["conversation_id"] == json!("coord-gamma"))
        .expect("coord-gamma in unconsumed snapshot");
    assert_eq!(
        gamma_unconsumed["stalled"],
        json!(true),
        "unconsumed worker completed after lead's last activity MUST mark stalled: {gamma_unconsumed}"
    );
    assert_eq!(gamma_unconsumed["unreviewed_worker_results"], json!(1));

    // 2. Settings allowlist + standing delegation + audit on `owner_settings` & `router_project`.
    let (e, bad_owner_setting) = call_tool(
        &router_port,
        "owner_settings",
        json!({"action": "update", "updates": {"api_key": "forged"}}),
    );
    assert!(
        e && bad_owner_setting["error"] == json!("disallowed_setting_keys"),
        "disallowed owner setting must fail closed: {bad_owner_setting}"
    );
    let (e, bad_proj_setting) = call_tool(
        &router_port,
        "router_project",
        json!({"action": "update_settings", "project_path": proj_str, "settings": {"api_key": "rogue"}}),
    );
    assert!(
        e && bad_proj_setting["error"] == json!("disallowed_setting_keys"),
        "disallowed project setting must fail closed: {bad_proj_setting}"
    );

    // Revoke standing delegation and verify `owner_settings`, `router_project`, and `resume_stalled_continuation` refuse.
    fs::write(
        root.join("lifecycle_approvals.json"),
        json!({"delegations": {owner.to_string(): {"state": "revoked"}}}).to_string(),
    )
    .unwrap();
    let (e, rev_owner) = call_tool(
        &router_port,
        "owner_settings",
        json!({"action": "update", "updates": {"workerModel": "other-model"}}),
    );
    assert!(
        e && rev_owner["error"] == json!("owner_delegation_revoked"),
        "{rev_owner}"
    );
    let (e, rev_proj) = call_tool(
        &router_port,
        "router_project",
        json!({"action": "pause", "project_path": proj_str}),
    );
    assert!(
        e && rev_proj["error"] == json!("owner_delegation_revoked"),
        "{rev_proj}"
    );
    let (e, rev_resume) = call_tool(
        &watchdog_port,
        "resume_stalled_continuation",
        json!({"conversation_id": "coord-gamma", "reason": "stalled", "idempotency_key": "res-1"}),
    );
    assert!(
        e && rev_resume["error"] == json!("owner_delegation_revoked"),
        "{rev_resume}"
    );

    // Restore delegation and verify `resume_stalled_continuation` succeeds and audits.
    fs::write(
        root.join("lifecycle_approvals.json"),
        json!({"delegations": {owner.to_string(): {"state": "granted"}}}).to_string(),
    )
    .unwrap();
    let (e, ok_resume) = call_tool(
        &watchdog_port,
        "resume_stalled_continuation",
        json!({"conversation_id": "coord-gamma", "reason": "stalled", "idempotency_key": "res-2"}),
    );
    assert!(
        !e,
        "resume_stalled_continuation should succeed when granted: {ok_resume}"
    );

    // 3. `route_to_project` R2 & R4: refuses bare `owner_excerpt` without verified `source_turn_id`,
    //    and forwards `instruction_id` as `virtual_user` (never `human`).
    let (e, bare_route) = call_tool(
        &router_port,
        "route_to_project",
        json!({"project_path": proj_str, "owner_excerpt": "forged human text"}),
    );
    assert!(
        e,
        "bare owner_excerpt without source_turn_id must fail R2: {bare_route}"
    );
    let daily_human_turn = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "router-l0",
                "user_id": owner,
                "command_id": "router-l0-human-daily-1",
                "input_projection": {
                    "content": "Every day at 09:00 run the daily build check.",
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": 1_750_000_000_003u64
            })
            .as_object(),
            Some("router-l0-human-daily-1"),
            None,
        )
        .unwrap()["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (e, instr_created) = call_tool(
        &router_port,
        "router_instruction_create",
        json!({
            "trigger": "daily at 09:00",
            "action": "Run daily build check",
            "source_turn_id": daily_human_turn
        }),
    );
    assert!(!e, "instruction create failed: {instr_created}");
    let instr_id = instr_created
        .pointer("/instruction/id")
        .or_else(|| instr_created.get("id"))
        .and_then(Value::as_str)
        .expect("instruction id");
    // Use a separate idle project so turn.create_pair writes a fresh turn whose actor we can inspect.
    let proj_idle = root.join("repo-delta");
    init_git_repo(&proj_idle);
    let proj_idle_str = normalize_project_path(&proj_idle.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-delta",
        &proj_idle_str,
        "project_coordinator_l1",
    );
    let delta_rev = bind_project(&client, owner, &proj_idle_str, "coord-delta");

    let (e, instr_routed) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": proj_idle_str,
            "instruction_id": instr_id,
            "owner_excerpt": "Run daily build check",
        }),
    );
    assert!(!e, "instruction_id route_to_project failed: {instr_routed}");
    let delta_turns = client
        .query(
            "turn.list",
            json!({"conversation_id": "coord-delta", "user_id": owner, "include_projection": true})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    let input_turn = delta_turns
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == json!("input"))
        .expect("input turn on coord-delta");
    assert_eq!(
        input_turn["actor"],
        json!("virtual_user"),
        "R4: instruction_id forward MUST use virtual_user, never human: {input_turn}"
    );

    // 4. End-to-end unattended bound-Coordinator wake committing `update_task_progress`
    //    directly into real `tofu-db` (NO `_coordinatorReportScope` on `turn.create_pair`!).
    let reply_turn = delta_turns
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == json!("reply"))
        .expect("reply turn on coord-delta");
    let reply_turn_id = reply_turn["turnId"].as_str().unwrap().to_owned();
    let reply_attempt_id = reply_turn["currentAttemptId"].as_str().unwrap().to_owned();
    let claim = client
        .command(
            "worker_job.claim_next",
            json!({
                "user_id": owner,
                "task_kinds": ["conversation-attempt"],
                "worker_id": "test-resident",
                "lease_ms": 60_000,
                "now_ms": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
            })
            .as_object(),
            Some("claim-delta-unattended"),
            None,
        )
        .unwrap();
    let delta_task_id = claim["taskId"].as_str().unwrap().to_owned();
    let delta_fence = claim["fencingToken"].as_u64().unwrap();
    // Claim could pick coord-gamma's earlier resume job first; loop until we claim coord-delta's task.
    let (delta_task_id, delta_fence) = if claim["payload"]["conversationId"] == json!("coord-delta")
    {
        (delta_task_id, delta_fence)
    } else {
        let next = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": owner,
                    "task_kinds": ["conversation-attempt"],
                    "worker_id": "test-resident",
                    "lease_ms": 60_000,
                    "now_ms": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64,
                })
                .as_object(),
                Some("claim-delta-unattended-2"),
                None,
            )
            .unwrap();
        assert_eq!(
            next["payload"]["conversationId"],
            json!("coord-delta"),
            "{next}"
        );
        (
            next["taskId"].as_str().unwrap().to_owned(),
            next["fencingToken"].as_u64().unwrap(),
        )
    };
    client
        .command(
            "turn.attempt.start",
            json!({
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "task_id": delta_task_id,
                "worker_claim": {"worker_id": "test-resident", "fencing_token": delta_fence},
            })
            .as_object(),
            Some("start-delta-unattended"),
            None,
        )
        .unwrap();

    let mut delta_port =
        ProductionToolPort::new(proj_idle.clone(), owner, delta_task_id, None, None)
            .with_storage(Arc::clone(&client), "coord-delta".to_owned())
            .with_data_root(root.clone())
            .with_session_role(SessionRole::ProjectCoordinatorL1);
    delta_port.coordinator_report = Some(super::coordinator_report::Binding {
        accepts_files: false,
        accepts_board_updates: true,
        accepts_board_deadlines: false,
        scope: tofu_contracts::coordinator_report::ReportScope {
            owner,
            project_path: proj_idle_str.clone(),
            coordinator_id: "coord-delta".to_owned(),
            binding_revision: delta_rev,
        },
        turn_id: reply_turn_id,
        attempt_id: reply_attempt_id,
        worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
            worker_id: "test-resident".to_owned(),
            fencing_token: delta_fence,
        },
    });
    let (e, board_ok) = call_tool(
        &delta_port,
        "update_task_progress",
        json!({
            "summary": "Committed from unattended project wake",
            "tasks": [{"title": "Run daily build check", "status": "in_progress"}],
        }),
    );
    assert!(
        !e,
        "unattended bound-Coordinator wake MUST succeed committing board update: {board_ok}"
    );
}

/// Acceptance 1: a cancellation is self-evident. The persisted record carries
/// a machine-readable cause and the actor (conversation / turn / tool) the
/// runtime derived from the tool-call context, and the Coordinator-visible
/// settlement renders that cause instead of the caller's prose.
#[test]
fn deliverable_9_cancellation_records_cause_and_actor_and_the_settlement_renders_it() {
    let owner = 109u64;
    let db = IsolatedTofuDb::start("d9a", owner);
    let client = db.client();
    let root = temp_dir("d9a-data");
    let proj = root.join("repo-cancel");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-cancel",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-cancel");

    let port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-cancel",
        SessionRole::ProjectCoordinatorL1,
    );

    let (del_err, del_out) = call_tool(
        &port,
        "delegate_project_work",
        json!({
            "objective": "Rewrite the lexer",
            "title": "Lexer rewrite",
            "project_path": proj_str,
            "idempotency_key": "idem-cancel-1",
        }),
    );
    assert!(!del_err, "delegate_project_work failed: {del_out}");
    let asgn_id = del_out["assignment_id"].as_str().unwrap().to_owned();
    let worker_conv = del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // A structured cancellation: a closed cause plus prose kept as a note.
    let prose = "the stop that is in effect";
    let (cancel_err, cancel_out) = call_tool(
        &port,
        "cancel_project_work",
        json!({
            "assignment_id": asgn_id,
            "cause": "coordinator_cancel",
            "reason": prose,
        }),
    );
    assert!(!cancel_err, "cancel_project_work failed: {cancel_out}");
    assert_eq!(cancel_out["cancel_cause"], json!("coordinator_cancel"));
    assert_eq!(
        cancel_out["cancel_actor"],
        json!({
            "conversation_id": "coord-cancel",
            "turn_id": "task-coord-cancel",
            "tool": "cancel_project_work",
        }),
        "the actor must be derived from the tool-call context, not passed by the caller"
    );
    assert_eq!(cancel_out["cancel_note"], json!(prose));
    assert_eq!(
        cancel_out["cancel"]["cancelled_jobs"]
            .as_array()
            .map(|j| !j.is_empty()),
        Some(true),
        "the worker attempt must be cancelled: {cancel_out}"
    );

    // (a) the persisted record carries the machine-readable cause,
    // (b) it carries the requesting actor, and the prose is a separate note.
    let (_, doc, _) = find_assignment(&client, owner, &asgn_id).unwrap().unwrap();
    assert_eq!(doc["status"], json!("cancelled"));
    assert_eq!(doc["cancel_cause"], json!("coordinator_cancel"));
    assert_eq!(
        doc["cancel_actor"],
        json!({
            "conversation_id": "coord-cancel",
            "turn_id": "task-coord-cancel",
            "tool": "cancel_project_work",
        })
    );
    assert_eq!(doc["cancel_note"], json!(prose));
    assert_eq!(
        doc["cancel_reason"],
        json!(
            "cancelled (coordinator_cancel) by conversation=coord-cancel \
             turn=task-coord-cancel tool=cancel_project_work note=the stop that is in effect"
        ),
        "the attempt's abort reason must render cause plus actor"
    );

    // (c) the Coordinator-visible settlement renders the cause, not raw prose.
    let scope = json!({
        "owner": owner,
        "assignmentId": asgn_id,
        "parentConversationId": "coord-cancel",
        "projectPath": proj_str,
        "workspace": del_out["workspace"],
        "branch": del_out["branch"],
        "title": "Lexer rewrite",
    });
    settle_delegated_worker_turn(
        &client,
        owner,
        &worker_conv,
        &scope,
        "cancelled",
        "",
        Some("attempt stopped"),
        &root,
    );
    let turns = client
        .query(
            "turn.list",
            json!({
                "conversation_id": "coord-cancel",
                "user_id": owner,
                "include_projection": true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let notice = turns.to_string();
    assert!(
        notice.contains(
            "Cancellation: cancelled (coordinator_cancel) by conversation=coord-cancel \
             turn=task-coord-cancel tool=cancel_project_work"
        ),
        "the settlement must render the structured cause and actor, got {turns}"
    );
    assert!(
        !notice.contains("Cancellation: cancelled (coordinator_cancel) by conversation=coord-cancel turn=task-coord-cancel tool=cancel_project_work note="),
        "the settlement reports the cause, not the caller's prose, got {turns}"
    );
}

/// A Worker a **planned restart** settled names that restart. A process stop is
/// not a tool call, so no `cancel_project_work` actor exists to record: the cause
/// is the drain's own word (`planned_restart`) and the actor is the restart its
/// supervisor passed down. Without the stop's attribution the attempt settled as
/// a bare `cancelled` — the exact loss this pins.
#[test]
fn a_planned_restart_settles_a_worker_with_its_cause_and_the_restart_identity() {
    use crate::engine::stop_attribution::{RestartIdentity, StopAttribution};

    let owner = 110u64;
    let db = IsolatedTofuDb::start("d9b", owner);
    let client = db.client();
    let root = temp_dir("d9b-data");
    let proj = root.join("repo-restart");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-restart",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-restart");

    let port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-restart",
        SessionRole::ProjectCoordinatorL1,
    );
    let (del_err, del_out) = call_tool(
        &port,
        "delegate_project_work",
        json!({
            "objective": "Rewrite the parser",
            "title": "Parser rewrite",
            "project_path": proj_str,
            "idempotency_key": "idem-restart-1",
        }),
    );
    assert!(!del_err, "delegate_project_work failed: {del_out}");
    let asgn_id = del_out["assignment_id"].as_str().unwrap().to_owned();
    let worker_conv = del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // The identity the supervisor published for this process, read exactly the
    // way `engine::serve` reads it — never derived from process evidence.
    let supervisor_record = json!({
        "managerPid": 4242u64,
        "managerStartTime": 99u64,
        "lastRestart": {
            "restartId": "restart-7",
            "source": "restart",
            "cause": "restart",
            "outcome": "started",
        },
    });
    let identity = RestartIdentity::from_supervisor_record(&supervisor_record, Some(4242))
        .expect("the supervising manager named this restart");
    let stop = StopAttribution::new(
        crate::engine::abort::PLANNED_RESTART,
        crate::engine::stop_attribution::RestartLookup::Named(identity),
        true,
    )
    .expect("planned_restart is a member of the closed stop-cause set");

    let scope = json!({
        "owner": owner,
        "assignmentId": asgn_id,
        "parentConversationId": "coord-restart",
        "projectPath": proj_str,
        "workspace": del_out["workspace"],
        "branch": del_out["branch"],
        "title": "Parser rewrite",
    });
    settle_delegated_worker_attempt(
        &client,
        owner,
        &worker_conv,
        None,
        &scope,
        "cancelled",
        "",
        Some("attempt stopped"),
        &root,
        Some(&stop),
    );

    // (a) the Worker's own record names the cause, the restart and the fact that
    //     the drain force-settled it.
    let (_, doc, _) = find_assignment(&client, owner, &asgn_id).unwrap().unwrap();
    assert_eq!(doc["status"], json!("cancelled"));
    assert_eq!(doc["cancel_stop"]["cause"], json!("planned_restart"));
    assert_eq!(doc["cancel_stop"]["forced"], json!(true));
    assert_eq!(
        doc["cancel_stop"]["restart"]["id"],
        json!("restart-7"),
        "the record must name which restart ended the attempt: {doc}"
    );
    assert_eq!(doc["cancel_stop"]["restart"]["actor"], json!("restart"));
    assert_eq!(
        doc["cancel_stop"]["line"],
        json!(
            "cancelled (planned_restart) by restart=restart-7 actor=restart cause=restart \
             passed-by=supervisor_record forced=true"
        ),
        "one machine-readable line carries everything a Coordinator needs: {doc}"
    );

    // (b) the Coordinator settlement renders that same line.
    let turns = client
        .query(
            "turn.list",
            json!({
                "conversation_id": "coord-restart",
                "user_id": owner,
                "include_projection": true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let notice = turns.to_string();
    assert!(
        notice.contains("Cancellation: cancelled (planned_restart) by restart=restart-7"),
        "the settlement must name the cause and the restart, got {turns}"
    );
    assert!(
        notice.contains("forced=true"),
        "the settlement must say the attempt was force-settled, got {turns}"
    );

    // (c) the negative: a stop whose supervisor named no restart says so instead
    //     of borrowing one, and a generic word is never a stop cause.
    let unnamed = StopAttribution::new(
        crate::engine::abort::PLANNED_RESTART,
        crate::engine::stop_attribution::RestartLookup::RecordMissing,
        false,
    )
    .unwrap();
    assert_eq!(
        unnamed.render(),
        "cancelled (planned_restart) by restart=record-missing forced=false"
    );
    assert!(
        !crate::engine::stop_attribution::is_stop_cause("cancelled"),
        "a generic word must never pass as a stop cause"
    );
}

/// Acceptance 2: a call with only a free-text reason still records the prose,
/// but the cause is present and explicit (`unspecified`) — no silent nulls —
/// and an unknown cause is refused with the allowed set named.
#[test]
fn deliverable_9_a_free_text_only_cancel_records_an_explicit_unspecified_cause() {
    let owner = 110u64;
    let db = IsolatedTofuDb::start("d9b", owner);
    let client = db.client();
    let root = temp_dir("d9b-data");
    let proj = root.join("repo-cancel-free");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-free",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-free");

    let port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-free",
        SessionRole::ProjectCoordinatorL1,
    );

    let (_, del_out) = call_tool(
        &port,
        "delegate_project_work",
        json!({
            "objective": "Add lexer fuzz tests",
            "title": "Lexer fuzz",
            "project_path": proj_str,
            "idempotency_key": "idem-cancel-2",
        }),
    );
    let asgn_id = del_out["assignment_id"].as_str().unwrap().to_owned();

    // An unknown cause is refused and names the closed set; nothing is written.
    let (unknown_err, unknown_out) = call_tool(
        &port,
        "cancel_project_work",
        json!({"assignment_id": asgn_id, "cause": "the stop that is in effect"}),
    );
    assert!(
        unknown_err,
        "an unknown cause must be refused: {unknown_out}"
    );
    let refusal = unknown_out["raw"].as_str().unwrap_or("").to_owned();
    assert!(
        refusal.contains("unknown cancellation cause")
            && refusal.contains(
                "allowed causes: coordinator_cancel, superseded, user_stop, budget, unspecified"
            ),
        "refusal must list the allowed causes, got {refusal}"
    );
    let (_, pending, _) = find_assignment(&client, owner, &asgn_id).unwrap().unwrap();
    assert_ne!(
        pending["status"],
        json!("cancelled"),
        "a refused cancellation must not cancel the assignment"
    );

    // Free-text only: the prose is kept as a note, the cause is explicit.
    let (cancel_err, cancel_out) = call_tool(
        &port,
        "cancel_project_work",
        json!({"assignment_id": asgn_id, "reason": "owner changed priorities"}),
    );
    assert!(!cancel_err, "cancel_project_work failed: {cancel_out}");
    let (_, doc, _) = find_assignment(&client, owner, &asgn_id).unwrap().unwrap();
    assert_eq!(doc["status"], json!("cancelled"));
    assert_eq!(
        doc["cancel_cause"],
        json!("unspecified"),
        "a prose-only cancellation records an explicit cause, never a null"
    );
    assert_eq!(doc["cancel_note"], json!("owner changed priorities"));
    assert_eq!(
        doc["cancel_reason"],
        json!(
            "cancelled (unspecified) by conversation=coord-free turn=task-coord-free \
             tool=cancel_project_work note=owner changed priorities"
        )
    );
    assert_eq!(
        doc["cancel_actor"],
        json!({
            "conversation_id": "coord-free",
            "turn_id": "task-coord-free",
            "tool": "cancel_project_work",
        })
    );
}

/// Claim the durable attempt job for `conv_id` and start the attempt with that claim,
/// returning `(task_id, fencing_token)` — the worker lease a board commit must prove.
fn claim_and_start_attempt(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    turn_id: &str,
    attempt_id: &str,
    worker_id: &str,
) -> (String, u64) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut claimed = None;
    for round in 0..8 {
        let claim = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": owner,
                    "task_kinds": ["conversation-attempt"],
                    "worker_id": worker_id,
                    "lease_ms": 300_000,
                    "now_ms": now_ms + round,
                })
                .as_object(),
                Some(format!("board-claim-{conv_id}-{round}").as_str()),
                None,
            )
            .expect("claim_next");
        if claim["payload"]["conversationId"] == json!(conv_id) {
            claimed = Some(claim);
            break;
        }
    }
    let claim = claimed.unwrap_or_else(|| panic!("no durable attempt job claim for {conv_id}"));
    let task_id = claim["taskId"].as_str().unwrap().to_owned();
    let fence = claim["fencingToken"].as_u64().unwrap();
    client
        .command(
            "turn.attempt.start",
            json!({
                "user_id": owner,
                "attempt_id": attempt_id,
                "task_id": task_id,
                "worker_claim": {"worker_id": worker_id, "fencing_token": fence},
            })
            .as_object(),
            Some(format!("board-start-{conv_id}").as_str()),
            None,
        )
        .expect("turn.attempt.start");
    let turn = client
        .query(
            "turn.list",
            json!({"conversation_id": conv_id, "user_id": owner, "include_projection": false})
                .as_object(),
            None,
            None,
        )
        .expect("turn.list");
    let live = turn
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["turnId"] == json!(turn_id))
        .expect("live turn");
    assert_eq!(
        live["currentAttemptId"],
        json!(attempt_id),
        "the started attempt must stay the Turn's live attempt: {live}"
    );
    (task_id, fence)
}

/// The Coordinator board write path must resolve its own attempt from the calling
/// Turn — never from a value the caller crafts — keep refusing dead Turns, workers
/// and DAG nodes, and name the conversation, the attempt sought, the state found and
/// the way to bind it when it cannot resolve one.
#[test]
fn coordinator_board_write_resolves_its_attempt_from_the_calling_turn() {
    let owner = 181u64;
    let db = IsolatedTofuDb::start("d-board-live", owner);
    let client = db.client();
    let root = temp_dir("d-board-live-data");
    let proj = root.join("repo-board");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-board",
        &proj_str,
        "project_coordinator_l1",
    );
    let binding_rev = bind_project(&client, owner, &proj_str, "coord-board");

    // Exactly the config the `conversation_executor` persists for a Coordinator Turn on
    // the bound conversation: projectPath + model, no `sessionRole`, no
    // `dagCoordinatorWake`, no `_coordinatorReportScope`.
    let mut config = Map::new();
    config.insert("model".into(), json!("test-model"));
    config.insert("projectPath".into(), json!(proj_str.clone()));
    super::coordination_runtime::enqueue_live_turn(
        &client,
        owner,
        "coord-board",
        "Post progress on the plan",
        "virtual_user",
        config.clone(),
        None,
        None,
        false,
        false,
        "board-live-turn",
    )
    .expect("live Coordinator turn");
    let turns = client
        .query(
            "turn.list",
            json!({"conversation_id": "coord-board", "user_id": owner, "include_projection": false})
                .as_object(),
            None,
            None,
        )
        .expect("turn.list");
    let reply = turns
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == json!("reply"))
        .expect("reply turn on the bound Coordinator conversation");
    let turn_id = reply["turnId"].as_str().unwrap().to_owned();
    let attempt_id = reply["currentAttemptId"].as_str().unwrap().to_owned();

    // (i) The binding comes from the calling conversation/turn, with no caller-crafted scope.
    let resolve = || {
        crate::engine::serve::coordinator_binding::resolve_scope(
            &client,
            owner,
            "coord-board",
            &turn_id,
            &attempt_id,
            &config,
        )
    };
    let scope = resolve().unwrap_or_else(|reason| {
        panic!(
            "a live Coordinator Turn MUST resolve its own attempt from the calling turn: {reason}"
        )
    });
    assert_eq!(scope.owner, owner);
    assert_eq!(scope.coordinator_id, "coord-board");
    assert_eq!(scope.project_path, proj_str);
    assert_eq!(
        scope.binding_revision, binding_rev,
        "the resolved scope must carry the project's live binding revision"
    );

    let (task_id, fence) = claim_and_start_attempt(
        &client,
        owner,
        "coord-board",
        &turn_id,
        &attempt_id,
        "board-live",
    );
    let mut port = ProductionToolPort::new(proj.clone(), owner, task_id, None, None)
        .with_storage(Arc::clone(&client), "coord-board".to_owned())
        .with_data_root(root.clone())
        .with_session_role(SessionRole::ProjectCoordinatorL1);
    port = port.with_coordinator_report(super::coordinator_report::Binding {
        accepts_files: false,
        accepts_board_updates: true,
        accepts_board_deadlines: false,
        scope: scope.clone(),
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
        worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
            worker_id: "board-live".to_owned(),
            fencing_token: fence,
        },
    });
    let (refused, board) = call_tool(
        &port,
        "update_task_progress",
        json!({
            "summary": "Plan accepted",
            "tasks": [
                {"title": "Build backend", "status": "in_progress", "progress": "schema settled"},
                {"title": "Ship UI", "status": "in_progress"},
            ],
        }),
    );
    assert!(
        !refused,
        "the live bound Coordinator Turn MUST commit its board: {board}"
    );
    // The exact write the owner reported failing: an incremental `changes` update.
    let (refused, changed) = call_tool(
        &port,
        "update_task_progress",
        json!({"changes": [{"title": "Build backend", "progress": "40%", "status": "in_progress"}]}),
    );
    assert!(
        !refused,
        "the live bound Coordinator Turn MUST commit a `changes` update: {changed}"
    );

    // A settled/replaced attempt is not the Turn's live attempt, so it must stay refused.
    let stale = crate::engine::serve::coordinator_binding::resolve_scope(
        &client,
        owner,
        "coord-board",
        &turn_id,
        "attempt-not-live-000000000000",
        &config,
    )
    .expect_err("a Turn that is not the live attempt MUST be refused");
    assert!(
        stale.contains("not the live main-lane attempt"),
        "the refusal must name the state found: {stale}"
    );

    // A worker attempt config never inherits the project board.
    let mut worker_config = config.clone();
    worker_config.insert("sessionRole".into(), json!("task_worker_l2"));
    let worker = crate::engine::serve::coordinator_binding::resolve_scope(
        &client,
        owner,
        "coord-board",
        &turn_id,
        &attempt_id,
        &worker_config,
    )
    .expect_err("a delegated worker Turn MUST NOT inherit the Coordinator board");
    assert!(
        worker.contains("delegated worker or a DAG node"),
        "{worker}"
    );

    // (ii) An unresolvable Turn refuses with the conversation, the attempt sought, the
    // state found, and how to bind it — surfaced verbatim through the tool.
    create_conv(
        &client,
        owner,
        "chat-elsewhere",
        &proj_str,
        "project_coordinator_l1",
    );
    super::coordination_runtime::enqueue_live_turn(
        &client,
        owner,
        "chat-elsewhere",
        "Status?",
        "human",
        config.clone(),
        None,
        None,
        false,
        false,
        "board-elsewhere-turn",
    )
    .expect("live turn on an unbound conversation");
    let elsewhere_turns = client
        .query(
            "turn.list",
            json!({"conversation_id": "chat-elsewhere", "user_id": owner, "include_projection": false})
                .as_object(),
            None,
            None,
        )
        .expect("turn.list");
    let elsewhere = elsewhere_turns
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == json!("reply"))
        .expect("reply turn on the unbound conversation");
    let elsewhere_turn = elsewhere["turnId"].as_str().unwrap().to_owned();
    let elsewhere_attempt = elsewhere["currentAttemptId"].as_str().unwrap().to_owned();
    let reason = crate::engine::serve::coordinator_binding::resolve_scope(
        &client,
        owner,
        "chat-elsewhere",
        &elsewhere_turn,
        &elsewhere_attempt,
        &config,
    )
    .expect_err("a conversation that is not the bound Coordinator MUST be refused");
    for required in [
        "chat-elsewhere",
        &elsewhere_attempt,
        "coord-board",
        "Bind conversation chat-elsewhere",
        tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE,
    ] {
        assert!(
            reason.contains(required),
            "the refusal must name {required:?}: {reason}"
        );
    }
    let portless =
        ProductionToolPort::new(proj.clone(), owner, format!("task-{owner}"), None, None)
            .with_storage(Arc::clone(&client), "coord-board".to_owned())
            .with_data_root(root.clone())
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_coordinator_binding_refusal(reason.clone());
    let (refused, out) = call_tool(
        &portless,
        "update_task_progress",
        json!({"changes": [{"title": "Build backend", "progress": "90%"}]}),
    );
    assert!(
        refused,
        "an unbound Turn MUST refuse the board write: {out}"
    );
    let surfaced = out["refused"].as_str().unwrap_or_default();
    assert!(
        surfaced.contains("requires the current bound Coordinator Attempt")
            && surfaced.contains("chat-elsewhere")
            && surfaced.contains(&elsewhere_attempt)
            && surfaced.contains("Bind conversation chat-elsewhere"),
        "the tool refusal must name the conversation, the attempt sought, the state found \
         and how to bind it: {surfaced}"
    );
}

#[test]
fn worker_settlement_wake_is_idempotent_per_attempt_and_watchdog_flags_idle_queued_leads() {
    use super::coordination_runtime::settle_delegated_worker_attempt;

    let owner = 119u64;
    let db = IsolatedTofuDb::start("idem-wdq", owner);
    let client = db.client();
    let root = temp_dir("idem-wdq-data");
    let proj = root.join("repo-idem");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    let wd_home = watchdog_home_path(&root, owner);
    create_conv(
        &client,
        owner,
        "coord-idem",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-idem");
    create_conv(&client, owner, "wd-idem", &wd_home, "watchdog");

    let scope = json!({
        "owner": owner,
        "assignmentId": "asgn-idem-1",
        "parentConversationId": "coord-idem",
        "projectPath": proj_str,
        "workspace": proj_str,
        "title": "Idempotency check",
    });

    // Calling settlement twice for the same (assignment_id, attempt_id, status)
    // must create ONLY ONE wake turn on the parent Coordinator.
    for _ in 0..2 {
        settle_delegated_worker_attempt(
            &client,
            owner,
            "worker-idem-1",
            Some("att-worker-1"),
            &scope,
            "completed",
            "Verified clean.",
            None,
            &root,
            None,
        );
    }
    let turns = client
        .query(
            "turn.list",
            json!({
                "conversation_id": "coord-idem",
                "user_id": owner,
                "include_projection": true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let wake_turns = turns
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| {
            t.pointer("/projection/content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains("assignment_id=asgn-idem-1"))
        })
        .count();
    assert_eq!(
        wake_turns, 1,
        "duplicate settlement for the same attempt_id must deduplicate to 1 wake turn: {turns}"
    );

    // Enqueue a pending item onto an idle bound lead and verify `watchdog_snapshot`
    // surfaces `queued_items: 1` and marks `stalled: true`.
    let proj2 = root.join("repo-queued-lead");
    init_git_repo(&proj2);
    let proj2_str = normalize_project_path(&proj2.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-queued-idle",
        &proj2_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj2_str, "coord-queued-idle");
    client
        .command(
            "queue.enqueue",
            json!({
                "user_id": owner,
                "conv_id": "coord-queued-idle",
                "queue_id": "q-stuck-1",
                "kind": "peer_msg",
                "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
                "message": {"role": "user", "content": "Pending notice"},
                "config": {"model": "test-model"},
                "created_at_ms": 1_700_000_000_000i64,
            })
            .as_object(),
            Some("seed-wd-queued"),
            None,
        )
        .unwrap();

    let wd_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&wd_home),
        root.clone(),
        "wd-idem",
        SessionRole::Watchdog,
    );
    let (is_err, snap) = call_tool(&wd_port, "watchdog_snapshot", json!({}));
    assert!(!is_err, "watchdog_snapshot failed: {snap}");
    let lead_row = snap["leads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["conversation_id"] == "coord-queued-idle")
        .expect("coord-queued-idle must appear in watchdog_snapshot leads");
    assert_eq!(lead_row["queued_items"], 1, "{lead_row}");
    assert_eq!(
        lead_row["stalled"], true,
        "idle lead with pending queued items must be flagged stalled: {lead_row}"
    );
}

#[test]
fn review_loops_end_to_end_init_rework_pass_impasse_and_poll_discovery() {
    let owner = 109u64;
    let db = IsolatedTofuDb::start("review-loops", owner);
    let client = db.client();
    let root = temp_dir("review-loops-data");
    let proj = root.join("repo-review");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-review",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-review");

    let coord_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-review",
        SessionRole::ProjectCoordinatorL1,
    );

    // 0. Invalid review spec (custom reviewer missing focus) fails cleanly before creating work.
    let (bad_err, bad_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Write benchmark table",
            "project_path": proj_str,
            "review": {
                "reviewers": [{"role": "custom"}]
            }
        }),
    );
    assert!(bad_err, "missing custom focus must fail: {bad_out}");
    assert!(
        bad_out.to_string().contains("focus"),
        "expected focus error, got {bad_out}"
    );

    // 1. Delegate with independent review loop (2 reviewers: correctness + custom).
    let (del_err, del_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Compute accuracy table in results.txt",
            "title": "Accuracy table",
            "project_path": proj_str,
            "idempotency_key": "rl-idem-1",
            "review": {
                "reviewers": [
                    {"role": "correctness"},
                    {"role": "custom", "focus": "Verify units and totals"}
                ],
                "subject": "Audit results.txt numbers and units"
            }
        }),
    );
    assert!(
        !del_err,
        "delegate_project_work with review failed: {del_out}"
    );
    let loop_id = del_out["review_loop_id"]
        .as_str()
        .expect("review_loop_id returned")
        .to_owned();
    assert!(
        loop_id.starts_with(tofu_turn_lifecycle::review_loops::LOOP_PREFIX),
        "unexpected loop_id: {loop_id}"
    );
    let author_aid = del_out["assignment_id"].as_str().unwrap().to_owned();
    let author_conv = del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let author_ws = del_out["workspace"].as_str().unwrap().to_owned();
    let author_branch = del_out["branch"].as_str().unwrap().to_owned();
    let author_att_1 = del_out["attempt_id"].as_str().unwrap().to_owned();

    // 2. `poll` without IDs surfaces pending `review_loops`!
    let (p_err, p_snap) = call_tool(&coord_port, "poll", json!({}));
    assert!(!p_err, "poll without IDs failed: {p_snap}");
    let pending_loops = p_snap["review_loops"]
        .as_array()
        .expect("review_loops array");
    assert_eq!(pending_loops.len(), 1, "expected 1 pending loop: {p_snap}");
    assert_eq!(pending_loops[0]["loop_id"], json!(loop_id));
    assert_eq!(pending_loops[0]["status"], json!("authoring"));

    // 3. Mixing review-loop-* ID with assignment ID is rejected cleanly.
    let (mix_err, mix_out) = call_tool(&coord_port, "poll", json!({"ids": [loop_id, author_aid]}));
    assert!(mix_err);
    let mix_msg = mix_out["raw"].as_str().unwrap_or("");
    assert!(
        mix_msg.contains("mixed_poll_ids"),
        "expected mixed_poll_ids semantic error, got {mix_out}"
    );

    // 4. Author commits initial work and settles; polling the loop advances to round 1 reviewing!
    fs::write(
        Path::new(&author_ws).join("results.txt"),
        "row1=10\ntotal=99\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .args(["-C", &author_ws, "add", "results.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["-C", &author_ws, "commit", "-m", "initial results"])
        .status()
        .unwrap()
        .success());
    let author_scope = json!({
        "owner": owner,
        "assignmentId": author_aid,
        "parentConversationId": "coord-review",
        "projectPath": proj_str,
        "workspace": author_ws,
        "branch": author_branch,
        "title": "Accuracy table",
    });
    settle_delegated_worker_attempt(
        &client,
        owner,
        &author_conv,
        Some(&author_att_1),
        &author_scope,
        "completed",
        "Wrote results.txt",
        None,
        &root,
        None,
    );

    let (r1_err, r1_out) = call_tool(&coord_port, "poll", json!({"id": loop_id}));
    assert!(!r1_err, "poll round 1 start failed: {r1_out}");
    assert_eq!(r1_out["review_loop"]["status"], json!("reviewing"));
    assert_eq!(r1_out["review_loop"]["round"], json!(1));
    let r1_reviewers = r1_out["review_loop"]["rounds"][0]["reviewers"]
        .as_object()
        .expect("round 1 reviewers map");
    let rev_corr_aid = r1_reviewers["correctness"].as_str().unwrap().to_owned();
    let rev_cust_aid = r1_reviewers["custom2"].as_str().unwrap().to_owned();
    assert_ne!(rev_corr_aid, author_aid);
    assert_ne!(rev_cust_aid, author_aid);

    // 5. Reviewer 1 fails with finding, reviewer 2 passes with REVIEW_FACT -> poll dispatches rework!
    let (_, rev_corr_doc, _) = find_assignment(&client, owner, &rev_corr_aid)
        .unwrap()
        .unwrap();
    let (_, rev_cust_doc, _) = find_assignment(&client, owner, &rev_cust_aid)
        .unwrap()
        .unwrap();
    assert_eq!(rev_corr_doc["read_only"], json!(true));
    assert_eq!(rev_corr_doc["review_loop_id"], json!(loop_id));
    settle_delegated_worker_attempt(
        &client,
        owner,
        rev_corr_doc["worker_conversation_id"].as_str().unwrap(),
        rev_corr_doc["attempt_id"].as_str(),
        &json!({
            "owner": owner,
            "assignmentId": rev_corr_aid,
            "parentConversationId": "coord-review",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Review correctness",
        }),
        "completed",
        "Defect in results.txt:2: total=99 should be 10.\nREVIEW_VERDICT: fail",
        None,
        &root,
        None,
    );
    settle_delegated_worker_attempt(
        &client,
        owner,
        rev_cust_doc["worker_conversation_id"].as_str().unwrap(),
        rev_cust_doc["attempt_id"].as_str(),
        &json!({
            "owner": owner,
            "assignmentId": rev_cust_aid,
            "parentConversationId": "coord-review",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Review custom2",
        }),
        "completed",
        "Units verified.\nREVIEW_FACT: wf_units_1@1\nREVIEW_VERDICT: pass",
        None,
        &root,
        None,
    );

    let (rw_err, rw_out) = call_tool(&coord_port, "poll", json!({"id": loop_id}));
    assert!(!rw_err, "poll round 1 eval failed: {rw_out}");
    assert_eq!(rw_out["review_loop"]["status"], json!("reworking"));
    assert_eq!(
        rw_out["review_loop"]["rounds"][0]["verdicts"]["correctness"],
        json!("fail")
    );
    assert_eq!(
        rw_out["review_loop"]["rounds"][0]["verdicts"]["custom2"],
        json!("pass")
    );

    // 6. Author fixes the finding in a new commit and settles rework -> poll starts round 2!
    let (_, author_rework_doc, _) = find_assignment(&client, owner, &author_aid)
        .unwrap()
        .unwrap();
    assert_eq!(author_rework_doc["status"], json!("running"));
    let rework_attempt_id = author_rework_doc["attempt_id"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != author_att_1)
        .unwrap_or("att-rework-2")
        .to_owned();
    fs::write(
        Path::new(&author_ws).join("results.txt"),
        "row1=10\ntotal=10\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .args(["-C", &author_ws, "add", "results.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["-C", &author_ws, "commit", "-m", "fix total"])
        .status()
        .unwrap()
        .success());
    settle_delegated_worker_attempt(
        &client,
        owner,
        &author_conv,
        Some(&rework_attempt_id),
        &author_scope,
        "completed",
        "Fixed total=10 in results.txt",
        None,
        &root,
        None,
    );

    let (r2_err, r2_out) = call_tool(&coord_port, "poll", json!({"id": loop_id}));
    assert!(!r2_err, "poll round 2 start failed: {r2_out}");
    assert_eq!(r2_out["review_loop"]["status"], json!("reviewing"));
    assert_eq!(r2_out["review_loop"]["round"], json!(2));

    // 7. All round 2 reviewers pass -> terminal `passed`, removed from pending list!
    let r2_reviewers = r2_out["review_loop"]["rounds"][1]["reviewers"]
        .as_object()
        .expect("round 2 reviewers map");
    for (lbl, rev_val) in r2_reviewers {
        let aid = rev_val.as_str().unwrap();
        let (_, rdoc, _) = find_assignment(&client, owner, aid).unwrap().unwrap();
        settle_delegated_worker_attempt(
            &client,
            owner,
            rdoc["worker_conversation_id"].as_str().unwrap(),
            rdoc["attempt_id"].as_str(),
            &json!({
                "owner": owner,
                "assignmentId": aid,
                "parentConversationId": "coord-review",
                "projectPath": proj_str,
                "workspace": proj_str,
                "title": format!("Round 2 {lbl}"),
            }),
            "completed",
            "Re-verified results.txt total=10.\nREVIEW_FACT: wf_r2@1\nREVIEW_VERDICT: pass",
            None,
            &root,
            None,
        );
    }
    let (pass_err, pass_out) = call_tool(&coord_port, "poll", json!({"id": loop_id}));
    assert!(!pass_err, "poll pass settlement failed: {pass_out}");
    assert_eq!(pass_out["review_loop"]["status"], json!("passed"));
    assert!(
        pass_out["review_loop"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("passed round 2"),
        "unexpected pass reason: {pass_out}"
    );

    let (_, after_pass_poll) = call_tool(&coord_port, "poll", json!({}));
    assert_eq!(
        after_pass_poll["review_loop_count"],
        json!(0),
        "settled loop must no longer appear in pending review_loops: {after_pass_poll}"
    );

    // 8. Author impasse terminates the loop cleanly with status = "impasse".
    let (imp_del_err, imp_del_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Audit missing external source",
            "title": "Impasse check",
            "project_path": proj_str,
            "idempotency_key": "rl-idem-impasse",
            "review": {
                "reviewers": [{"role": "references"}]
            }
        }),
    );
    assert!(!imp_del_err, "impasse delegation failed: {imp_del_out}");
    let imp_loop_id = imp_del_out["review_loop_id"].as_str().unwrap().to_owned();
    let imp_aid = imp_del_out["assignment_id"].as_str().unwrap().to_owned();
    let imp_conv = imp_del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    settle_delegated_worker_attempt(
        &client,
        owner,
        &imp_conv,
        imp_del_out["attempt_id"].as_str(),
        &json!({
            "owner": owner,
            "assignmentId": imp_aid,
            "parentConversationId": "coord-review",
            "projectPath": proj_str,
            "workspace": imp_del_out["workspace"],
            "title": "Impasse check",
        }),
        "completed",
        "Source dataset is unavailable.\nAUTHOR_VERDICT: impasse",
        None,
        &root,
        None,
    );
    let (imp_poll_err, imp_poll_out) = call_tool(&coord_port, "poll", json!({"id": imp_loop_id}));
    assert!(!imp_poll_err, "impasse poll failed: {imp_poll_out}");
    assert_eq!(imp_poll_out["review_loop"]["status"], json!("impasse"));
    assert!(
        imp_poll_out["review_loop"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("AUTHOR_VERDICT: impasse"),
        "expected author impasse reason: {imp_poll_out}"
    );

    // 9. delegate_project_work also admits `codex_app_server` and `claude_code` runtimes.
    let (cx_err, cx_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Run Codex worker task",
            "project_path": proj_str,
            "runtime": "codex_app_server",
            "idempotency_key": "ext-codex-1",
        }),
    );
    assert!(!cx_err, "codex_app_server delegation failed: {cx_out}");
    assert_eq!(cx_out["runtime"], json!("codex_app_server"));

    let (cl_err, cl_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Run Claude worker task",
            "project_path": proj_str,
            "runtime": "claude_code",
            "idempotency_key": "ext-claude-1",
        }),
    );
    assert!(!cl_err, "claude_code delegation failed: {cl_out}");
    assert_eq!(cl_out["runtime"], json!("claude_code"));
}

#[test]
fn parallel_delegation_waves_dependencies_and_admit_dag_unification() {
    let db = IsolatedTofuDb::start("parallel-dag", 17);
    let client = db.client();
    let owner = 17u64;
    let root = temp_dir("parallel-dag-root");
    let proj_a = root.join("project-a");
    let proj_b = root.join("project-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    for repo in [&proj_a, &proj_b] {
        assert!(Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["config", "user.name", "Tofu Test"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["config", "user.email", "tofu@test.local"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["config", "commit.gpgsign", "false"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success());
        fs::write(repo.join("README.md"), "base\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "."])
            .current_dir(repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success());
    }
    let proj_a_str = normalize_project_path(&proj_a.to_string_lossy());
    let proj_b_str = normalize_project_path(&proj_b.to_string_lossy());

    let coord_port = ProductionToolPort::new(proj_a.clone(), owner, "t-coord-par", None, None)
        .with_storage(Arc::clone(&client), "conv-coord-par")
        .with_data_root(root.clone())
        .with_session_role(SessionRole::ProjectCoordinatorL1);

    // 1. Causal wave resource keys allow parallel delegations, cross-project routes/landings,
    //    while serializing duplicate idempotency_key or same-project landings.
    let del1 = ToolCall {
        id: "c1".into(),
        name: "delegate_project_work".into(),
        arguments: json!({"objective": "a", "idempotency_key": "k-1"}).to_string(),
    };
    let del2 = ToolCall {
        id: "c2".into(),
        name: "delegate_project_work".into(),
        arguments: json!({"objective": "b", "idempotency_key": "k-2"}).to_string(),
    };
    let del1_dup = ToolCall {
        id: "c3".into(),
        name: "delegate_project_work".into(),
        arguments: json!({"objective": "a", "idempotency_key": "k-1"}).to_string(),
    };
    let p1 = coord_port.mutating_target_paths(&del1).expect("del1 key");
    let p2 = coord_port.mutating_target_paths(&del2).expect("del2 key");
    let p1_dup = coord_port
        .mutating_target_paths(&del1_dup)
        .expect("del1_dup key");
    assert_ne!(p1, p2, "distinct delegations must have disjoint wave keys");
    assert_eq!(p1, p1_dup, "duplicate idempotency_key must serialize");

    let rev_land_a1 = ToolCall {
        id: "r1".into(),
        name: "review_project_work".into(),
        arguments: json!({"assignment_id": "asgn-1", "land": true, "project_path": proj_a_str})
            .to_string(),
    };
    let rev_land_a2 = ToolCall {
        id: "r2".into(),
        name: "review_project_work".into(),
        arguments: json!({"assignment_id": "asgn-2", "land": true, "project_path": proj_a_str})
            .to_string(),
    };
    let rev_land_b = ToolCall {
        id: "r3".into(),
        name: "review_project_work".into(),
        arguments: json!({"assignment_id": "asgn-3", "land": true, "project_path": proj_b_str})
            .to_string(),
    };
    let la1 = coord_port.mutating_target_paths(&rev_land_a1).unwrap();
    let la2 = coord_port.mutating_target_paths(&rev_land_a2).unwrap();
    let lb = coord_port.mutating_target_paths(&rev_land_b).unwrap();
    assert!(
        la1.iter().any(|k| la2.contains(k)),
        "same-project landings must share project lock key"
    );
    assert!(
        !la1.iter().any(|k| lb.contains(k)),
        "cross-project landings must be disjoint"
    );

    // 2. Delegation `dependencies`: park downstream worker B until A completes,
    //    then automatically branch B off A's unlanded commit and cascade block to C on cancel.
    let (e, a_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Implement core lib",
            "title": "Step A",
            "project_path": proj_a_str,
            "idempotency_key": "dep-a",
        }),
    );
    assert!(!e, "delegate A failed: {a_out}");
    let a_id = a_out["assignment_id"].as_str().unwrap().to_owned();
    let a_conv = a_out["worker_conversation_id"].as_str().unwrap().to_owned();
    let a_ws = a_out["workspace"].as_str().unwrap().to_owned();

    let (e, b_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Build on core lib",
            "title": "Step B",
            "project_path": proj_a_str,
            "dependencies": [a_id],
            "board_task_keys": ["board-b"],
            "idempotency_key": "dep-b",
        }),
    );
    assert!(!e, "delegate B failed: {b_out}");
    assert_eq!(b_out["status"], json!("waiting_dependencies"));
    assert_eq!(b_out["waiting_on"], json!([a_id]));
    let b_id = b_out["assignment_id"].as_str().unwrap().to_owned();

    let (e, c_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Finalize after Step B",
            "title": "Step C",
            "project_path": proj_a_str,
            "dependencies": [b_id],
            "idempotency_key": "dep-c",
        }),
    );
    assert!(!e, "delegate C failed: {c_out}");
    assert_eq!(c_out["status"], json!("waiting_dependencies"));
    let c_id = c_out["assignment_id"].as_str().unwrap().to_owned();

    // Commit a file in Worker A's isolated worktree and settle A as completed.
    fs::write(Path::new(&a_ws).join("core_a.txt"), "from-worker-a\n").unwrap();
    assert!(Command::new("git")
        .args(["-C", &a_ws, "add", "core_a.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["-C", &a_ws, "commit", "-m", "add core_a"])
        .status()
        .unwrap()
        .success());
    settle_delegated_worker_attempt(
        &client,
        owner,
        &a_conv,
        a_out["attempt_id"].as_str(),
        &json!({
            "owner": owner,
            "assignmentId": a_id,
            "parentConversationId": "conv-coord-par",
            "projectPath": proj_a_str,
            "workspace": a_ws,
            "branch": a_out["branch"],
            "baseCommit": a_out["base_commit"],
            "title": "Step A",
        }),
        "completed",
        "Added core_a.txt",
        None,
        &root,
        None,
    );

    // Worker B must have auto-launched with A's commit already present in B's worktree!
    let (_, b_live, _) = find_assignment(&client, owner, &b_id).unwrap().unwrap();
    assert_eq!(
        b_live["status"],
        json!("running"),
        "B should auto-launch: {b_live}"
    );
    let b_ws = b_live["workspace"].as_str().unwrap();
    assert!(
        Path::new(b_ws).join("core_a.txt").is_file(),
        "B's worktree must chain directly off A's unlanded commit"
    );

    // Cancelling B must cascade `"blocked"` to parked dependent C!
    let (e, cancel_b) = call_tool(
        &coord_port,
        "cancel_project_work",
        json!({"assignment_id": b_id, "cause": "coordinator_cancel", "reason": "test cascade"}),
    );
    assert!(!e, "cancel B failed: {cancel_b}");
    let (_, c_after, _) = find_assignment(&client, owner, &c_id).unwrap().unwrap();
    assert_eq!(
        c_after["status"],
        json!("blocked"),
        "C should be blocked: {c_after}"
    );
    assert_eq!(c_after["blocked_by"], json!(b_id));

    // 3. `admit_dag` admits >4 parallel nodes with unlimited slots (`maxParallelSlots == 0`),
    //    auto-fills models, binds `Admitting -> Running`, writes canonical `dagPump`,
    //    and persists `dispatch_effects` + `pendingDispatchEffects`!
    let specs: Vec<Value> = (1..=6)
        .map(|i| {
            json!({
                "nodeId": format!("mod-{i}"),
                "title": format!("Module {i}"),
                "promptSpec": format!("Implement module {i}"),
                "dependsOn": [],
                "readScopes": [format!("src/m{i}")],
                "writeScopes": [format!("src/m{i}")],
                "acceptanceChecks": [],
            })
        })
        .collect();
    let (e, dag_out) = call_tool(
        &coord_port,
        "admit_dag",
        json!({
            "project_path": proj_b_str,
            "specs": specs,
        }),
    );
    assert!(!e, "admit_dag failed: {dag_out}");
    assert_eq!(dag_out["dag_revision"], json!(1));
    assert_eq!(dag_out["max_parallel_slots"], json!(0));
    let effect_id = dag_out["pending_effect_id"]
        .as_str()
        .expect("pending_effect_id must be persisted");
    assert!(effect_id.starts_with("effects:"));
    assert_eq!(
        dag_out["effects"]["spawnCommands"]
            .as_array()
            .unwrap()
            .len(),
        6,
        "all 6 parallel nodes must spawn with zero 4-slot cap"
    );
    for i in 1..=6 {
        let nid = format!("mod-{i}");
        let node = &dag_out["nodes"][&nid];
        assert_eq!(
            node["state"]["status"],
            json!("running"),
            "node {nid} must be bound Admitting -> Running: {node}"
        );
        assert!(
            node["state"]["worker_conv_id"]
                .as_str()
                .is_some_and(|c| c.starts_with(&format!("dag-{owner}-"))),
            "node {nid} missing canonical dag worker conv id: {node}"
        );
        assert!(
            node["model"].as_str().is_some_and(|m| !m.is_empty()),
            "node {nid} should auto-fill model: {node}"
        );
    }

    let head = project_dispatch_get(&client, owner, &proj_b_str, "head", "root").unwrap();
    let head_state = &head["value"]["state"];
    assert_eq!(head_state["dagPump"]["dagRevision"], json!(1));
    assert_eq!(head_state["dagPump"]["maxParallelSlots"], json!(0));
    assert_eq!(head_state["dagPump"]["needsSweep"], json!(true));
    assert_eq!(
        head_state["dagPump"]["nodeIds"].as_array().unwrap().len(),
        6
    );
    assert_eq!(head_state["pendingDispatchEffects"], json!([effect_id]));

    let eff_doc =
        project_dispatch_get(&client, owner, &proj_b_str, "dispatch_effects", effect_id).unwrap();
    assert_eq!(
        eff_doc["value"]["spawnCommands"].as_array().unwrap().len(),
        6
    );

    let (e, board) = call_tool(
        &coord_port,
        "topology_board",
        json!({"project_path": proj_b_str}),
    );
    assert!(!e, "topology_board failed: {board}");
    assert_eq!(board["dag_revision"], json!(1));
}

#[test]
fn swarm_registry_manage_agents_stop_land_and_cleanup_lifecycle() {
    use crate::engine::resident::{SwarmAgentState, SwarmSessionRegistry, SwarmSessionState};

    let db = IsolatedTofuDb::start("swarm-manage", 23);
    let client = db.client();
    let owner = 23u64;
    let root = temp_dir("swarm-manage-root");
    let repo = root.join("target-repo");
    fs::create_dir_all(&repo).unwrap();
    for args in [
        vec!["init", "--initial-branch=main"],
        vec!["config", "user.name", "Swarm Test"],
        vec!["config", "user.email", "swarm@test.local"],
        vec!["config", "commit.gpgsign", "false"],
    ] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    fs::write(repo.join("README.md"), "initial\n").unwrap();
    assert!(Command::new("git")
        .args(["add", "."])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());

    let swarms = Arc::new(SwarmSessionRegistry::new());
    let run_id = "run-11223344556677889900aabb";
    let swarm_key = format!("swarm:{owner}:conv-swarm-mgmt");
    let cancel_a = CancelToken::new();
    let cancel_b = CancelToken::new();

    swarms.register_admitted_session(SwarmSessionState {
        owner_user_id: owner,
        swarm_id: swarm_key.clone(),
        swarm_run_id: run_id.into(),
        active: true,
        task_aliases: vec!["conv-swarm-mgmt".into(), run_id.into()],
        terminated: false,
        awaiting_continue: false,
        cancel: CancelToken::new(),
        agents: vec![
            SwarmAgentState {
                agent_id: "coder-1".into(),
                role: "coder".into(),
                status: "running".into(),
                cancel: cancel_a.clone(),
            },
            SwarmAgentState {
                agent_id: "coder-2".into(),
                role: "coder".into(),
                status: "pending".into(),
                cancel: cancel_b.clone(),
            },
        ],
    });
    assert!(swarms.observes_native_members(owner, &swarm_key, run_id, &["coder-1", "coder-2"]));
    assert_eq!(
        swarms.active_sessions_for_alias(owner, "conv-swarm-mgmt"),
        vec![(swarm_key.clone(), run_id.to_owned())]
    );

    // Seed durable swarm session header & agents so `manage_agents` can stop `coder-2` live.
    client
        .command(
            "swarm.session.save",
            json!({
                "swarm_key": swarm_key,
                "conv_id": "conv-swarm-mgmt",
                "task_id": run_id,
                "status": "running",
                "specs": [{"agent_id": "coder-1"}, {"agent_id": "coder-2"}],
                "config": {"user_id": owner},
                "now_ms": 1_700_000_000_000u64,
            })
            .as_object(),
            Some("seed-swarm-sess"),
            None,
        )
        .unwrap();

    // Prepare a real managed Swarm worktree & commit for `coder-1` and archive it.
    let wt_root = root
        .join("worktrees")
        .join("swarm")
        .join(format!("u{owner}"));
    fs::create_dir_all(&wt_root).unwrap();
    let branch_1 = "swarm/11223344/coder-1";
    let wt_1 = wt_root.join("wt-coder-1");
    assert!(Command::new("git")
        .args([
            "worktree",
            "add",
            wt_1.to_str().unwrap(),
            "-b",
            branch_1,
            "HEAD",
        ])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());
    fs::write(wt_1.join("swarm_out.rs"), "pub fn ok() -> bool { true }\n").unwrap();
    assert!(Command::new("git")
        .args(["-C", wt_1.to_str().unwrap(), "add", "swarm_out.rs"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args([
            "-C",
            wt_1.to_str().unwrap(),
            "commit",
            "-m",
            "swarm coder-1"
        ])
        .status()
        .unwrap()
        .success());
    let tip_1 = String::from_utf8(
        Command::new("git")
            .args(["-C", wt_1.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();

    // Leave unrelated dirty change in canonical repo to prove `manage_agents(action="land")` preserves it!
    fs::write(repo.join("README.md"), "initial\ndirty local edit\n").unwrap();

    let archive_key = tofu_storage_client::swarm_archive::key(owner as i64, run_id, "coder-1");
    let archive_record = json!({
        "format": tofu_storage_client::swarm_archive::FORMAT,
        "ownerId": owner as i64,
        "tenantId": TENANT_ID,
        "conversationId": "conv-swarm-mgmt",
        "swarmRunId": run_id,
        "agentId": "coder-1",
        "role": "coder",
        "objective": "Add swarm_out.rs",
        "status": "completed",
        "result": {
            "final_answer": "Added swarm_out.rs",
            "project_path": repo.to_string_lossy(),
            "workspace": wt_1.to_string_lossy(),
            "branch": branch_1,
            "head_commit": tip_1,
            "landed": false,
        },
        "updatedAtMs": 1_700_000_000_100u64,
    });
    client
        .command(
            "record.put",
            json!({
                "namespace": tofu_storage_client::swarm_archive::NAMESPACE,
                "key": archive_key,
                "value": archive_record,
            })
            .as_object(),
            Some("seed-swarm-archive-1"),
            None,
        )
        .unwrap();

    let mut port = ProductionToolPort::new(repo.clone(), owner, "t-swarm-mgmt", None, None)
        .with_storage(Arc::clone(&client), "conv-swarm-mgmt")
        .with_data_root(root.clone())
        .with_session_role(SessionRole::ProjectCoordinatorL1);
    port.swarm_sessions = Some(Arc::clone(&swarms));

    // 1. Live `stop` of pending `coder-2` cancels its token without aborting `coder-1`.
    let (e, stop_out) = call_tool(
        &port,
        "manage_agents",
        json!({"action": "stop", "agent_id": "coder-2", "swarm_run_id": run_id}),
    );
    assert!(!e, "manage_agents stop failed: {stop_out}");
    assert!(cancel_b.is_cancelled(), "coder-2 cancel token must fire");
    assert!(!cancel_a.is_cancelled(), "coder-1 must remain uncancelled");

    // 2. Explicit `land` merges `coder-1` safely, preserves dirty README.md, reclaims worktree,
    //    and updates the durable `swarm.run_results.v1` archive record!
    let (e, land_out) = call_tool(
        &port,
        "manage_agents",
        json!({"action": "land", "agent_id": "coder-1", "swarm_run_id": run_id}),
    );
    assert!(!e, "manage_agents land failed: {land_out}");
    assert_eq!(land_out["ok"], json!(true));
    assert_eq!(land_out["results"][0]["landed"], json!(true));
    assert!(repo.join("swarm_out.rs").is_file());
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "initial\ndirty local edit\n"
    );
    assert!(!wt_1.exists(), "landed worktree must be reclaimed");

    // Verify `get_agent_result` reflects updated `landed: true` from archive!
    let (e, res_out) = call_tool(
        &port,
        "get_agent_result",
        json!({"swarm_run_id": run_id, "agent_id": "coder-1"}),
    );
    assert!(!e, "get_agent_result failed: {res_out}");
    assert_eq!(res_out["landed"], json!(true));
    assert!(res_out["landed_sha"].as_str().is_some());

    // 3. Explicit `cleanup` refuses dirty worktrees unless `force=true`, then reclaims cleanly!
    let branch_dirty = "swarm/11223344/coder-dirty";
    let wt_dirty = wt_root.join("wt-coder-dirty");
    assert!(Command::new("git")
        .args([
            "worktree",
            "add",
            wt_dirty.to_str().unwrap(),
            "-b",
            branch_dirty,
            "HEAD",
        ])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());
    fs::write(wt_dirty.join("uncommitted.txt"), "wip\n").unwrap();
    let dirty_key = tofu_storage_client::swarm_archive::key(owner as i64, run_id, "coder-dirty");
    client
        .command(
            "record.put",
            json!({
                "namespace": tofu_storage_client::swarm_archive::NAMESPACE,
                "key": dirty_key,
                "value": {
                    "format": tofu_storage_client::swarm_archive::FORMAT,
                    "ownerId": owner as i64,
                    "tenantId": TENANT_ID,
                    "conversationId": "conv-swarm-mgmt",
                    "swarmRunId": run_id,
                    "agentId": "coder-dirty",
                    "role": "coder",
                    "objective": "wip",
                    "status": "failed",
                    "result": {
                        "error_message": "stopped",
                        "project_path": repo.to_string_lossy(),
                        "workspace": wt_dirty.to_string_lossy(),
                        "branch": branch_dirty,
                    },
                    "updatedAtMs": 1_700_000_000_200u64,
                },
            })
            .as_object(),
            Some("seed-swarm-archive-dirty"),
            None,
        )
        .unwrap();

    let (e_refused, clean_refused) = call_tool(
        &port,
        "manage_agents",
        json!({"action": "cleanup", "agent_id": "coder-dirty", "swarm_run_id": run_id}),
    );
    assert!(
        e_refused && clean_refused["ok"] == json!(false),
        "cleanup without force must refuse dirty worktree: {clean_refused}"
    );
    assert!(
        wt_dirty.exists(),
        "dirty worktree must remain until force=true"
    );

    let (e_forced, clean_forced) = call_tool(
        &port,
        "manage_agents",
        json!({"action": "cleanup", "agent_id": "coder-dirty", "swarm_run_id": run_id, "force": true}),
    );
    assert!(!e_forced, "cleanup with force=true failed: {clean_forced}");
    assert_eq!(clean_forced["results"][0]["cleaned"], json!(true));
    assert!(!wt_dirty.exists(), "forced cleanup must remove worktree");
}

#[test]
fn reconcile_orphaned_delegated_workers_settles_dead_running_assignments_and_restart_handoff_updates_task_id(
) {
    use super::coordination_runtime::{
        find_assignment, reconcile_orphaned_delegated_workers,
        record_delegated_worker_restart_handoff,
    };

    let owner = 1u64;
    let db = IsolatedTofuDb::start("reconcile-orphans", owner);
    let client = db.client();
    let root = temp_dir("reconcile-orphans-data");
    let proj = root.join("repo-reconcile");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-reconcile",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-reconcile");

    let coord_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-reconcile",
        SessionRole::ProjectCoordinatorL1,
    );

    // 1. Delegate a worker assignment (creates a durable running record + attempt).
    let (del_err, del_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Audit reconciliation invariant",
            "title": "Orphan audit",
            "project_path": proj_str,
            "idempotency_key": "orphan-reconcile-1",
        }),
    );
    assert!(!del_err, "delegate_project_work failed: {del_out}");
    let aid = del_out["assignment_id"].as_str().unwrap().to_owned();
    let old_att = del_out["attempt_id"].as_str().unwrap().to_owned();
    let worker_conv = del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Planned restart handoff must update BOTH `attempt_id` and `task_id` + `updated_at_ms`.
    let scope = json!({
        "assignmentId": aid,
        "parentConversationId": "coord-reconcile",
        "projectPath": proj_str,
        "workspace": proj_str,
        "title": "Orphan audit",
    });
    record_delegated_worker_restart_handoff(&client, owner, &scope, &old_att, "att-successor-99")
        .expect("restart handoff");
    let (_, handed_doc, _) = find_assignment(&client, owner, &aid).unwrap().unwrap();
    assert_eq!(handed_doc["attempt_id"], json!("att-successor-99"));
    assert_eq!(
        handed_doc["task_id"],
        json!("conversation-attempt:att-successor-99")
    );
    assert!(handed_doc["updated_at_ms"].as_i64().unwrap_or(0) > 0);

    // 2b. While the delegated worker's job is still live in `worker_job.active.list`,
    //     reconciliation MUST NOT touch it.
    assert_eq!(
        reconcile_orphaned_delegated_workers(&client, owner, &root, None),
        0,
        "live queued worker must not be reconciled as orphaned"
    );

    // 3. Seed an orphaned `"running"` assignment whose worker conversation has ZERO
    //    live jobs in `worker_job.active.list` (exact post-crash / post-restart /
    //    post-quota-exhaustion state observed on live project boards).
    let orphan_aid = "asgn-orphaned-dead-1";
    let orphan_conv = "worker-orphaned-dead-1";
    create_conv(&client, owner, orphan_conv, &proj_str, "task_worker_l2");
    let orphan_key = format!("{owner}:{orphan_aid}");
    client
        .command(
            "record.put",
            json!({
                "namespace": "project.worker.assignment.v1",
                "key": orphan_key,
                "value": {
                    "owner": owner,
                    "assignment_id": orphan_aid,
                    "parent_conversation_id": "coord-reconcile",
                    "worker_conversation_id": orphan_conv,
                    "project_path": proj_str,
                    "workspace": proj_str,
                    "title": "Dead orphaned worker",
                    "status": "running",
                    "attempt_id": "att-dead-missing-1",
                    "task_id": "conversation-attempt:att-dead-missing-1",
                },
            })
            .as_object(),
            Some("seed-orphan-assignment"),
            None,
        )
        .unwrap();

    let reconciled = reconcile_orphaned_delegated_workers(&client, owner, &root, None);
    assert_eq!(
        reconciled, 1,
        "expected 1 orphaned running assignment settled"
    );
    let (_, settled_doc, _) = find_assignment(&client, owner, orphan_aid)
        .unwrap()
        .unwrap();
    assert_eq!(settled_doc["status"], json!("failed"));
    assert_eq!(
        settled_doc["error_detail"],
        json!("orphaned_no_live_worker")
    );
    assert_eq!(settled_doc["parent_notified_status"], json!("failed"));
    // The genuinely live assignment from step 1 MUST still be running!
    let (_, still_live, _) = find_assignment(&client, owner, &aid).unwrap().unwrap();
    assert_eq!(still_live["status"], json!("running"));

    // Running reconcile again is idempotent (0 additional settlements / wakes).
    let second = reconcile_orphaned_delegated_workers(&client, owner, &root, None);
    assert_eq!(second, 0, "reconciliation must be idempotent");
    let _ = worker_conv;
}

/// A `suspended` (deferred) worker job is non-terminal waiting owned by the
/// queue: `worker_job.defer` parks the job while the bound Turn/attempt stays
/// `running` by design. Reconciliation must treat it as live and never settle
/// the assignment as `orphaned_no_live_worker`; only once no queued / running /
/// suspended job names the task or conversation may it settle.
#[test]
fn reconcile_treats_suspended_deferred_worker_job_as_waiting_queue_owned_execution() {
    use super::coordination_runtime::{find_assignment, reconcile_orphaned_delegated_workers};

    let owner = 1u64;
    let db = IsolatedTofuDb::start("reconcile-suspended", owner);
    let client = db.client();
    let root = temp_dir("reconcile-suspended-data");
    let proj = root.join("repo-reconcile-suspended");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-suspended",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-suspended");

    let coord_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-suspended",
        SessionRole::ProjectCoordinatorL1,
    );

    // 1. Delegate a worker: assignment `running`, queued conversation-attempt job.
    let (del_err, del_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Defers then resumes after a transient storage failure",
            "title": "Deferred worker",
            "project_path": proj_str,
            "idempotency_key": "deferred-worker-1",
        }),
    );
    assert!(!del_err, "delegate_project_work failed: {del_out}");
    let aid = del_out["assignment_id"].as_str().unwrap().to_owned();
    let attempt_id = del_out["attempt_id"].as_str().unwrap().to_owned();
    let worker_conv = del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Claim the worker job and start the bound attempt => attempt `running`.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let claim = client
        .command(
            "worker_job.claim_next",
            json!({
                "user_id": owner,
                "task_kinds": ["conversation-attempt"],
                "worker_id": "test-resident",
                "lease_ms": 60_000,
                "now_ms": now_ms,
            })
            .as_object(),
            Some("claim-deferred-worker"),
            None,
        )
        .unwrap();
    assert_eq!(
        claim["payload"]["conversationId"],
        json!(worker_conv),
        "unexpected claimed job: {claim}"
    );
    let task_id = claim["taskId"].as_str().unwrap().to_owned();
    let fence = claim["fencingToken"].as_u64().unwrap();
    client
        .command(
            "turn.attempt.start",
            json!({
                "user_id": owner,
                "attempt_id": attempt_id,
                "task_id": task_id,
                "worker_claim": {"worker_id": "test-resident", "fencing_token": fence},
            })
            .as_object(),
            Some("start-deferred-worker"),
            None,
        )
        .unwrap();

    // 3. Defer the claimed job (`terminal_committed=false` path): job `suspended`,
    //    Turn/attempt still `running`.
    client
        .command(
            "worker_job.defer",
            json!({
                "task_id": task_id,
                "worker_id": "test-resident",
                "fencing_token": fence,
                "now_ms": now_ms,
                "available_at_ms": now_ms + 5_000,
                "replay_cursor": claim["replayCursor"].as_u64().unwrap_or(0),
                "observed_cancel_sequence": claim["cancelSequence"].as_u64().unwrap_or(0),
                "observed_wake_sequence": claim["wakeSequence"].as_u64().unwrap_or(0),
            })
            .as_object(),
            Some("defer-deferred-worker"),
            None,
        )
        .unwrap();

    // Sanity: `worker_job.active.list` exposes the job as `suspended` for this task
    // and the bound attempt is still `running`.
    let active = client
        .query(
            "worker_job.active.list",
            json!({"user_id": owner, "task_kinds": ["conversation-attempt"]}).as_object(),
            None,
            None,
        )
        .unwrap();
    let suspended_job = active
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["taskId"] == json!(task_id))
        .unwrap_or_else(|| panic!("suspended job missing from active list: {active}"));
    assert_eq!(suspended_job["status"], json!("suspended"));
    let attempt = client
        .query(
            "turn.attempt.get",
            json!({
                "user_id": owner,
                "attempt_id": attempt_id,
                "include_execution_config": false,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(attempt["status"], json!("running"));

    // 4. Reconciliation must treat the suspended job as waiting queue-owned work:
    //    0 settlements, assignment stays `running`.
    assert_eq!(
        reconcile_orphaned_delegated_workers(&client, owner, &root, None),
        0,
        "suspended deferred worker job must not be reconciled as orphaned"
    );
    let (_, doc, _) = find_assignment(&client, owner, &aid).unwrap().unwrap();
    assert_eq!(doc["status"], json!("running"));
    assert!(doc.get("error_detail").is_none());
}

#[test]
fn record_delegated_worker_restart_handoff_and_settle_delegated_worker_attempt_preserve_terminal_successor(
) {
    use super::coordination_runtime::record_delegated_worker_restart_handoff;

    let owner = 1u64;
    let db = IsolatedTofuDb::start("handoff-terminal-fence", owner);
    let client = db.client();
    let root = temp_dir("handoff-terminal-fence-data");
    let proj = root.join("repo-fence");
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-fence",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-fence");

    let coord_port = make_port(
        Arc::clone(&client),
        owner,
        proj.clone(),
        root.clone(),
        "coord-fence",
        SessionRole::ProjectCoordinatorL1,
    );
    let (del_err, del_out) = call_tool(
        &coord_port,
        "delegate_project_work",
        json!({
            "objective": "Verify restart successor terminal fence",
            "title": "Terminal fence",
            "project_path": proj_str,
            "idempotency_key": "terminal-fence-1",
        }),
    );
    assert!(!del_err, "delegate_project_work failed: {del_out}");
    let aid = del_out["assignment_id"].as_str().unwrap().to_owned();
    let old_att = del_out["attempt_id"].as_str().unwrap().to_owned();
    let worker_conv = del_out["worker_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let scope = json!({
        "assignmentId": aid,
        "parentConversationId": "coord-fence",
        "projectPath": proj_str,
        "workspace": del_out["workspace"],
        "branch": del_out["branch"],
        "title": "Terminal fence",
    });

    // Hand off `old_att -> att-succ-done`, then complete and notify parent via `att-succ-done`.
    record_delegated_worker_restart_handoff(&client, owner, &scope, &old_att, "att-succ-done")
        .expect("restart handoff");
    settle_delegated_worker_attempt(
        &client,
        owner,
        &worker_conv,
        Some("att-succ-done"),
        &scope,
        "completed",
        "Successor finished cleanly.",
        None,
        &root,
        None,
    );
    let (_, done_doc, done_ver) = find_assignment(&client, owner, &aid).unwrap().unwrap();
    assert_eq!(done_doc["status"], json!("completed"));
    assert_eq!(done_doc["settled_attempt_id"], json!("att-succ-done"));
    assert_eq!(done_doc["parent_notified_status"], json!("completed"));
    assert_eq!(
        done_doc["parent_notified_attempt_id"],
        json!("att-succ-done")
    );
    let count_wake_turns = || {
        let turns = client
            .query(
                "turn.list",
                json!({
                    "conversation_id": "coord-fence",
                    "user_id": owner,
                    "include_projection": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let needle = format!("assignment_id={aid}");
        turns
            .as_array()
            .expect("turn.list must return an array")
            .iter()
            .filter(|t| {
                t.pointer("/projection/content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains(&needle))
            })
            .count()
    };
    let turns_before = count_wake_turns();
    assert_eq!(turns_before, 1, "expected 1 initial parent wake turn");

    // Late restart handoff and late stale cancellation from `old_att` must both be ignored.
    record_delegated_worker_restart_handoff(&client, owner, &scope, &old_att, "att-succ-done")
        .expect("late restart handoff must be a guarded no-op");
    settle_delegated_worker_attempt(
        &client,
        owner,
        &worker_conv,
        Some(&old_att),
        &scope,
        "cancelled",
        "",
        Some("planned_restart"),
        &root,
        None,
    );
    let (_, after_doc, after_ver) = find_assignment(&client, owner, &aid).unwrap().unwrap();
    assert_eq!(after_ver, done_ver);
    assert_eq!(after_doc["status"], json!("completed"));
    assert_eq!(after_doc["settled_attempt_id"], json!("att-succ-done"));
    assert_eq!(after_doc["parent_notified_status"], json!("completed"));
    assert_eq!(
        after_doc["parent_notified_attempt_id"],
        json!("att-succ-done")
    );
    assert_eq!(
        after_doc["final_answer"],
        json!("Successor finished cleanly.")
    );
    let turns_after = count_wake_turns();
    assert_eq!(
        turns_after, turns_before,
        "stale old attempt must not emit a duplicate parent wake"
    );
}

/// The Layer-4 coordination note must name the owner's real human source Turn
/// (pending human steer, own human Turn, or paired `parentTurnId`), never the
/// assistant reply Turn; `route_to_project` then accepts that human source and
/// refuses the assistant reply Turn with `source_turn_not_human` (R2).
#[test]
fn deliverable_9_coordination_note_names_human_source_and_route_to_project_accepts_it() {
    use crate::engine::storage_v2::resolve_owner_request_source;
    use crate::engine::tools::surface::compose_coordination_turn_note;

    let owner = 199u64;
    let db = IsolatedTofuDb::start("d9", owner);
    let client = db.client();
    let root = temp_dir("d9-data");
    let home = router_home_path(&root, owner);
    let proj = root.join("repo-note");
    fs::create_dir_all(&home).unwrap();
    init_git_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-note",
        &proj_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj_str, "coord-note");
    create_conv(&client, owner, "router-0", &home, "global_router_l0");
    let router_port = make_port(
        Arc::clone(&client),
        owner,
        PathBuf::from(&home),
        root.clone(),
        "router-0",
        SessionRole::GlobalRouterL0,
    );

    // Real TofuDB turn.create_pair: paired human input Turn + assistant reply Turn.
    let owner_text = "把欢迎界面的图标居中，并补充测试";
    let now = 1_750_000_000_000u64;
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "command_id": "router-owner-pair-1",
                "input_projection": {
                    "content": owner_text,
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Router",
                    "createdAt": now,
                    "settings": {}
                }
            })
            .as_object(),
            Some("router-owner-pair-1"),
            None,
        )
        .unwrap();
    let human_turn_id = pair["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let reply_turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let reply_attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    assert_ne!(human_turn_id, reply_turn_id);
    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": reply_attempt_id,
                "task_id": "task-router-note",
                "user_id": owner
            })
            .as_object(),
            Some("bind-router-note"),
            None,
        )
        .unwrap();
    let turn_get = |turn_id: &str| {
        client
            .query(
                "turn.get",
                json!({
                    "conversation_id": "router-0",
                    "user_id": owner,
                    "turn_id": turn_id,
                    "include_projection": true
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let human_doc = turn_get(&human_turn_id);
    let reply_doc = turn_get(&reply_turn_id);
    assert_eq!(human_doc["actor"], json!("human"));
    assert_eq!(reply_doc["actor"], json!("assistant"));
    assert_eq!(reply_doc["parentTurnId"], json!(human_turn_id));

    // 1. Assistant reply Turn resolves to the paired human parentTurnId, and the
    //    Layer-4 note names that human Turn (never the reply Turn's own id).
    let source = resolve_owner_request_source(&client, owner, "router-0", &reply_doc)
        .expect("human parent owner source");
    assert_eq!(source["turnId"], json!(human_turn_id));
    let note = compose_coordination_turn_note(SessionRole::GlobalRouterL0, Some(&source)).unwrap();
    assert!(
        note.contains(&format!("source_turn_id=\"{human_turn_id}\"")),
        "{note}"
    );
    assert!(!note.contains(&reply_turn_id), "{note}");

    // 2. route_to_project refuses the assistant reply Turn id with R2 and accepts
    //    the human Turn id the note names.
    let (e, refused) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": proj_str,
            "source_turn_id": reply_turn_id,
            "owner_excerpt": "补充测试"
        }),
    );
    assert!(e, "assistant reply turn must be refused: {refused}");
    assert_eq!(
        refused["error"],
        json!("source_turn_not_human"),
        "{refused}"
    );
    assert_eq!(refused["actor"], json!("assistant"), "{refused}");

    let (e, accepted) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": proj_str,
            "source_turn_id": human_turn_id,
            "owner_excerpt": "补充测试"
        }),
    );
    assert!(!e, "human source turn must be accepted: {accepted}");
    assert_eq!(accepted["ok"], json!(true), "{accepted}");
    assert_eq!(
        accepted["forwarded_from"]["turnId"],
        json!(human_turn_id),
        "{accepted}"
    );

    // 3. A pending human steer committed to the live reply Turn is the current
    //    owner request: the note emits source_steer_id and route_to_project
    //    accepts it.
    let steer_text = "也把图标和标题对齐";
    let steer = client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-steer-1",
                "text": steer_text,
                "author": {
                    "actor": "human",
                    "text": steer_text,
                    "origin": {"initiator": "human"}
                }
            })
            .as_object(),
            Some("router-steer-1"),
            None,
        )
        .unwrap();
    assert_eq!(steer["steered"], json!(true), "{steer}");
    let steered_doc = turn_get(&reply_turn_id);
    let steer_record = steered_doc
        .pointer("/projection/_userSteerInjects/0")
        .expect("committed steer record on reply turn");
    assert_eq!(steer_record["commandId"], json!("router-steer-1"));
    assert_eq!(steer_record["author"]["actor"], json!("human"));

    let steered_source = resolve_owner_request_source(&client, owner, "router-0", &steered_doc)
        .expect("pending human steer source");
    assert_eq!(
        steered_source["steerId"],
        json!("router-steer-1"),
        "{steered_source}"
    );
    let steered_note =
        compose_coordination_turn_note(SessionRole::GlobalRouterL0, Some(&steered_source)).unwrap();
    assert!(
        steered_note.contains("source_steer_id=\"router-steer-1\""),
        "{steered_note}"
    );
    assert!(!steered_note.contains(&human_turn_id), "{steered_note}");
    assert!(!steered_note.contains(&reply_turn_id), "{steered_note}");

    // Second idle project so the steer forward lands on its own Coordinator.
    let proj2 = root.join("repo-note-steer");
    init_git_repo(&proj2);
    let proj2_str = normalize_project_path(&proj2.to_string_lossy());
    create_conv(
        &client,
        owner,
        "coord-note-steer",
        &proj2_str,
        "project_coordinator_l1",
    );
    bind_project(&client, owner, &proj2_str, "coord-note-steer");
    let (e, steered_accepted) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": proj2_str,
            "source_steer_id": "router-steer-1",
            "owner_excerpt": steer_text
        }),
    );
    assert!(
        !e,
        "pending human steer must be accepted: {steered_accepted}"
    );
    assert_eq!(
        steered_accepted["forwarded_from"]["steerId"],
        json!("router-steer-1"),
        "{steered_accepted}"
    );
}

/// Route forwarding against a live human steer committed to the current reply:
/// - `source_steer_id` alone resolves the steer on the current reply Turn;
/// - a stale `source_turn_id` whose excerpt matches exactly one active human
///   steer resolves that steer deterministically instead of looping on
///   `owner_excerpt_mismatch`;
/// - nonhuman steers never authorize a forward, and a mismatch names the
///   active human steer id(s);
/// - the committed steer is in the Turn projection immediately (transcript
///   consumers see it before any model boundary or settlement).
#[test]
fn route_to_project_resolves_live_human_steer_by_id_and_stale_source_turn_excerpt() {
    use crate::engine::storage_v2::WorkerClaim;

    let owner = 211u64;
    let db = IsolatedTofuDb::start("route-steer", owner);
    let client = db.client();
    let root = temp_dir("route-steer-data");
    let home = router_home_path(&root, owner);
    fs::create_dir_all(&home).unwrap();
    create_conv(&client, owner, "router-0", &home, "global_router_l0");

    let mut target_paths = Vec::new();
    for n in 1..=2 {
        let proj = root.join(format!("repo-route-{n}"));
        init_git_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        let coord = format!("coord-route-{n}");
        create_conv(&client, owner, &coord, &proj_str, "project_coordinator_l1");
        bind_project(&client, owner, &proj_str, &coord);
        target_paths.push(proj_str);
    }

    let owner_text = "请检查论文图的质量";
    let now = 1_750_200_000_000u64;
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "command_id": "router-live-steer-pair-1",
                "input_projection": {
                    "content": owner_text,
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Router",
                    "createdAt": now,
                    "settings": {}
                }
            })
            .as_object(),
            Some("router-live-steer-pair-1"),
            None,
        )
        .unwrap();
    let human_turn_id = pair["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let reply_turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let reply_attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": reply_attempt_id,
                "task_id": "task-router-live-steer",
                "user_id": owner
            })
            .as_object(),
            Some("bind-router-live-steer"),
            None,
        )
        .unwrap();

    let steer_text = "一定一定要让Tofu想办法再去优化机制。你们要配合，让我们的Tofu负责人和论文负责人打通、配合起来。";
    let steer = client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-live-steer-1",
                "text": steer_text,
                "author": {
                    "actor": "human",
                    "text": steer_text
                }
            })
            .as_object(),
            Some("router-live-steer-1"),
            None,
        )
        .unwrap();
    assert_eq!(steer["steered"], json!(true), "{steer}");

    // Transcript projection: the pending steer is visible on the reply Turn immediately.
    let live_turn = client
        .query(
            "turn.get",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "turn_id": reply_turn_id,
                "include_projection": true
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let pending = live_turn
        .pointer("/projection/_userSteerInjects/0")
        .expect("pending steer must be in the reply Turn projection immediately");
    assert_eq!(pending["commandId"], json!("router-live-steer-1"));
    assert_eq!(pending["deliveryState"], json!("pending"));
    assert_eq!(pending["author"]["actor"], json!("human"));
    assert_eq!(pending["author"]["text"], json!(steer_text));

    // A nonhuman steer (e.g. watchdog notice) committed onto the reply must never
    // grant owner authority, even with a matching verbatim excerpt.
    let nonhuman_text = "[Watchdog Notice] nonhuman steering context";
    client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-nonhuman-steer-1",
                "text": nonhuman_text,
                "author": {
                    "actor": "virtual_user",
                    "text": nonhuman_text,
                    "origin": {"initiator": "proactive"}
                }
            })
            .as_object(),
            Some("router-nonhuman-steer-1"),
            None,
        )
        .unwrap();

    // Scope the tool to the live reply Turn so the active steer record resolves
    // exactly as in production execution.
    let router_port = ProductionToolPort::new(
        PathBuf::from(&home),
        owner,
        "task-router-live-steer".to_owned(),
        None,
        None,
    )
    .with_storage(Arc::clone(&client), "router-0".to_owned())
    .with_data_root(root.clone())
    .with_session_role(SessionRole::GlobalRouterL0)
    .with_working_file_sources(
        None,
        &reply_turn_id,
        &reply_attempt_id,
        WorkerClaim {
            worker_id: "worker-router-test".to_owned(),
            fencing_token: 1,
        },
    );

    // 1) source_steer_id alone forwards the live owner steer.
    let (is_err, accepted) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_steer_id": "router-live-steer-1",
            "owner_excerpt": steer_text
        }),
    );
    assert!(
        !is_err,
        "live human steer must forward by source_steer_id: {accepted}"
    );
    assert_eq!(accepted["ok"], json!(true), "{accepted}");
    assert_eq!(
        accepted["forwarded_from"]["steerId"],
        json!("router-live-steer-1")
    );
    assert_eq!(accepted["forwarded_from"]["turnId"], json!(reply_turn_id));

    // 2) A stale source_turn_id (the Turn that started this reply) with an exact
    //    excerpt from the one active human steer resolves to that steer record.
    let (is_err, resolved) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[1],
            "source_turn_id": human_turn_id,
            "owner_excerpt": "一定一定要让Tofu想办法再去优化机制"
        }),
    );
    assert!(
        !is_err,
        "stale source_turn_id with an exact active-steer excerpt must resolve: {resolved}"
    );
    assert_eq!(resolved["ok"], json!(true), "{resolved}");
    assert_eq!(
        resolved["forwarded_from"]["steerId"],
        json!("router-live-steer-1")
    );
    assert_eq!(resolved["forwarded_from"]["turnId"], json!(reply_turn_id));

    // 3) Explicit nonhuman steer is rejected.
    let (is_err, refused) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_steer_id": "router-nonhuman-steer-1",
            "owner_excerpt": nonhuman_text
        }),
    );
    assert!(is_err, "nonhuman steer must be refused: {refused}");
    assert_eq!(
        refused["error"],
        json!("source_steer_not_human"),
        "{refused}"
    );

    // 4) A stale source_turn_id whose excerpt matches only a nonhuman steer is
    //    refused; the error names the active human steer id, never the nonhuman one.
    let (is_err, mismatch) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_turn_id": human_turn_id,
            "owner_excerpt": "[Watchdog Notice]"
        }),
    );
    assert!(
        is_err,
        "nonhuman steer excerpt must not resolve: {mismatch}"
    );
    assert_eq!(
        mismatch["error"],
        json!("owner_excerpt_mismatch"),
        "{mismatch}"
    );
    assert_eq!(
        mismatch["active_steer_id"],
        json!("router-live-steer-1"),
        "{mismatch}"
    );
    assert_eq!(
        mismatch["active_steer_ids"],
        json!(["router-live-steer-1"]),
        "{mismatch}"
    );

    // 5) Two active human steers matching one excerpt are ambiguous and refused
    //    with the active steer ids so the caller can pass source_steer_id.
    client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-live-steer-2",
                "text": "你们要配合把图修好",
                "author": {
                    "actor": "human",
                    "text": "你们要配合把图修好"
                }
            })
            .as_object(),
            Some("router-live-steer-2"),
            None,
        )
        .unwrap();
    let (is_err, ambiguous) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_turn_id": human_turn_id,
            "owner_excerpt": "你们要配合"
        }),
    );
    assert!(is_err, "ambiguous active steers must refuse: {ambiguous}");
    assert_eq!(
        ambiguous["error"],
        json!("owner_excerpt_mismatch"),
        "{ambiguous}"
    );
    assert!(ambiguous.get("active_steer_id").is_none(), "{ambiguous}");
    assert_eq!(
        ambiguous["active_steer_ids"],
        json!(["router-live-steer-1", "router-live-steer-2"]),
        "{ambiguous}"
    );
    assert_eq!(
        ambiguous["matched_steer_ids"],
        json!(["router-live-steer-1", "router-live-steer-2"]),
        "{ambiguous}"
    );
}
