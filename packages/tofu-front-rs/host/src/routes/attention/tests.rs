//! Unit tests for the owner Attention Center routes.

use super::*;
use crate::routes::ApiStoragePort;
use http_body_util::BodyExt;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tofu_turn_lifecycle::task_history::progress_head_key;

fn test_auth(owner: i64, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("test-key-{owner}"),
        name: "test".to_owned(),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: format!("acct-{owner}"),
        tenant_id: None,
    }
}

struct MockAttentionStore {
    records: Mutex<HashMap<(String, String), (Value, i64)>>,
    active_jobs: Mutex<Vec<Value>>,
    snapshots: Mutex<HashMap<String, Value>>,
    conversations: Mutex<HashMap<String, Value>>,
    queues: Mutex<HashMap<String, Vec<Value>>>,
}

impl MockAttentionStore {
    fn new() -> Self {
        Self {
            records: Mutex::new(HashMap::new()),
            active_jobs: Mutex::new(Vec::new()),
            snapshots: Mutex::new(HashMap::new()),
            conversations: Mutex::new(HashMap::new()),
            queues: Mutex::new(HashMap::new()),
        }
    }

    fn put_queue(&self, conv_id: &str, rows: Vec<Value>) {
        self.queues.lock().unwrap().insert(conv_id.to_owned(), rows);
    }

    fn put_record(&self, ns: &str, key: &str, value: Value, version: i64) {
        self.records
            .lock()
            .unwrap()
            .insert((ns.to_owned(), key.to_owned()), (value, version));
    }

    fn put_conv(&self, id: &str, title: &str, project_path: Option<&str>) {
        let mut settings = Map::new();
        if let Some(pp) = project_path {
            settings.insert("projectPath".to_owned(), json!(pp));
        }
        self.conversations.lock().unwrap().insert(
            id.to_owned(),
            json!({
                "metadata": {
                    "id": id,
                    "title": title,
                    "settings": Value::Object(settings),
                }
            }),
        );
    }
}

impl ApiStoragePort for MockAttentionStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let after_key = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut rows: Vec<(String, Value, i64)> = self
                    .records
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((rns, rkey), _)| {
                        rns == ns
                            && rkey.starts_with(prefix)
                            && (after_key.is_empty() || rkey.as_str() > after_key)
                    })
                    .map(|((_, k), (v, ver))| (k.clone(), v.clone(), *ver))
                    .collect();
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(Value::Array(
                    rows.into_iter()
                        .map(|(k, v, ver)| json!({ "key": k, "value": v, "version": ver }))
                        .collect(),
                ))
            }
            "record.get" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map(|(v, ver)| json!({ "key": key, "value": v, "version": ver }))
                    .unwrap_or(Value::Null))
            }
            "worker_job.active.list" => Ok(Value::Array(self.active_jobs.lock().unwrap().clone())),
            "turn.sync.snapshot" => {
                let cid = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .snapshots
                    .lock()
                    .unwrap()
                    .get(cid)
                    .cloned()
                    .unwrap_or_else(|| json!({ "turns": [] })))
            }
            "conversation.get" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(cid)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "queue.list" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Array(
                    self.queues
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "queue.conversations.list_all" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
                let rows: Vec<Value> = self
                    .queues
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, list)| !list.is_empty())
                    .map(|(cid, _)| json!({ "userId": owner, "convId": cid }))
                    .collect();
                Ok(json!({ "conversations": rows }))
            }
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "record.put" {
            let ns = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            let val = payload.get("value").cloned().unwrap_or(Value::Null);
            let mut map = self.records.lock().unwrap();
            let next_ver = map
                .get(&(ns.to_owned(), key.to_owned()))
                .map(|(_, v)| v + 1)
                .unwrap_or(1);
            map.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
            return Ok(json!({ "version": next_ver }));
        }
        if operation == "queue.remove" {
            let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let qid = payload
                .get("queue_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut queues = self.queues.lock().unwrap();
            let removed = if let Some(list) = queues.get_mut(cid) {
                let before = list.len();
                list.retain(|row| row.get("queueId").and_then(Value::as_str) != Some(qid));
                list.len() < before
            } else {
                false
            };
            return Ok(json!({ "removed": removed }));
        }
        Ok(json!({ "ok": true }))
    }
}

async fn read_json(resp: Response<BoxBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn attention_read_aggregates_dedups_and_classifies_owner_action_and_empty_turn_questions() {
    let store = Arc::new(MockAttentionStore::new());
    let owner = 1i64;
    let proj = "/workspace/ToFu";
    let coord_id = "coord-tofu";
    let chat_id = "chat-personal-1";

    store.put_conv(coord_id, "ToFu Lead", Some(proj));
    store.put_conv(chat_id, "Personal Debug Chat", None);

    // Bind project coordinator.
    let digest = sha256_hex(proj.as_bytes());
    store.put_record(
        "project.coordination.binding.v1",
        &format!("{owner}:{digest}"),
        json!({
            "user_id": owner,
            "projectPath": proj,
            "conversationId": coord_id,
        }),
        2,
    );

    // Open request_user_decision with empty turnId (legacy bug: previously dropped!).
    store.put_record(
        router::QUESTIONS_NAMESPACE,
        &format!("{owner}:{coord_id}:hg_legacy123"),
        json!({
            "owner": owner,
            "guidanceId": "hg_legacy123",
            "coordinatorId": coord_id,
            "projectPath": proj,
            "turnId": "",
            "question": "Keep legacy cache format?",
            "recommendation": "Option A",
            "options": ["Option A", "Option B"],
            "blocking": false,
            "status": "open",
            "createdAt": "2026-12-21T03:00:00Z",
            "createdAtMs": 1_797_822_000_000i64,
        }),
        1,
    );

    // Board with 1 owner_decision referencing hg_legacy123 (must merge, zero duplicate!),
    // 1 needs_external_resource requiring owner action (must classify as owner_action!),
    // and 1 dangling_decision (must classify as exception!).
    let head_key = progress_head_key(owner as u64, proj);
    store.put_record(
        "project.coordinator.progress.v1",
        &head_key,
        json!({
            "scope": {
                "owner": owner,
                "projectPath": proj,
                "coordinatorId": coord_id,
                "bindingRevision": 2,
            },
            "taskKeys": [
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "cccccccccccccccccccccccccccccccc"
            ],
            "board": {
                "revision": 9,
                "summary": "Waiting on owner",
                "updatedAt": 1_797_824_000_000i64,
                "tasks": [
                    {
                        "title": "Cache format choice",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_owner_decision",
                            "questionId": "hg_legacy123",
                            "question": "Keep legacy cache format?"
                        }
                    },
                    {
                        "title": "Fix P0 cost branch landing",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "26 overlapping uncommitted edits in canonical checkout",
                            "check": "git status --porcelain overlap == 0",
                            "ownerAction": "请 owner 提交或移走主工作区重叠改动（或确认放弃）"
                        }
                    },
                    {
                        "title": "Ghost decision row",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_owner_decision",
                            "questionId": "hg_gone",
                            "question": "Does not exist"
                        }
                    }
                ]
            }
        }),
        1,
    );

    // Active personal chat with a live blocking ask_human gate and a live stdin gate.
    store.active_jobs.lock().unwrap().push(json!({
        "userId": owner,
        "conversationId": chat_id,
        "taskId": "task-1",
        "status": "running",
    }));
    store.snapshots.lock().unwrap().insert(
            chat_id.to_owned(),
            json!({
                "turns": [
                    {
                        "turnId": "turn-live-1",
                        "ordinal": 3,
                        "status": "running",
                        "createdAt": 1_797_824_100_000i64,
                        "projection": {
                            "toolRounds": [
                                {
                                    "toolName": "ask_human",
                                    "status": "awaiting_human",
                                    "guidanceId": "hg_chat_live",
                                    "guidanceQuestion": "Run full migration now?",
                                    "guidanceType": "choice",
                                    "guidanceOptions": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}]
                                },
                                {
                                    "toolName": "run_command",
                                    "status": "awaiting_stdin",
                                    "stdinId": "stdin-42",
                                    "stdinPrompt": "Enter passphrase:"
                                }
                            ]
                        }
                    }
                ]
            }),
        );

    // Outbox draft + open durable owner-attention record.
    store.put_record(
        CHANNELS_NAMESPACE,
        &format!("u{owner}/outbox/draft-1"),
        json!({
            "id": "draft-1",
            "state": "draft",
            "thread": "dx/group-1",
            "text": "Release notes ready to post",
            "createdAtMs": 1_797_824_200_000i64,
        }),
        1,
    );
    store.put_record(
        OWNER_ATTENTION_NAMESPACE,
        &format!("{owner}:attn-term-1"),
        json!({
            "id": "attn-term-1",
            "owner": owner,
            "kind": "board_terminal_without_delivery",
            "projectPath": proj,
            "coordinatorId": coord_id,
            "terminalTaskCount": 2,
            "tasks": [{"title": "Ship fix", "status": "completed"}],
            "createdAtMs": 1_797_824_300_000i64,
            "status": "open",
        }),
        1,
    );

    let routes = NativeRoutes::with_store(store.clone());
    let auth = test_auth(owner, &["conversations", "chat"]);
    let resp = handle(
        &routes,
        &Method::GET,
        ATTENTION_PATH,
        &HeaderMap::new(),
        b"",
        None,
        Some(&auth),
        "req-1",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    let data = &body["data"];
    let items = data["items"].as_array().unwrap();

    // Expected items (in tier order):
    // blocking_gate: ask_human (hg_chat_live), stdin_request (stdin-42) -> 2
    // decision: merged request_user_decision (hg_legacy123 + taskKey aaaa...), outbox_draft -> 2
    // owner_action: Fix P0 cost branch landing (bbbb...) -> 1
    // exception: Ghost decision row (dangling_decision) -> 1
    // deliverable: attn-term-1 (owner_attention_record) -> 1
    assert_eq!(data["counts"]["blockingGate"], json!(2), "{data}");
    assert_eq!(data["counts"]["decision"], json!(2), "{data}");
    assert_eq!(data["counts"]["ownerAction"], json!(1), "{data}");
    assert_eq!(data["counts"]["exception"], json!(1), "{data}");
    assert_eq!(data["counts"]["deliverable"], json!(1), "{data}");
    assert_eq!(data["counts"]["actionRequired"], json!(5), "{data}");
    assert_eq!(data["counts"]["updates"], json!(2), "{data}");
    assert_eq!(items.len(), 7, "{data}");

    // Verify legacy empty-turnId question merged with board taskKey (zero duplicate!).
    let merged_q = items
        .iter()
        .find(|it| it["id"] == "att:question:coord-tofu:hg_legacy123")
        .expect("merged question must be present");
    assert_eq!(
        merged_q["source"]["taskKey"],
        json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert_eq!(merged_q["recommendation"], json!("Option A"));
    assert_eq!(merged_q["createdAt"], json!(1_797_822_000_000i64));

    // Verify owner_action carries structured fields separately (human-first, check separate!).
    let oa = items
        .iter()
        .find(|it| it["kind"] == "board_owner_action")
        .expect("owner_action card must exist");
    assert_eq!(oa["tier"], json!("owner_action"));
    assert_eq!(oa["headline"], json!("Fix P0 cost branch landing"));
    assert_eq!(
        oa["whatToDo"],
        json!("请 owner 提交或移走主工作区重叠改动（或确认放弃）")
    );
    assert_eq!(
        oa["checkCondition"],
        json!("git status --porcelain overlap == 0")
    );

    // Verify acknowledging owner_attention_record resolves it cleanly.
    let ack_body = serde_json::to_vec(&json!({
        "kind": "owner_attention_record",
        "action": "acknowledge",
        "recordId": "attn-term-1",
    }))
    .unwrap();
    let mut ack_headers = HeaderMap::new();
    ack_headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let ack_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &ack_headers,
        &ack_body,
        None,
        Some(&auth),
        "req-2",
    )
    .await
    .unwrap();
    assert_eq!(ack_resp.status(), StatusCode::OK);

    // Re-read attention: deliverable count drops to 0.
    let resp2 = handle(
        &routes,
        &Method::GET,
        ATTENTION_PATH,
        &HeaderMap::new(),
        b"",
        None,
        Some(&auth),
        "req-3",
    )
    .await
    .unwrap();
    let data2 = &read_json(resp2).await["data"];
    assert_eq!(data2["counts"]["deliverable"], json!(0));
}

#[tokio::test]
async fn attention_enforces_auth_and_scope_fail_closed() {
    let store = Arc::new(MockAttentionStore::new());
    let routes = NativeRoutes::with_store(store);

    // Unauthenticated -> 401
    let unauth = handle(
        &routes,
        &Method::GET,
        ATTENTION_PATH,
        &HeaderMap::new(),
        b"",
        None,
        None,
        "req-u1",
    )
    .await
    .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Missing conversations scope -> 403
    let no_scope = test_auth(1, &["capabilities"]);
    let forbidden = handle(
        &routes,
        &Method::GET,
        ATTENTION_PATH,
        &HeaderMap::new(),
        b"",
        None,
        Some(&no_scope),
        "req-u2",
    )
    .await
    .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
}

struct RecordingWakePort {
    wakes: Mutex<Vec<(i64, String, String, String, String)>>,
}

impl crate::project_dispatch_service::DispatchEffectPort for RecordingWakePort {
    fn abort_worker(
        &self,
        _owner_user_id: i64,
        _project_path: &str,
        _command: &tofu_project::dag_pump::AbortWorkerCommand,
    ) -> Result<(), String> {
        Ok(())
    }

    fn spawn_worker(
        &self,
        _owner_user_id: i64,
        _project_path: &str,
        _command: &tofu_project::dag_pump::SpawnWorkerCommand,
    ) -> Result<(), String> {
        Ok(())
    }

    fn wake_coordinator(
        &self,
        owner: i64,
        project: &str,
        conversation: &str,
        key: &str,
        brief: &str,
    ) -> Result<crate::project_dispatch_service::CoordinatorWakeOutcome, String> {
        self.wakes.lock().unwrap().push((
            owner,
            project.to_owned(),
            conversation.to_owned(),
            key.to_owned(),
            brief.to_owned(),
        ));
        Ok(crate::project_dispatch_service::CoordinatorWakeOutcome::Queued)
    }
}

#[tokio::test]
async fn attention_read_emits_frozen_operations_contract_and_act_handles_all_8_operations() {
    let store = Arc::new(MockAttentionStore::new());
    let wake_port = Arc::new(RecordingWakePort {
        wakes: Mutex::new(Vec::new()),
    });
    let data_dir = tempfile::tempdir().unwrap();
    let owner = 1i64;
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(data_dir.path())
        .with_dispatch_effects(wake_port.clone());

    let router_home = router::router_home_location(&routes, owner);
    let watchdog_home = router::watchdog_location(&routes, owner);
    let proj = "/workspace/proj-ops";

    store.put_conv("coord-router", "Global Router", Some(&router_home));
    store.put_conv("coord-watchdog", "Watchdog", Some(&watchdog_home));
    store.put_conv("coord-proj", "Ops Project Lead", Some(proj));
    store.put_conv("chat-jammed", "User Chat", None);

    for (p, cid) in [
        (router_home.as_str(), "coord-router"),
        (watchdog_home.as_str(), "coord-watchdog"),
        (proj, "coord-proj"),
    ] {
        store.put_record(
            "project.coordination.binding.v1",
            &format!("{owner}:{}", sha256_hex(p.as_bytes())),
            json!({ "user_id": owner, "projectPath": p, "conversationId": cid }),
            1,
        );
    }

    // Seed Global Router queue backlog: 1 running head + 3 watch + 2 worker_settled + 2 unread inbox items.
    store.active_jobs.lock().unwrap().push(json!({
        "userId": owner,
        "conversationId": "coord-router",
        "taskId": "conversation-attempt:att-router-head",
        "status": "running",
    }));
    store.put_queue(
            "coord-router",
            vec![
                json!({"queueId": "q-head", "attemptId": "att-router-head", "kind": "real", "text": "active head"}),
                json!({"queueId": "cw-wake:1", "kind": "peer_msg", "text": "[Conversation Watch Event: idle]"}),
                json!({"queueId": "cw-wake:2", "kind": "peer_msg", "text": "[Conversation Watch Event: idle]"}),
                json!({"queueId": "cw-wake:3", "kind": "peer_msg", "text": "[Conversation Watch Event: idle]"}),
                json!({"queueId": "q-ws-1", "kind": "peer_msg", "text": "[Worker Settlement Notice · assignment_id=a1]"}),
                json!({"queueId": "q-ws-2", "kind": "peer_msg", "text": "[Worker Settlement Notice · assignment_id=a2]"}),
            ],
        );
    store.put_record(
        LEAD_INBOX_NAMESPACE,
        &format!("{owner}:coord-router:inb-1"),
        json!({"owner": owner, "coordinatorId": "coord-router", "status": "unread"}),
        1,
    );
    store.put_record(
        LEAD_INBOX_NAMESPACE,
        &format!("{owner}:coord-router:inb-2"),
        json!({"owner": owner, "coordinatorId": "coord-router", "status": "unread"}),
        1,
    );

    // Seed worker failures (1 merge_failed, 1 empty_settlement, 1 already dismissed that must not appear).
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-merge-1"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-merge-1",
            "worker_conversation_id": "worker-m1",
            "parent_conversation_id": "coord-proj",
            "project_path": proj,
            "title": "Fix landing conflict",
            "status": "failed",
            "error": "local edits overlap the landing on src/lib.rs",
            "updated_at_ms": 1_797_800_000_200i64,
        }),
        1,
    );
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-empty-2"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-empty-2",
            "worker_conversation_id": "worker-e2",
            "parent_conversation_id": "coord-proj",
            "project_path": proj,
            "title": "Audit metrics",
            "status": "failed",
            "error": "empty settlement after 0 rounds",
            "updated_at_ms": 1_797_800_000_100i64,
        }),
        1,
    );
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-archived-3"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-archived-3",
            "worker_conversation_id": "worker-a3",
            "parent_conversation_id": "coord-proj",
            "project_path": proj,
            "title": "Already archived",
            "status": "failed",
            "review_status": "dismissed",
            "updated_at_ms": 1_797_800_000_300i64,
        }),
        2,
    );

    // Seed 2 non-blocking questions for bulk triage + dismiss.
    store.put_record(
        router::QUESTIONS_NAMESPACE,
        &format!("{owner}:coord-proj:q-triage-1"),
        json!({
            "owner": owner,
            "coordinatorId": "coord-proj",
            "guidanceId": "q-triage-1",
            "projectPath": proj,
            "blocking": false,
            "status": "open",
            "question": "Use default timeout?",
            "recommendation": "Yes",
        }),
        1,
    );
    store.put_record(
        router::QUESTIONS_NAMESPACE,
        &format!("{owner}:coord-proj:q-triage-2"),
        json!({
            "owner": owner,
            "coordinatorId": "coord-proj",
            "guidanceId": "q-triage-2",
            "projectPath": proj,
            "blocking": false,
            "status": "open",
            "question": "Keep extra debug log?",
        }),
        1,
    );

    // 1. Verify GET /api/v4/attention operations wire contract.
    let auth = test_auth(owner, &["conversations", "chat"]);
    let resp = handle(
        &routes,
        &Method::GET,
        ATTENTION_PATH,
        &HeaderMap::new(),
        b"",
        None,
        Some(&auth),
        "req-ops-read",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    let ops = &body["data"]["operations"];

    let leads = ops["leads"].as_array().expect("operations.leads");
    assert_eq!(leads.len(), 3);
    let router_lead = &leads[0];
    assert_eq!(router_lead["conversationId"], json!("coord-router"));
    assert_eq!(router_lead["role"], json!("global_router"));
    assert_eq!(router_lead["phase"], json!("queue_jammed"));
    assert_eq!(router_lead["queueDepth"], json!(6));
    assert_eq!(router_lead["inboxUnreadCount"], json!(2));
    assert_eq!(
        router_lead["availableActions"],
        json!(["clear_pending_queue"])
    );
    assert_eq!(
        router_lead["queueBreakdown"],
        json!([
            {"kind": "watch", "count": 3},
            {"kind": "worker_settled", "count": 2},
            {"kind": "human", "count": 1}
        ])
    );

    let wd_lead = &leads[1];
    assert_eq!(wd_lead["role"], json!("watchdog"));
    assert_eq!(wd_lead["phase"], json!("idle_clean"));

    let proj_lead = &leads[2];
    assert_eq!(proj_lead["role"], json!("project_coordinator"));
    assert_eq!(proj_lead["phase"], json!("blocked_dirty_checkout"));
    assert_eq!(proj_lead["dirtyCheckout"], json!(true));
    assert_eq!(proj_lead["failedWorkers"], json!(2));
    assert_eq!(proj_lead["openQuestions"], json!(2));
    assert_eq!(proj_lead["integrationAhead"], json!(0));
    assert_eq!(proj_lead["availableActions"], json!(["revive_lead"]));

    let failures = ops["workerFailures"]
        .as_array()
        .expect("operations.workerFailures");
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0]["assignmentId"], json!("asgn-merge-1"));
    assert_eq!(failures[0]["workerConversationId"], json!("worker-m1"));
    assert_eq!(
        failures[0]["coordinatorConversationId"],
        json!("coord-proj")
    );
    assert_eq!(failures[0]["projectPath"], json!(proj));
    assert_eq!(failures[0]["status"], json!("failed"));
    assert_eq!(failures[0]["errorClass"], json!("merge_failed"));
    assert_eq!(failures[1]["assignmentId"], json!("asgn-empty-2"));
    assert_eq!(failures[1]["errorClass"], json!("empty_settlement"));

    let backlogs = ops["queueBacklogs"]
        .as_array()
        .expect("operations.queueBacklogs");
    assert_eq!(backlogs.len(), 1);
    assert_eq!(backlogs[0]["conversationId"], json!("coord-router"));
    assert_eq!(backlogs[0]["role"], json!("global_router"));
    assert_eq!(backlogs[0]["queueDepth"], json!(6));
    assert_eq!(backlogs[0]["inboxUnreadCount"], json!(2));
    assert_eq!(backlogs[0]["headStatus"], json!("running"));

    // 2. Act: clear_pending_queue (without `kind`).
    let mut json_hdrs = HeaderMap::new();
    json_hdrs.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let clear_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "clear_pending_queue",
            "conversationId": "coord-router"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-clear",
    )
    .await
    .unwrap();
    assert_eq!(clear_resp.status(), StatusCode::OK);
    let clear_data = &read_json(clear_resp).await["data"];
    assert_eq!(clear_data["ok"], json!(true));
    assert_eq!(clear_data["scope"], json!("pending"));
    assert_eq!(clear_data["removedCount"], json!(5));
    assert_eq!(clear_data["remainingActiveCount"], json!(1));

    // 3. Act: bulk_confirm_default confirms q-triage-1 and skips q-triage-2.
    let bc_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "bulk_confirm_default",
            "conversationId": "coord-proj"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-bc",
    )
    .await
    .unwrap();
    assert_eq!(bc_resp.status(), StatusCode::OK);
    let bc_data = &read_json(bc_resp).await["data"];
    assert_eq!(bc_data["confirmedCount"], json!(1));
    assert_eq!(bc_data["skippedCount"], json!(1));

    // 4. Act: dismiss_question dismisses q-triage-2.
    let dq_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "dismiss_question",
            "questionId": "q-triage-2",
            "conversationId": "coord-proj",
            "reason": "no_longer_needed"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-dq",
    )
    .await
    .unwrap();
    assert_eq!(dq_resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(dq_resp).await["data"]["status"],
        json!("dismissed")
    );

    // 5. Act: bulk_dismiss_questions with empty open set returns 0 dismissed.
    let bd_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "bulk_dismiss_questions",
            "conversationId": "coord-proj"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-bd",
    )
    .await
    .unwrap();
    assert_eq!(bd_resp.status(), StatusCode::OK);
    assert_eq!(read_json(bd_resp).await["data"]["dismissedCount"], json!(0));

    // 6. Act: retry_failed_worker wakes coordinator via DispatchEffectPort.
    let retry_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "retry_failed_worker",
            "assignmentId": "asgn-merge-1",
            "projectPath": proj,
            "coordinatorConversationId": "coord-proj"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-retry",
    )
    .await
    .unwrap();
    assert_eq!(retry_resp.status(), StatusCode::OK);
    assert_eq!(read_json(retry_resp).await["data"]["woke"], json!(true));
    assert_eq!(wake_port.wakes.lock().unwrap().len(), 1);
    assert!(wake_port.wakes.lock().unwrap()[0]
        .4
        .contains("asgn-merge-1"));

    // 7. Act: archive_failed_worker clears asgn-empty-2 from operations.workerFailures.
    let arch_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "archive_failed_worker",
            "assignmentId": "asgn-empty-2",
            "projectPath": proj
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-arch",
    )
    .await
    .unwrap();
    assert_eq!(arch_resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(arch_resp).await["data"]["reviewStatus"],
        json!("dismissed")
    );

    // 8. Act: revive_lead wakes coordinator via fallback when board has no revivable row.
    let rev_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "revive_lead",
            "projectPath": proj,
            "conversationId": "coord-proj",
            "reason": "manual_ops_revive"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-act-rev",
    )
    .await
    .unwrap();
    assert_eq!(rev_resp.status(), StatusCode::OK);
    assert_eq!(read_json(rev_resp).await["data"]["woke"], json!(true));
    assert_eq!(wake_port.wakes.lock().unwrap().len(), 2);

    // Re-read GET /api/v4/attention: archived failure is gone (only 1 failure left).
    let re_read = handle(
        &routes,
        &Method::GET,
        ATTENTION_PATH,
        &HeaderMap::new(),
        b"",
        None,
        Some(&auth),
        "req-ops-reread",
    )
    .await
    .unwrap();
    let re_ops = &read_json(re_read).await["data"]["operations"];
    assert_eq!(re_ops["workerFailures"].as_array().unwrap().len(), 1);
    assert_eq!(
        re_ops["workerFailures"][0]["assignmentId"],
        json!("asgn-merge-1")
    );
}

#[tokio::test]
async fn attention_act_sync_integration_branch_reports_conflict_then_syncs_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    std::fs::write(repo.join("notes.txt"), "base\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&["commit", "-m", "initial"]);

    // Create an integration branch ahead of main by 1 commit.
    git(&["checkout", "-b", "tofu/integration/lane-1"]);
    std::fs::write(repo.join("notes.txt"), "from integration\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&["commit", "-m", "integration commit"]);
    git(&["checkout", "main"]);

    let repo_str = normalize_project_path(repo.to_str().unwrap());
    let store = Arc::new(MockAttentionStore::new());
    let owner = 1i64;
    store.put_conv("coord-git", "Git Project", Some(&repo_str));
    store.put_record(
        "project.coordination.binding.v1",
        &format!("{owner}:{}", sha256_hex(repo_str.as_bytes())),
        json!({ "user_id": owner, "projectPath": repo_str, "conversationId": "coord-git" }),
        1,
    );
    let routes = NativeRoutes::with_store(store);
    let auth = test_auth(owner, &["conversations"]);
    let mut json_hdrs = HeaderMap::new();
    json_hdrs.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    // Unauthorized / unbound project path -> 403 Forbidden.
    let unb = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "sync_integration_branch",
            "projectPath": "/unbound/secret/repo"
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-sync-unb",
    )
    .await
    .unwrap();
    assert_eq!(unb.status(), StatusCode::FORBIDDEN);

    // Introduce overlapping dirty local edit on notes.txt -> structured CheckoutConflict!
    std::fs::write(repo.join("notes.txt"), "dirty local edit\n").unwrap();
    let conflict_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "sync_integration_branch",
            "projectPath": repo_str
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-sync-conflict",
    )
    .await
    .unwrap();
    assert_eq!(conflict_resp.status(), StatusCode::OK);
    let conflict_data = &read_json(conflict_resp).await["data"];
    assert_eq!(conflict_data["ok"], json!(false));
    assert_eq!(conflict_data["code"], json!("CheckoutConflict"));
    assert!(conflict_data["overlappingPaths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p == "notes.txt"));

    // Clean local edit and sync cleanly.
    git(&["checkout", "--", "notes.txt"]);
    let ok_resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "sync_integration_branch",
            "projectPath": repo_str
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-sync-ok",
    )
    .await
    .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_data = &read_json(ok_resp).await["data"];
    assert_eq!(ok_data["ok"], json!(true));
    assert_eq!(ok_data["synced"], json!(true));
    assert_eq!(ok_data["remainingAhead"], json!(0));
    assert_eq!(
        std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "from integration\n"
    );
}

#[tokio::test]
async fn attention_act_bulk_archive_failed_workers_is_project_scoped_and_skips_live_workers() {
    let store = Arc::new(MockAttentionStore::new());
    let owner = 1i64;
    let other_owner = 2i64;
    let proj_a = "/workspace/proj-a";
    let proj_b = "/workspace/proj-b";

    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-a1"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-a1",
            "worker_conversation_id": "worker-a1",
            "parent_conversation_id": "coord-a",
            "project_path": proj_a,
            "title": "Failed worker 1",
            "status": "failed",
            "error": "timeout"
        }),
        1,
    );
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-a2"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-a2",
            "worker_conversation_id": "worker-a2",
            "parent_conversation_id": "coord-a",
            "project_path": proj_a,
            "title": "Stalled worker 2",
            "status": "stalled",
            "error": "stalled"
        }),
        1,
    );
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-a-live"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-a-live",
            "worker_conversation_id": "worker-a-live",
            "parent_conversation_id": "coord-a",
            "project_path": proj_a,
            "title": "Currently running worker",
            "status": "running"
        }),
        1,
    );
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{owner}:asgn-b1"),
        json!({
            "owner": owner,
            "assignment_id": "asgn-b1",
            "worker_conversation_id": "worker-b1",
            "parent_conversation_id": "coord-b",
            "project_path": proj_b,
            "title": "Other project failed worker",
            "status": "failed"
        }),
        1,
    );
    store.put_record(
        router::WORKER_ASSIGNMENT_NAMESPACE,
        &format!("{other_owner}:asgn-other-owner"),
        json!({
            "owner": other_owner,
            "assignment_id": "asgn-other-owner",
            "worker_conversation_id": "worker-other",
            "parent_conversation_id": "coord-other",
            "project_path": proj_a,
            "title": "Foreign owner failure",
            "status": "failed"
        }),
        1,
    );
    store.active_jobs.lock().unwrap().push(json!({
        "user_id": owner,
        "conversation_id": "worker-a-live",
        "assignment_id": "asgn-a-live",
        "status": "running"
    }));

    let routes = NativeRoutes::with_store(store.clone());
    let auth = test_auth(owner, &["conversations", "chat"]);
    let mut json_hdrs = HeaderMap::new();
    json_hdrs.insert("content-type", HeaderValue::from_static("application/json"));

    // Reject missing filter.
    let bad = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({ "action": "bulk_archive_failed_workers" })).unwrap(),
        None,
        Some(&auth),
        "req-bulk-bad",
    )
    .await
    .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // Bulk archive proj_a failures: archives asgn-a1 and asgn-a2, skips live worker, leaves proj_b & other_owner untouched.
    let resp = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "bulk_archive_failed_workers",
            "projectPath": proj_a
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-bulk-ok",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data = &read_json(resp).await["data"];
    assert_eq!(data["ok"], json!(true));
    assert_eq!(data["archivedCount"], json!(2));
    assert_eq!(data["skippedLiveCount"], json!(1));

    // Second call is idempotent (0 newly archived, 2 already archived).
    let resp2 = handle(
        &routes,
        &Method::POST,
        ATTENTION_ACT_PATH,
        &json_hdrs,
        &serde_json::to_vec(&json!({
            "action": "bulk_archive_failed_workers",
            "projectPath": proj_a
        }))
        .unwrap(),
        None,
        Some(&auth),
        "req-bulk-idempotent",
    )
    .await
    .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let data2 = &read_json(resp2).await["data"];
    assert_eq!(data2["archivedCount"], json!(0));
    assert_eq!(data2["alreadyArchivedCount"], json!(2));

    // proj_b and other_owner failures remain unarchived.
    let b_rec = store
        .records
        .lock()
        .unwrap()
        .get(&(
            router::WORKER_ASSIGNMENT_NAMESPACE.to_owned(),
            format!("{owner}:asgn-b1"),
        ))
        .cloned()
        .unwrap()
        .0;
    assert!(b_rec.get("archivedByOwnerAt").is_none());
    let other_rec = store
        .records
        .lock()
        .unwrap()
        .get(&(
            router::WORKER_ASSIGNMENT_NAMESPACE.to_owned(),
            format!("{other_owner}:asgn-other-owner"),
        ))
        .cloned()
        .unwrap()
        .0;
    assert!(other_rec.get("archivedByOwnerAt").is_none());
}
