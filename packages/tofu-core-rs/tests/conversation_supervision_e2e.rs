//! End-to-end behavioral tests for first-class multi-conversation supervision
//! against a REAL isolated `tofu-db` storage authority, real `PendingHumanGateRegistry`,
//! real `ProductionToolPort`, and real `session::run_with_runtime`.
//!
//! Covers:
//! 1. Headline flow: ordinary conv A (`SessionRole::Unspecified`) launches conv B ->
//!    A subscribes with `conversation_watch` -> B runs a real Turn and blocks on `ask_human` ->
//!    event-driven watch wakes A with zero polling -> A calls `conversations_snapshot` and sees
//!    B's verbatim question, options, and stable `state_sig` -> A calls `conversation_tail` ->
//!    A calls `conversation_intervene(action="answer")` with zero human popup -> B immediately
//!    unblocks, receives the answer, completes cleanly, and wakes A's watch with `completed`!
//! 2. `request_user_decision` answering, stalled orphan `resume`, `follow_up`, `steer`, `stop`,
//!    and `idempotency_key` replay protection + persistent audit verification.
//! 3. Wire-schema leanness for `SessionRole::Unspecified`, `TaskWorkerL2` isolation,
//!    self-control refusal (`self_control_forbidden`), direct & transitive cycle refusal
//!    (`supervision_cycle_forbidden`), and strict cross-owner isolation.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, PipeWriter};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_contracts::conversation_supervision::{
    extract_decision_pending_question, watch_record_key, WatchEvent, AUDIT_NAMESPACE,
    ERR_SELF_CONTROL_FORBIDDEN, ERR_SUPERVISION_CYCLE_FORBIDDEN, SUPERVISION_TOOL_NAMES,
    WATCH_NAMESPACE,
};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{EventSink, ProviderPort, ProviderRequest, StreamItem, ToolPort};
use tofu_core_rs::engine::redaction::SettlementRedactor;
use tofu_core_rs::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use tofu_core_rs::engine::serve::{LiveProjection, StorageQueueSteerRequeue};
use tofu_core_rs::engine::session::{
    run_with_runtime, Ports, RuntimeOptions, SessionConfig, AUTO_TURN_RETRY_MAX,
};
use tofu_core_rs::engine::settlement::TerminalKind;
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, CheckpointArchive, StorageIdentity, StorageV2DurableStore, WorkerClaim,
};
use tofu_core_rs::engine::tools::conversation_supervision::{
    coalesce_pending_watch_wakes, dispatch_conversation_watch_transition,
    queued_watch_wake_suppressed,
};
use tofu_core_rs::engine::tools::surface::{advertise_role_tools, ToolSurfaceOptions};
use tofu_core_rs::engine::tools::{ProductionToolPort, SessionRole};
use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role, ToolCall, ToolRun};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const TENANT_ID: u64 = 1;
const AUTH_SECRET: &[u8] = b"conv-supervision-e2e-secret-0123456789ab";

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tofu-conv-sup-e2e-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct IsolatedTofuDb {
    root: PathBuf,
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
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
            root,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn client_for(&self, owner_id: u64) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                owner_id,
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
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct NoopRedactor;
impl SettlementRedactor for NoopRedactor {
    fn redact_value(&self, _owner_user_id: u64, value: &Value) -> Value {
        value.clone()
    }
}

#[derive(Default)]
struct CollectSink(Mutex<Vec<Value>>);
impl EventSink for CollectSink {
    fn publish(&self, event: &Value) {
        self.0.lock().unwrap().push(event.clone());
    }
}

struct AskHumanScriptedProvider {
    round: AtomicUsize,
    observed_answer: Arc<Mutex<Option<String>>>,
}

impl ProviderPort for AskHumanScriptedProvider {
    fn stream(
        &self,
        req: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        let r = self.round.fetch_add(1, Ordering::SeqCst);
        if r == 0 {
            let call = ToolCall {
                id: "call_ask_1".into(),
                name: "ask_human".into(),
                arguments: json!({
                    "question": "Which storage engine should B benchmark?",
                    "response_type": "choice",
                    "options": [
                        {"id": "1", "label": "TofuDB"},
                        {"id": "2", "label": "SQLite"}
                    ]
                })
                .to_string(),
            };
            on_item(StreamItem::ToolCall(call.clone()));
            ProviderOutcome::Completed {
                text: String::new(),
                tool_calls: vec![call],
                finish_reason: "tool_calls".into(),
                usage: json!({}),
                reasoning_blocks: Vec::new(),
            }
        } else {
            let tool_msg = req
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .map(|m| m.content.clone())
                .unwrap_or_default();
            *self.observed_answer.lock().unwrap() = Some(tool_msg.clone());
            let text = format!("Completed benchmark with decision: {tool_msg}");
            on_item(StreamItem::Text(text.clone()));
            ProviderOutcome::Completed {
                text,
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({}),
                reasoning_blocks: Vec::new(),
            }
        }
    }
}

fn call_tool_json(
    port: &ProductionToolPort,
    call_id: &str,
    name: &str,
    args: Value,
) -> (bool, Value) {
    let cancel = CancelToken::new();
    match port.run(
        &ToolCall {
            id: call_id.into(),
            name: name.into(),
            arguments: args.to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            let parsed = serde_json::from_str(&output).unwrap_or_else(|_| json!({"raw": output}));
            (!is_error, parsed)
        }
        ToolRun::RefusedBeforeEntry { reason } => (
            false,
            json!({"refused_before_entry": true, "reason": reason}),
        ),
        ToolRun::Cancelled { .. } => (false, json!({"cancelled": true})),
        ToolRun::LostAfterEntry { detail } => (false, json!({"lost": detail})),
        ToolRun::Raised { detail, .. } => (false, json!({"raised": detail})),
    }
}

fn conv_turns(client: &StorageV2Client, owner: u64, conv_id: &str) -> Vec<Value> {
    client
        .query(
            "turn.list",
            json!({"conversation_id": conv_id, "user_id": owner, "include_projection": true})
                .as_object(),
            None,
            None,
        )
        .unwrap()
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn has_watch_wake(turns: &[Value], event: &str) -> bool {
    let needle = format!("[Conversation Watch Event: {event}]");
    turns.iter().any(|t| {
        t.pointer("/projection/content")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains(&needle))
    })
}

fn watch_value(client: &StorageV2Client, owner: u64, watch_id: &str) -> Value {
    client
        .query(
            "record.get",
            json!({
                "namespace": WATCH_NAMESPACE,
                "key": watch_record_key(owner, watch_id),
                "user_id": owner,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()["value"]
        .clone()
}

fn create_conv(client: &StorageV2Client, owner: u64, conv_id: &str, title: &str) {
    let ts = now_ms();
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv_id,
                "user_id": owner,
                "title": title,
                "created_at": ts,
                "updated_at": ts,
                "settings": {"model": "test-model"},
            })
            .as_object(),
            Some(&format!("create-{conv_id}")),
            None,
        )
        .unwrap();
}

#[test]
fn headline_e2e_a_launches_b_ask_human_event_wakes_a_snapshot_and_zero_friction_answer_completes_b()
{
    let db = IsolatedTofuDb::start("headline", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let registry = ActiveTurnRegistry::new();
    let gates = PendingHumanGateRegistry::new();

    create_conv(&client, 1, "conv-a", "Supervisor Chat A");

    let port_a =
        ProductionToolPort::new(ws.clone(), 1, "task-a", Some(Arc::clone(&registry)), None)
            .with_storage(Arc::clone(&client), "conv-a")
            .with_data_root(db.root.clone())
            .with_human_gates(Arc::clone(&gates))
            .with_session_role(SessionRole::Unspecified);

    // 1. Ordinary conversation A launches B with initial_message.
    let (ok, created) = call_tool_json(
        &port_a,
        "c-create-b",
        "conversation_create",
        json!({
            "title": "Worker Chat B",
            "project_path": ws.to_string_lossy(),
            "model": "test-model",
            "initial_message": "Run the storage benchmark.",
            "idempotency_key": "launch-b-1"
        }),
    );
    assert!(ok, "conversation_create failed: {created}");
    let conv_b = created["conv_id"].as_str().unwrap().to_owned();
    let turn_b = created["turn_id"].as_str().unwrap().to_owned();
    let attempt_b = created["attempt_id"].as_str().unwrap().to_owned();
    assert_eq!(created["dispatched"], true);
    assert_eq!(created["idempotent_replay"], false);

    // Idempotent retry returns the exact same conv_id without spawning a duplicate.
    let (ok_dup, created_dup) = call_tool_json(
        &port_a,
        "c-create-b-dup",
        "conversation_create",
        json!({
            "title": "Worker Chat B",
            "initial_message": "Run the storage benchmark.",
            "idempotency_key": "launch-b-1"
        }),
    );
    assert!(ok_dup);
    assert_eq!(created_dup["conv_id"], conv_b);
    assert_eq!(created_dup["idempotent_replay"], true);

    // 2. A subscribes to B via event-driven conversation_watch (zero polling).
    let (ok_w, watch_res) = call_tool_json(
        &port_a,
        "c-watch-b",
        "conversation_watch",
        json!({
            "action": "subscribe",
            "conv_ids": [&conv_b],
            "events": ["waiting_for_user", "failed", "completed"],
            "once": false
        }),
    );
    assert!(ok_w, "conversation_watch failed: {watch_res}");
    assert!(watch_res["watch_id"].as_str().unwrap().starts_with("cw-"));

    // 3. Start B's real Turn in a background thread: Round 1 calls `ask_human` and blocks!
    let client_b = Arc::clone(&client);
    let gates_b = Arc::clone(&gates);
    let reg_b = Arc::clone(&registry);
    let ws_b = ws.clone();
    let root_b = db.root.clone();
    let conv_b_run = conv_b.clone();
    let turn_b_run = turn_b.clone();
    let attempt_b_run = attempt_b.clone();
    let observed_answer = Arc::new(Mutex::new(None));
    let observed_answer_clone = Arc::clone(&observed_answer);

    let b_handle = thread::spawn(move || {
        let task_id = format!("conversation-attempt:{attempt_b_run}");
        let job = claim_next_worker_job(
            &client_b,
            "test-supervision-worker",
            &["conversation-attempt"],
            now_ms(),
            60_000,
            "claim-b-headline",
        )
        .unwrap();
        assert_eq!(
            job["taskId"].as_str(),
            Some(task_id.as_str()),
            "expected claimed job for B's attempt, got: {job}"
        );
        let claim = WorkerClaim::from_job_document(&job, "test-supervision-worker").unwrap();
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: conv_b_run.clone(),
            turn_id: turn_b_run.clone(),
            attempt_id: attempt_b_run.clone(),
            task_id: task_id.clone(),
        };
        let projection = Arc::new(LiveProjection::new(
            0,
            1,
            String::new(),
            String::new(),
            Vec::new(),
        ));
        let store = StorageV2DurableStore::new(
            Arc::clone(&client_b),
            identity.clone(),
            CheckpointArchive {
                archive_id: format!("ckpt-{attempt_b_run}"),
                created_at_ms: now_ms(),
            },
            projection,
            Arc::new(StorageQueueSteerRequeue::new(
                Arc::clone(&client_b),
                json!({}),
            )),
        )
        .unwrap()
        .with_publication_fence(claim.to_json(), None);
        let tools_b = ProductionToolPort::new(ws_b, 1, &task_id, Some(reg_b), None)
            .with_storage(Arc::clone(&client_b), &conv_b_run)
            .with_data_root(root_b.clone())
            .with_conversation_human_gates(gates_b, &turn_b_run)
            .with_session_role(SessionRole::Unspecified);

        let provider = AskHumanScriptedProvider {
            round: AtomicUsize::new(0),
            observed_answer: observed_answer_clone,
        };
        let sink = CollectSink::default();
        let cancel = CancelToken::new();
        let outcome = run_with_runtime(
            &SessionConfig {
                task_id,
                attempt_id: attempt_b_run.clone(),
                turn_id: turn_b_run.clone(),
                owner_user_id: 1,
                primary_model: "test-model".into(),
                fallback_model: None,
                resumed_accepted_model: None,
                auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
            },
            vec![Message::text(Role::User, "Run the storage benchmark.")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools_b,
                store: &store,
                sink: &sink,
                redactor: &NoopRedactor,
                pause: &|_| {},
            },
            &RuntimeOptions::default(),
            &cancel,
        );
        // Simulate engine terminal settlement watch dispatch (identical to execute_job.rs).
        let _ = dispatch_conversation_watch_transition(
            &client_b,
            1,
            &conv_b_run,
            WatchEvent::Completed,
            Some(&turn_b_run),
            Some(&attempt_b_run),
            json!({"summary": outcome.content}),
            Some(&root_b),
        );
        outcome
    });

    // 4. Wait until A receives the event-driven watch wakeup turn!
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut wake_found = false;
    while Instant::now() < deadline {
        let turns_a = client
            .query(
                "turn.list",
                json!({"conversation_id": "conv-a", "user_id": 1, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .unwrap();
        if let Some(arr) = turns_a.as_array() {
            if arr.iter().any(|t| {
                t.pointer("/projection/content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| {
                        s.contains("[Conversation Watch Event: waiting_for_user]")
                            && s.contains(&conv_b)
                    })
            }) {
                wake_found = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    if !wake_found {
        let turns_a = client
            .query(
                "turn.list",
                json!({"conversation_id": "conv-a", "user_id": 1, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .unwrap_or(Value::Null);
        let turns_b = client
            .query(
                "turn.list",
                json!({"conversation_id": &conv_b, "user_id": 1, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .unwrap_or(Value::Null);
        panic!(
            "Supervisor conversation A was not woken by event-driven watch when B entered waiting_for_user\nturns_a={turns_a}\nturns_b={turns_b}"
        );
    }

    // 5. A calls conversations_snapshot: sees B waiting_for_user with verbatim question, options, and stable state_sig.
    let (ok_s1, snap1) = call_tool_json(
        &port_a,
        "c-snap-1",
        "conversations_snapshot",
        json!({"conv_ids": [&conv_b]}),
    );
    assert!(ok_s1, "snapshot failed: {snap1}");
    assert_eq!(snap1["counts"]["waiting_for_user"], 1);
    let b_row = &snap1["conversations"][0];
    assert_eq!(b_row["conv_id"], conv_b);
    assert_eq!(b_row["run_state"], "waiting_for_user");
    let pending_qs = b_row["pending_questions"].as_array().unwrap();
    assert_eq!(pending_qs.len(), 1);
    assert_eq!(
        pending_qs[0]["question"],
        "Which storage engine should B benchmark?"
    );
    assert_eq!(pending_qs[0]["options"].as_array().unwrap().len(), 2);
    let guidance_id = pending_qs[0]["guidance_id"].as_str().unwrap().to_owned();
    let state_sig_1 = b_row["state_sig"].as_str().unwrap().to_owned();

    // Stable state_sig on repeated snapshot while unchanged.
    let (ok_s2, snap2) = call_tool_json(
        &port_a,
        "c-snap-2",
        "conversations_snapshot",
        json!({"conv_ids": [&conv_b]}),
    );
    assert!(ok_s2);
    assert_eq!(snap2["conversations"][0]["state_sig"], state_sig_1);

    // 6. A calls conversation_tail to verify low-token projection & blocking_point.
    let (ok_t, tail) = call_tool_json(
        &port_a,
        "c-tail-b",
        "conversation_tail",
        json!({"conversation_id": &conv_b, "turns": 4}),
    );
    assert!(ok_t, "tail failed: {tail}");
    assert_eq!(tail["run_state"], "waiting_for_user");
    assert_eq!(tail["blocking_point"]["kind"], "waiting_for_user");
    assert_eq!(tail["blocking_point"]["guidance_id"], guidance_id);

    // 7. A calls conversation_intervene(action="answer") — zero human popup, audited, idempotent!
    let (ok_ans, ans_res) = call_tool_json(
        &port_a,
        "c-ans-b",
        "conversation_intervene",
        json!({
            "conversation_id": &conv_b,
            "action": "answer",
            "message": "1 (TofuDB)",
            "reason": "TofuDB is the default personal engine",
            "idempotency_key": "ans-b-001"
        }),
    );
    assert!(ok_ans, "intervene answer failed: {ans_res}");
    assert_eq!(ans_res["delivery"], "live_gate");
    assert_eq!(ans_res["guidance_id"], guidance_id);
    assert_eq!(ans_res["resumed"], true);
    assert!(ans_res["audit_id"].as_str().unwrap().starts_with("aud-"));

    // Idempotency retry returns clean replay without error.
    let (ok_ans_dup, ans_dup) = call_tool_json(
        &port_a,
        "c-ans-b-dup",
        "conversation_intervene",
        json!({
            "conversation_id": &conv_b,
            "action": "answer",
            "message": "1 (TofuDB)",
            "idempotency_key": "ans-b-001"
        }),
    );
    assert!(ok_ans_dup, "idempotent replay failed: {ans_dup}");
    assert_eq!(ans_dup["idempotent_replay"], true);

    // 8. B seamlessly receives the answer and finishes!
    let outcome_b = b_handle.join().expect("B turn thread joined cleanly");
    assert_eq!(outcome_b.kind, TerminalKind::Done);
    let saw = observed_answer.lock().unwrap().clone().unwrap_or_default();
    assert!(
        saw.contains("1 (TofuDB)"),
        "B did not receive A's answer: {saw}"
    );
    assert!(
        outcome_b.content.contains("1 (TofuDB)"),
        "B final output missing answer: {}",
        outcome_b.content
    );

    // 9. Verify persistent audit trail contains caller conv_id and reason.
    let audits = client
        .query(
            "record.list",
            json!({"namespace": AUDIT_NAMESPACE, "user_id": 1, "prefix": "1:", "limit": 100})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    let audit_rows = audits
        .as_array()
        .or_else(|| audits.get("records").and_then(Value::as_array))
        .unwrap();
    assert!(
        audit_rows.iter().any(|r| {
            r["value"]["actor_conv_id"] == "conv-a"
                && r["value"]["target_conv_id"] == conv_b
                && r["value"]["action"] == "answer"
                && r["value"]["reason"] == "TofuDB is the default personal engine"
        }),
        "persistent audit record missing expected answer entry: {audit_rows:?}"
    );

    // 10. Verify completion watch event also delivered to A.
    let queue_a = client
        .query(
            "queue.list",
            json!({"conv_id": "conv-a", "user_id": 1}).as_object(),
            None,
            None,
        )
        .unwrap();
    let turns_a = client
        .query(
            "turn.list",
            json!({"conversation_id": "conv-a", "user_id": 1, "include_projection": true})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    let has_completed_event = queue_a.to_string().contains("completed")
        || turns_a
            .to_string()
            .contains("[Conversation Watch Event: completed]");
    assert!(
        has_completed_event,
        "A did not receive completed watch wake: turns={turns_a} queue={queue_a}"
    );
}

#[test]
fn role_isolation_self_control_cycle_protection_and_cross_owner_denial() {
    // 1. Verify SessionRole::Unspecified receives the 5 lean supervision primitives
    //    WITHOUT heavy coordinator/DAG/channel bloat, and TaskWorkerL2 receives NONE.
    let cfg = Map::new();
    let mut ordinary_specs = Vec::new();
    advertise_role_tools(
        &mut ordinary_specs,
        &ToolSurfaceOptions {
            role: SessionRole::Unspecified,
            config: &cfg,
            ledger_active: false,
            can_write_worker: false,
            has_git_workspace: false,
            conversation_input_allowed: true,
            has_project_workspace: false,
            mcp_tools: &[],
        },
    );
    let ordinary_names: Vec<&str> = ordinary_specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();
    for tool in SUPERVISION_TOOL_NAMES {
        assert!(
            ordinary_names.contains(&tool),
            "SessionRole::Unspecified missing {tool}: {ordinary_names:?}"
        );
    }
    for heavy in [
        "delegate_project_work",
        "admit_dag",
        "channel_send",
        "router_project",
        "watchdog_snapshot",
    ] {
        assert!(
            !ordinary_names.contains(&heavy),
            "SessionRole::Unspecified should NOT be polluted with heavy coordinator tool {heavy}"
        );
    }

    let mut worker_specs = Vec::new();
    advertise_role_tools(
        &mut worker_specs,
        &ToolSurfaceOptions {
            role: SessionRole::TaskWorkerL2,
            config: &cfg,
            ledger_active: false,
            can_write_worker: true,
            has_git_workspace: true,
            conversation_input_allowed: false,
            has_project_workspace: true,
            mcp_tools: &[],
        },
    );
    let worker_names: Vec<&str> = worker_specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();
    for tool in SUPERVISION_TOOL_NAMES {
        assert!(
            !worker_names.contains(&tool),
            "TaskWorkerL2 must NOT be advertised {tool}"
        );
    }

    // 2. Runtime kernel enforcement against real TofuDB.
    let db = IsolatedTofuDb::start("guards", 1);
    let client1 = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();

    create_conv(&client1, 1, "conv-a", "Conv A");
    create_conv(&client1, 1, "conv-b", "Conv B");
    create_conv(&client1, 1, "conv-c", "Conv C");

    // TaskWorkerL2 refused before entry even if it names the tool explicitly.
    let port_l2 = ProductionToolPort::new(ws.clone(), 1, "task-l2", None, None)
        .with_storage(Arc::clone(&client1), "conv-b")
        .with_session_role(SessionRole::TaskWorkerL2);
    for tool in SUPERVISION_TOOL_NAMES {
        let (ok, res) = call_tool_json(
            &port_l2,
            &format!("l2-{tool}"),
            tool,
            json!({"conversation_id": "conv-a", "action": "follow_up", "message": "hi"}),
        );
        assert!(!ok);
        assert_eq!(
            res["refused_before_entry"], true,
            "TaskWorkerL2 was not refused before entry on {tool}: {res}"
        );
    }

    let port_a = ProductionToolPort::new(ws.clone(), 1, "task-a", None, None)
        .with_storage(Arc::clone(&client1), "conv-a")
        .with_session_role(SessionRole::Unspecified);
    let port_b = ProductionToolPort::new(ws.clone(), 1, "task-b", None, None)
        .with_storage(Arc::clone(&client1), "conv-b")
        .with_session_role(SessionRole::Unspecified);
    let port_c = ProductionToolPort::new(ws.clone(), 1, "task-c", None, None)
        .with_storage(Arc::clone(&client1), "conv-c")
        .with_session_role(SessionRole::Unspecified);

    // Self-control refused on intervene & watch.
    let (ok_self, res_self) = call_tool_json(
        &port_a,
        "self-int",
        "conversation_intervene",
        json!({"conversation_id": "conv-a", "action": "follow_up", "message": "loop myself"}),
    );
    assert!(!ok_self);
    assert_eq!(res_self["error"], ERR_SELF_CONTROL_FORBIDDEN);

    let (ok_self_w, res_self_w) = call_tool_json(
        &port_a,
        "self-watch",
        "conversation_watch",
        json!({"action": "subscribe", "conv_ids": ["conv-a"]}),
    );
    assert!(!ok_self_w);
    assert_eq!(res_self_w["error"], ERR_SELF_CONTROL_FORBIDDEN);

    // Establish DAG edges: A -> B -> C.
    let (ok_ab, res_ab) = call_tool_json(
        &port_a,
        "ab",
        "conversation_intervene",
        json!({"conversation_id": "conv-b", "action": "follow_up", "message": "do step 1"}),
    );
    assert!(ok_ab, "A -> B should succeed: {res_ab}");

    let (ok_bc, res_bc) = call_tool_json(
        &port_b,
        "bc",
        "conversation_intervene",
        json!({"conversation_id": "conv-c", "action": "follow_up", "message": "do step 2"}),
    );
    assert!(ok_bc, "B -> C should succeed: {res_bc}");

    // Direct cycle B -> A refused.
    let (ok_ba, res_ba) = call_tool_json(
        &port_b,
        "ba",
        "conversation_intervene",
        json!({"conversation_id": "conv-a", "action": "steer", "message": "control parent"}),
    );
    assert!(!ok_ba);
    assert_eq!(res_ba["error"], ERR_SUPERVISION_CYCLE_FORBIDDEN);

    // Transitive cycle C -> A refused (both intervene and watch).
    let (ok_ca, res_ca) = call_tool_json(
        &port_c,
        "ca",
        "conversation_intervene",
        json!({"conversation_id": "conv-a", "action": "follow_up", "message": "control grandparent"}),
    );
    assert!(!ok_ca);
    assert_eq!(res_ca["error"], ERR_SUPERVISION_CYCLE_FORBIDDEN);

    let (ok_ca_w, res_ca_w) = call_tool_json(
        &port_c,
        "ca-w",
        "conversation_watch",
        json!({"action": "subscribe", "conv_ids": ["conv-a"]}),
    );
    assert!(!ok_ca_w);
    assert_eq!(res_ca_w["error"], ERR_SUPERVISION_CYCLE_FORBIDDEN);

    // Cross-owner isolation: Owner 2 (on its own storage owner scope) cannot see or intervene on Owner 1's conv-a.
    let db_owner2 = IsolatedTofuDb::start("owner2", 2);
    let client2 = db_owner2.client_for(2);
    create_conv(&client2, 2, "conv-o2", "Owner 2 Chat");
    let port_o2 = ProductionToolPort::new(ws.clone(), 2, "task-o2", None, None)
        .with_storage(Arc::clone(&client2), "conv-o2")
        .with_session_role(SessionRole::Unspecified);
    let (ok_o2_snap, snap_o2) =
        call_tool_json(&port_o2, "o2-snap", "conversations_snapshot", json!({}));
    assert!(ok_o2_snap);
    let o2_ids: Vec<&str> = snap_o2["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["conv_id"].as_str())
        .collect();
    assert!(!o2_ids.contains(&"conv-a"));
    let (ok_o2_int, res_o2_int) = call_tool_json(
        &port_o2,
        "o2-int",
        "conversation_intervene",
        json!({"conversation_id": "conv-a", "action": "stop"}),
    );
    assert!(!ok_o2_int);
    assert_eq!(res_o2_int["error"], "conversation_not_found");
}

#[test]
fn decision_question_answer_and_stalled_resume_and_stop() {
    let db = IsolatedTofuDb::start("decision-resume", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();

    create_conv(&client, 1, "conv-sup", "Supervisor");
    create_conv(&client, 1, "conv-lead", "Lead");

    let port_sup = ProductionToolPort::new(ws.clone(), 1, "task-sup", None, None)
        .with_storage(Arc::clone(&client), "conv-sup")
        .with_data_root(db.root.clone())
        .with_session_role(SessionRole::Unspecified);
    let port_lead = ProductionToolPort::new(ws.clone(), 1, "task-lead", None, None)
        .with_storage(Arc::clone(&client), "conv-lead")
        .with_data_root(db.root.clone())
        .with_session_role(SessionRole::AttendedCoordinator);

    // 1. Supervisor subscribes to Lead.
    let (ok_w, _) = call_tool_json(
        &port_sup,
        "w-lead",
        "conversation_watch",
        json!({"action": "subscribe", "conv_ids": ["conv-lead"], "events": ["waiting_for_user"]}),
    );
    assert!(ok_w);

    // 2. Lead raises a `request_user_decision`.
    let (ok_d, dec_res) = call_tool_json(
        &port_lead,
        "lead-dec",
        "request_user_decision",
        json!({
            "question": "Ship v4 supervision API now?",
            "options": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}],
            "recommendation": "Yes",
            "blocking": true
        }),
    );
    assert!(ok_d, "request_user_decision failed: {dec_res}");

    // 3. Supervisor snapshot immediately shows Lead in waiting_for_user with decision_question.
    let (ok_s, snap) = call_tool_json(
        &port_sup,
        "snap-lead",
        "conversations_snapshot",
        json!({"conv_ids": ["conv-lead"]}),
    );
    assert!(ok_s);
    assert_eq!(snap["conversations"][0]["run_state"], "waiting_for_user");
    assert_eq!(
        snap["conversations"][0]["pending_questions"][0]["source"],
        "decision_question"
    );

    // 4. Supervisor answers directly -> Lead's question marked answered & Lead woken!
    let (ok_a, ans) = call_tool_json(
        &port_sup,
        "ans-lead",
        "conversation_intervene",
        json!({
            "conversation_id": "conv-lead",
            "action": "answer",
            "message": "Yes, ship it",
            "reason": "All checks green"
        }),
    );
    assert!(ok_a, "answer decision failed: {ans}");
    assert_eq!(ans["source"], "decision_question");
    assert_eq!(ans["resumed"], true);

    // 5. Stop + Resume flow.
    let (ok_stop, stop_res) = call_tool_json(
        &port_sup,
        "stop-lead",
        "conversation_intervene",
        json!({"conversation_id": "conv-lead", "action": "stop", "reason": "pause for review"}),
    );
    assert!(ok_stop, "stop failed: {stop_res}");

    let (ok_resume, resume_res) = call_tool_json(
        &port_sup,
        "resume-lead",
        "conversation_intervene",
        json!({"conversation_id": "conv-lead", "action": "resume", "reason": "review passed"}),
    );
    assert!(ok_resume, "resume failed: {resume_res}");
    assert!(
        resume_res["status"] == "resumed" || resume_res["status"] == "already_running",
        "unexpected resume status: {resume_res}"
    );
}

#[test]
fn conversation_tail_returns_recent_turns_for_oversized_turn_history() {
    let db = IsolatedTofuDb::start("oversized-tail", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    create_conv(&client, 1, "conv-caller", "Coordinator");
    create_conv(&client, 1, "conv-oversized", "Long Coordinator");

    // Seed a history larger than the authority's single-response bound via the
    // real storage protocol. Every turn is below the per-turn snapshot bound;
    // only the whole-transcript read exceeds MAX_TURN_RESPONSE_BYTES.
    let chunk = "x".repeat(3_000_000);
    let turn_count = tofu_db::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES / chunk.len() + 1;
    let latest_turn_id = format!("oversized-turn-{}", turn_count - 1);
    for ordinal in 0..turn_count {
        let turn_id = format!("oversized-turn-{ordinal}");
        let content = if ordinal + 1 == turn_count {
            format!("LATEST-TAIL-MARKER {chunk}")
        } else {
            chunk.clone()
        };
        let command_id = format!("oversized-append-{ordinal}");
        client
            .command(
                "turn.append_settled",
                json!({
                    "conversation_id": "conv-oversized",
                    "user_id": 1,
                    "command_id": command_id,
                    "turn_id": turn_id,
                    "actor": "assistant",
                    "kind": "reply",
                    "projection": {"content": content},
                })
                .as_object(),
                Some(&command_id),
                None,
            )
            .expect("append oversized settled turn");
    }

    // Precondition: the old unbounded whole-transcript read is refused at the
    // native response bound with the exact observed failure.
    let refused = client
        .query(
            "conversation.get",
            json!({"conv_id": "conv-oversized", "user_id": 1, "derive_messages": true}).as_object(),
            None,
            None,
        )
        .expect_err("unbounded derived transcript must exceed the response bound");
    assert_eq!(refused.code, "database_resource_exhausted", "{refused:?}");
    assert!(
        refused
            .message
            .contains("turn list exceeds its bounded streamed payload"),
        "{refused:?}"
    );

    let port = ProductionToolPort::new(ws, 1, "task-tail", None, None)
        .with_storage(Arc::clone(&client), "conv-caller")
        .with_data_root(db.root.clone())
        .with_session_role(SessionRole::Unspecified);
    let (ok, tail) = call_tool_json(
        &port,
        "tail-oversized",
        "conversation_tail",
        json!({"conversation_id": "conv-oversized", "turns": 4}),
    );
    assert!(ok, "conversation_tail failed on oversized history: {tail}");
    let turns = tail["turns"].as_array().expect("turns array");
    assert_eq!(turns.len(), 4, "{tail}");
    assert_eq!(turns.last().unwrap()["turn_id"], json!(latest_turn_id));
    assert!(turns.last().unwrap()["content"]
        .as_str()
        .unwrap()
        .starts_with("LATEST-TAIL-MARKER"));
    assert_eq!(tail["total_turns"], json!(turn_count));
}

#[test]
fn watchdog_completed_watch_transition_is_suppressed_but_failed_still_wakes() {
    let db = IsolatedTofuDb::start("watchdog-completed", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let registry = ActiveTurnRegistry::new();
    let gates = PendingHumanGateRegistry::new();

    create_conv(&client, 1, "conv-wd", "Watchdog Home");
    create_conv(&client, 1, "conv-target", "Background Worker");

    let port_wd =
        ProductionToolPort::new(ws.clone(), 1, "task-wd", Some(Arc::clone(&registry)), None)
            .with_storage(Arc::clone(&client), "conv-wd")
            .with_data_root(db.root.clone())
            .with_human_gates(Arc::clone(&gates))
            .with_session_role(SessionRole::Watchdog);

    let (ok_w, watch_res) = call_tool_json(
        &port_wd,
        "c-watch",
        "conversation_watch",
        json!({
            "action": "subscribe",
            "conv_ids": ["conv-target"],
            "events": ["waiting_for_user", "failed", "completed"],
            "once": false
        }),
    );
    assert!(ok_w, "watchdog subscribe failed: {watch_res}");

    let wd_turns = |client: &StorageV2Client| -> Vec<Value> {
        client
            .query(
                "turn.list",
                json!({"conversation_id": "conv-wd", "user_id": 1, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .unwrap()
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let has_watch_wake = |turns: &[Value], event: &str| {
        let needle = format!("[Conversation Watch Event: {event}]");
        turns.iter().any(|t| {
            t.pointer("/projection/content")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains(&needle))
        })
    };

    // A routine `completed` transition must not wake the Watchdog LLM AND must
    // not even bump the WATCH_NAMESPACE record version (zero CAS storm).
    let watch_id = watch_res["watch_id"].as_str().unwrap().to_owned();
    let watch_key = tofu_contracts::conversation_supervision::watch_record_key(1, &watch_id);
    let version_before_completed = client
        .query(
            "record.get",
            json!({
                "namespace": tofu_contracts::conversation_supervision::WATCH_NAMESPACE,
                "key": watch_key,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()["version"]
        .as_u64()
        .unwrap();

    let woken_completed = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Completed,
        Some("turn-1"),
        Some("attempt-1"),
        json!({"summary": "background worker finished"}),
        Some(&db.root),
    );
    assert_eq!(woken_completed, 0, "completed must not wake Watchdog");
    let version_after_completed = client
        .query(
            "record.get",
            json!({
                "namespace": tofu_contracts::conversation_supervision::WATCH_NAMESPACE,
                "key": watch_key,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()["version"]
        .as_u64()
        .unwrap();
    assert_eq!(
        version_after_completed, version_before_completed,
        "completed must be suppressed before WATCH_NAMESPACE CAS"
    );
    let turns_after_completed = wd_turns(&client);
    assert!(
        !has_watch_wake(&turns_after_completed, "completed"),
        "Watchdog must not get a completed wake turn: {turns_after_completed:?}"
    );
    let inbox_after_completed =
        tofu_core_rs::engine::tools::lead_inbox::list_unread_lead_inbox(&client, 1, "conv-wd")
            .unwrap();
    assert!(
        inbox_after_completed.is_empty(),
        "Watchdog inbox must remain empty after routine completed transition"
    );

    // `failed` remains an actionable fault signal and routes through the durable
    // Lead Inbox + single coalesced dirty-bit wake (`lead-inbox-wake:conv-wd`).
    let woken_failed = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Failed,
        Some("turn-2"),
        Some("attempt-2"),
        json!({"error": "provider failed"}),
        Some(&db.root),
    );
    assert_eq!(
        woken_failed, 1,
        "failed must still wake Watchdog via Lead Inbox"
    );
    let inbox_after_failed =
        tofu_core_rs::engine::tools::lead_inbox::list_unread_lead_inbox(&client, 1, "conv-wd")
            .unwrap();
    assert_eq!(
        inbox_after_failed.len(),
        1,
        "expected 1 unread watch inbox item: {inbox_after_failed:?}"
    );
    assert_eq!(
        inbox_after_failed[0].semantic_key,
        format!("watch:{watch_id}:conv-target:failed")
    );
    let queue_after_failed = client
        .query(
            "queue.list",
            json!({"user_id": 1, "conv_id": "conv-wd", "mode": "full"}).as_object(),
            None,
            None,
        )
        .unwrap();
    let queue_rows = queue_after_failed.as_array().unwrap();
    assert_eq!(
        queue_rows.len(),
        1,
        "expected exactly one coalesced wake queue row: {queue_rows:?}"
    );
    assert_eq!(
        queue_rows[0]["queueId"],
        tofu_contracts::lead_inbox::lead_inbox_wake_queue_id("conv-wd")
    );
}

#[test]
fn lead_roles_suppress_completed_watch_transition_but_failed_still_wakes() {
    let db = IsolatedTofuDb::start("lead-completed", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let registry = ActiveTurnRegistry::new();
    let gates = PendingHumanGateRegistry::new();

    let subscribers = [
        ("conv-router", SessionRole::GlobalRouterL0),
        ("conv-coordinator", SessionRole::ProjectCoordinatorL1),
        ("conv-attended", SessionRole::AttendedCoordinator),
        ("conv-ordinary", SessionRole::Unspecified),
    ];
    create_conv(&client, 1, "conv-target", "Background Worker");
    for (conv_id, role) in subscribers {
        create_conv(&client, 1, conv_id, conv_id);
        let port = ProductionToolPort::new(
            ws.clone(),
            1,
            format!("task-{conv_id}"),
            Some(Arc::clone(&registry)),
            None,
        )
        .with_storage(Arc::clone(&client), conv_id)
        .with_data_root(db.root.clone())
        .with_human_gates(Arc::clone(&gates))
        .with_session_role(role);
        let (ok, res) = call_tool_json(
            &port,
            &format!("watch-{conv_id}"),
            "conversation_watch",
            json!({
                "action": "subscribe",
                "conv_ids": ["conv-target"],
                "events": ["waiting_for_user", "failed", "completed"],
                "once": false
            }),
        );
        assert!(ok, "{conv_id} subscribe failed: {res}");
    }

    // Routine `completed` wakes only the ordinary conversation, never a lead role.
    let woken_completed = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Completed,
        Some("lead-turn-1"),
        Some("lead-attempt-1"),
        json!({"summary": "background worker finished"}),
        Some(&db.root),
    );
    assert_eq!(
        woken_completed, 1,
        "only the ordinary subscriber wakes on completed"
    );
    for (conv_id, _) in subscribers {
        let turns = conv_turns(&client, 1, conv_id);
        if conv_id == "conv-ordinary" {
            assert!(
                has_watch_wake(&turns, "completed"),
                "ordinary conversation must keep completed wakes: {turns:?}"
            );
        } else {
            assert!(
                !has_watch_wake(&turns, "completed"),
                "lead role {conv_id} must not wake on completed: {turns:?}"
            );
        }
    }

    // `failed` stays actionable and wakes every subscriber.
    let woken_failed = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Failed,
        Some("lead-turn-2"),
        Some("lead-attempt-2"),
        json!({"error": "provider failed"}),
        Some(&db.root),
    );
    assert_eq!(
        woken_failed, 4,
        "failed wakes all four subscribers: {woken_failed}"
    );
    for (conv_id, _) in subscribers {
        if conv_id == "conv-ordinary" {
            // Its first wake already holds the lane, so the failed wake is queued durably.
            let queued = client
                .query(
                    "queue.list",
                    json!({"user_id": 1, "conv_id": conv_id}).as_object(),
                    None,
                    None,
                )
                .unwrap();
            assert!(
                queued.to_string().contains("\"event\":\"failed\""),
                "ordinary subscriber missing queued failed wake: {queued}"
            );
        } else {
            let unread = tofu_core_rs::engine::tools::lead_inbox::list_unread_lead_inbox(
                &client, 1, conv_id,
            )
            .unwrap();
            assert!(
                unread.iter().any(|item| item.payload["event"] == "failed"),
                "lead subscriber {conv_id} missing failed watch item in lead.inbox.v1: {unread:?}"
            );
        }
    }
}

#[test]
fn pending_watch_wakes_merge_per_watch_target_event_and_keep_watermark() {
    let db = IsolatedTofuDb::start("pending-watch-merge", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let registry = ActiveTurnRegistry::new();
    let gates = PendingHumanGateRegistry::new();

    create_conv(&client, 1, "conv-router", "Router");
    create_conv(&client, 1, "conv-target", "Background Worker");

    // Occupy the subscriber's lane so watch wakes fall through to the durable queue.
    let seeded = client.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-router",
            "user_id": 1,
            "command_id": "seed-busy",
            "input_actor": "virtual_user",
            "input_projection": {
                "role": "user",
                "content": "already busy",
                "text": "already busy",
                "origin": {"initiator": "peer"}
            },
            "config": {"model": "test-model"},
            "require_lane_idle": true
        })
        .as_object(),
        Some("seed-busy"),
        None,
    );
    assert!(seeded.is_ok(), "seeding busy lane failed: {seeded:?}");

    let port_router = ProductionToolPort::new(
        ws.clone(),
        1,
        "task-router",
        Some(Arc::clone(&registry)),
        None,
    )
    .with_storage(Arc::clone(&client), "conv-router")
    .with_data_root(db.root.clone())
    .with_human_gates(Arc::clone(&gates))
    .with_session_role(SessionRole::GlobalRouterL0);
    let (ok_w, watch_res) = call_tool_json(
        &port_router,
        "watch-failed",
        "conversation_watch",
        json!({
            "action": "subscribe",
            "conv_ids": ["conv-target"],
            "events": ["failed"],
            "once": false
        }),
    );
    assert!(ok_w, "router subscribe failed: {watch_res}");
    let watch_id = watch_res["watch_id"].as_str().unwrap().to_owned();

    let woken_first = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Failed,
        Some("merge-turn-1"),
        Some("merge-attempt-1"),
        json!({"error": "first failure"}),
        Some(&db.root),
    );
    assert_eq!(woken_first, 1, "first failed wake must queue once");
    let sig_after_first = watch_value(&client, 1, &watch_id)["lastDeliveredStateSigs"]
        ["conv-target"]
        .as_str()
        .unwrap()
        .to_owned();

    let woken_second = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Failed,
        Some("merge-turn-2"),
        Some("merge-attempt-2"),
        json!({"error": "second failure"}),
        Some(&db.root),
    );
    assert_eq!(
        woken_second, 1,
        "second transition upserts into the single Lead Inbox item and coalesced wake"
    );
    let watch_after = watch_value(&client, 1, &watch_id);
    let sig_after_second = watch_after["lastDeliveredStateSigs"]["conv-target"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        sig_after_first, sig_after_second,
        "watermark must advance even when the wake merges"
    );
    assert_eq!(watch_after["triggerCount"], 2, "both transitions counted");

    let unread = tofu_core_rs::engine::tools::lead_inbox::list_unread_lead_inbox(
        &client,
        1,
        "conv-router",
    )
    .unwrap();
    assert_eq!(
        unread.len(),
        1,
        "lead watch wakes coalesce to one durable lead.inbox.v1 item: {unread:?}"
    );
    assert_eq!(unread[0].coalesced_count, 2);
    assert_eq!(unread[0].payload["watch_id"], watch_id.as_str());
    assert_eq!(unread[0].payload["conv_id"], "conv-target");
    assert_eq!(unread[0].payload["event"], "failed");

    let queued = client
        .query(
            "queue.list",
            json!({"user_id": 1, "conv_id": "conv-router"}).as_object(),
            None,
            None,
        )
        .unwrap();
    let items = queued.as_array().expect("queue items array");
    assert_eq!(
        items.len(),
        1,
        "pending lead inbox wake must coalesce to one queued item: {queued}"
    );
}

fn enqueue_watch_wake(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    queue_id: &str,
    watch_id: &str,
    target: &str,
    event: &str,
    turn_id: &str,
) {
    let text = format!(
        "[Conversation Watch Event: {event}]\nConversation `{target}` (Target) transitioned to `{event}`.\nDetails: {{\"watch_id\":\"{watch_id}\",\"event\":\"{event}\",\"conv_id\":\"{target}\",\"turn_id\":\"{turn_id}\"}}\nNext step: inspect."
    );
    client
        .command(
            "queue.enqueue",
            json!({
                "conv_id": conv_id,
                "user_id": owner,
                "queue_id": queue_id,
                "kind": "peer_msg",
                "priority": 60,
                "message": {
                    "text": text,
                    "input_actor": "virtual_user",
                    "timestamp": now_ms(),
                    "_user_msg": {
                        "role": "user",
                        "content": text,
                        "_msgId": queue_id,
                        "_watchEvent": {
                            "watch_id": watch_id,
                            "event": event,
                            "conv_id": target,
                            "turn_id": turn_id,
                        }
                    }
                },
                "config": {},
                "created_at_ms": now_ms(),
            })
            .as_object(),
            Some(&format!("enq-{conv_id}-{queue_id}")),
            None,
        )
        .unwrap();
}

fn queue_watch_snapshots(client: &StorageV2Client, owner: u64, conv_id: &str) -> Vec<Value> {
    client
        .query(
            "queue.list",
            json!({"user_id": owner, "conv_id": conv_id}).as_object(),
            None,
            None,
        )
        .unwrap()
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|item| {
            item.pointer("/payload/_user_msg/_watchEvent")
                .or_else(|| item.pointer("/payload/_watchEvent"))
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect()
}

#[test]
fn pending_lead_watch_backlog_is_suppressed_and_duplicates_collapse_to_newest() {
    let db = IsolatedTofuDb::start("watch-backlog-compact", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();

    create_conv(&client, 1, "conv-target", "Project coordinator");
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "conv-router",
                "user_id": 1,
                "title": "Global Router",
                "created_at": now_ms(),
                "updated_at": now_ms(),
                "settings": {"model": "test-model", "_globalRouter": true},
            })
            .as_object(),
            Some("create-conv-router"),
            None,
        )
        .unwrap();
    create_conv(&client, 1, "conv-ordinary", "Ordinary");

    for (queue_id, event, turn_id) in [
        ("r-c1", "completed", "router-c1"),
        ("r-c2", "completed", "router-c2"),
        ("r-c3", "completed", "router-c3"),
        ("r-f1", "failed", "router-f1"),
        ("r-f2", "failed", "router-f2"),
    ] {
        enqueue_watch_wake(
            &client,
            1,
            "conv-router",
            queue_id,
            "cw-router",
            "conv-target",
            event,
            turn_id,
        );
    }
    for (queue_id, event, turn_id) in [
        ("o-f1", "failed", "ordinary-f1"),
        ("o-f2", "failed", "ordinary-f2"),
        ("o-c1", "completed", "ordinary-c1"),
    ] {
        enqueue_watch_wake(
            &client,
            1,
            "conv-ordinary",
            queue_id,
            "cw-ordinary",
            "conv-target",
            event,
            turn_id,
        );
    }

    // A legacy watch record without `subscriberRole` still resolves the lead role
    // from the subscriber's persisted settings and drops its queued completed wake.
    client
        .command(
            "record.put",
            json!({
                "namespace": WATCH_NAMESPACE,
                "key": watch_record_key(1, "cw-legacy"),
                "user_id": 1,
                "value": {
                    "watchId": "cw-legacy",
                    "owner": 1,
                    "subscriberConvId": "conv-router",
                    "targets": ["conv-target"],
                    "events": ["completed"],
                    "once": false,
                    "active": true,
                    "lastDeliveredStateSigs": {},
                    "triggerCount": 0,
                },
            })
            .as_object(),
            Some("put-legacy-watch"),
            None,
        )
        .unwrap();
    enqueue_watch_wake(
        &client,
        1,
        "conv-router",
        "r-legacy-c",
        "cw-legacy",
        "conv-target",
        "completed",
        "router-legacy",
    );

    let removed_router = coalesce_pending_watch_wakes(&client, 1, "conv-router", Some(&db.root));
    assert_eq!(
        removed_router.total_removed(),
        5,
        "three completed + legacy completed + older duplicate failed wake removed"
    );
    let router_queue = queue_watch_snapshots(&client, 1, "conv-router");
    assert_eq!(
        router_queue.len(),
        1,
        "router keeps one failed wake: {router_queue:?}"
    );
    assert_eq!(router_queue[0]["event"], "failed");
    assert_eq!(
        router_queue[0]["turn_id"], "router-f2",
        "newest transition survives duplicate collapse"
    );

    let removed_ordinary =
        coalesce_pending_watch_wakes(&client, 1, "conv-ordinary", Some(&db.root));
    assert_eq!(
        removed_ordinary.total_removed(),
        1,
        "older failed wake of ordinary subscriber collapsed"
    );
    let ordinary_queue = queue_watch_snapshots(&client, 1, "conv-ordinary");
    assert_eq!(
        ordinary_queue.len(),
        2,
        "ordinary keeps completed + newest failed"
    );
    let ordinary_failed = ordinary_queue
        .iter()
        .find(|event| event["event"] == "failed")
        .expect("ordinary failed wake survives");
    assert_eq!(ordinary_failed["turn_id"], "ordinary-f2");
    assert!(
        ordinary_queue
            .iter()
            .any(|event| event["event"] == "completed"),
        "ordinary keeps completed wakes"
    );

    let legacy_watch = client
        .query(
            "record.get",
            json!({
                "namespace": WATCH_NAMESPACE,
                "key": watch_record_key(1, "cw-legacy"),
                "user_id": 1,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(legacy_watch["value"]["triggerCount"], 0);

    let woken_legacy = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-target",
        WatchEvent::Completed,
        Some("legacy-dispatch-turn"),
        None,
        json!({"summary": "legacy completed"}),
        Some(&db.root),
    );
    assert_eq!(
        woken_legacy, 0,
        "legacy watch without subscriberRole resolves the lead role from settings"
    );
    let legacy_after = client
        .query(
            "record.get",
            json!({
                "namespace": WATCH_NAMESPACE,
                "key": watch_record_key(1, "cw-legacy"),
                "user_id": 1,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        legacy_after["value"]["triggerCount"], 0,
        "lead completed suppression short-circuits pre-CAS without mutating triggerCount"
    );

    // A manually enqueued legacy completed row for the router is detected as suppressed
    // even when the watch record omitted `subscriberRole`.
    enqueue_watch_wake(
        &client,
        1,
        "conv-router",
        "r-legacy-guard",
        "cw-legacy",
        "conv-target",
        "completed",
        "router-legacy-guard",
    );
    let guard_item = client
        .query(
            "queue.list",
            json!({"user_id": 1, "conv_id": "conv-router"}).as_object(),
            None,
            None,
        )
        .unwrap()
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|item| item["queueId"] == "r-legacy-guard")
        .expect("guard row queued");
    assert!(queued_watch_wake_suppressed(
        &client,
        1,
        "conv-router",
        &guard_item,
        Some(&db.root),
    ));
}

#[test]
fn nonblocking_ask_human_returns_immediately_and_persists_an_owner_question() {
    let db = IsolatedTofuDb::start("ask-human-nonblocking", 1);
    let client = db.client_for(1);
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let registry = ActiveTurnRegistry::new();
    let gates = PendingHumanGateRegistry::new();
    create_conv(&client, 1, "conv-ask", "Ask Human");

    let port =
        ProductionToolPort::new(ws.clone(), 1, "task-ask", Some(Arc::clone(&registry)), None)
            .with_storage(Arc::clone(&client), "conv-ask")
            .with_data_root(db.root.clone())
            .with_human_gates(Arc::clone(&gates));
    let cancel = CancelToken::new();
    let call = ToolCall {
        id: "call-ask-nb".into(),
        name: "ask_human".into(),
        arguments: json!({
            "question": "Which deployment window should I use?",
            "response_type": "choice",
            "options": [{"label": "Now"}, {"label": "Later"}],
            "blocking": false,
        })
        .to_string(),
    };
    let prepared = ToolPort::prepare_human_guidance(&port, &call, "gid-nb-1", &cancel)
        .unwrap()
        .expect("non-blocking ask_human prepares immediate durable card");
    let run = (prepared.wait)();
    let ToolRun::Finished { output, is_error } = run else {
        panic!("nonblocking ask_human must finish immediately, got {run:?}");
    };
    assert!(!is_error, "{output}");
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["blocking"], false);
    assert_eq!(parsed["status"], "recorded_non_blocking");
    let guidance_id = parsed["guidance_id"].as_str().unwrap();
    assert!(!guidance_id.is_empty(), "{parsed}");

    let stored = client
        .query(
            "record.get",
            json!({
                "namespace": "router.proactive.questions.v1",
                "key": format!("1:conv-ask:{guidance_id}"),
                "user_id": 1,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let record = &stored["value"];
    assert_eq!(record["status"], "open");
    assert_eq!(record["blocking"], false);
    assert_eq!(record["toolName"], "ask_human");
    let pending = extract_decision_pending_question(record).expect("pending question extracted");
    assert!(!pending.blocking);
    assert_eq!(pending.tool_name, "ask_human");
    assert_eq!(pending.question, "Which deployment window should I use?");

    // Nested blocking ask_human inside execute is refused instead of silently wedging
    // the turn on an invisible in-memory gate.
    let nested_blocking = port.run(
        &ToolCall {
            id: "call-exec-blocking".into(),
            name: "execute".into(),
            arguments: json!({
                "calls": [{
                    "name": "ask_human",
                    "arguments": {
                        "question": "This must not wedge the lane",
                        "response_type": "free_text"
                    }
                }]
            })
            .to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished { output, is_error } = nested_blocking else {
        panic!("nested blocking ask_human must return, got {nested_blocking:?}");
    };
    assert!(
        !is_error,
        "outer execute reports the refused child result: {output}"
    );
    assert!(
        output.contains("top-level tool") && output.contains("ask_human"),
        "nested blocking ask_human must explain the direct-tool path: {output}"
    );

    // Nested blocking=false is allowed and persists a non-blocking question.
    let nested_nonblocking = port.run(
        &ToolCall {
            id: "call-exec-nb".into(),
            name: "execute".into(),
            arguments: json!({
                "calls": [{
                    "name": "ask_human",
                    "arguments": {
                        "question": "Nested non-blocking question?",
                        "response_type": "free_text",
                        "blocking": false
                    }
                }]
            })
            .to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished { output, is_error } = nested_nonblocking else {
        panic!("nested nonblocking ask_human must return, got {nested_nonblocking:?}");
    };
    assert!(!is_error, "{output}");
    assert!(output.contains("Nested non-blocking question?"), "{output}");
}
