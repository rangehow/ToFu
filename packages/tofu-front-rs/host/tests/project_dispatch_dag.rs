//! Integration coverage for the native project-dispatch DAG service:
//! topology-board projection, bounded head-CAS commits for owner decisions,
//! optimistic-memo rework, directive revocation, and the background sweep.
//!
//! The store implements the four `project.dispatch.*` operations with real
//! version semantics (optimistic head CAS + per-document expected versions) so
//! the tests exercise the same read–transition–commit loop production uses.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::{HeaderValue, CONTENT_TYPE};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::project_dispatch_service::{
    self, DispatchEffectPort, WorkerProbe, WorkerProgress,
};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_project::dag_pump::{
    AbortWorkerCommand, CoordinatorWakeSignal, SpawnWorkerCommand, TransitionEffects,
};
use tofu_project::topology_tracker::{DEFAULT_WORKER_LEASE_TTL_MS, WORKER_NO_PROGRESS_BUDGET_MS};

use tofu_bytes_util::sha256_hex;

#[derive(Default)]
struct DispatchStore {
    heads: Mutex<BTreeMap<String, (Value, i64)>>,
    docs: Mutex<BTreeMap<String, (Value, i64)>>,
    bindings: Mutex<BTreeMap<String, Value>>,
    conversations: Mutex<BTreeMap<String, Value>>,
    conflicts_remaining: AtomicUsize,
    commits: AtomicUsize,
}

impl DispatchStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn project_key(owner: i64, project: &str) -> String {
        format!("{owner}:{}", sha256_hex(project.as_bytes()))
    }

    fn doc_key(owner: i64, project: &str, collection: &str, id: &str) -> String {
        format!("{}:{collection}:{id}", Self::project_key(owner, project))
    }

    fn seed(&self, owner: i64, project: &str, collection: &str, id: &str, value: Value) {
        let key = Self::doc_key(owner, project, collection, id);
        self.docs.lock().unwrap().insert(key, (value, 1));
    }

    fn seed_head(&self, owner: i64, project: &str, state: Value, version: i64) {
        let value = json!({
            "format": "tofu.project-dispatch-storage/v2",
            "owner": owner,
            "projectPath": project,
            "state": state,
        });
        self.heads
            .lock()
            .unwrap()
            .insert(Self::project_key(owner, project), (value, version));
    }

    fn head_version(&self, owner: i64, project: &str) -> i64 {
        self.heads
            .lock()
            .unwrap()
            .get(&Self::project_key(owner, project))
            .map(|(_, version)| *version)
            .unwrap_or(0)
    }

    fn doc(&self, owner: i64, project: &str, collection: &str, id: &str) -> (Value, i64) {
        self.docs
            .lock()
            .unwrap()
            .get(&Self::doc_key(owner, project, collection, id))
            .cloned()
            .unwrap_or((Value::Null, 0))
    }

    fn fail_next_commits(&self, count: usize) {
        self.conflicts_remaining.store(count, Ordering::SeqCst);
    }

    /// Seed an available project-coordinator binding for the L1 wake path.
    fn seed_coordinator(&self, owner: i64, project: &str, conversation_id: &str) {
        let key = format!("{owner}:{}", sha256_hex(project.as_bytes()));
        self.bindings.lock().unwrap().insert(
            key,
            json!({
                "user_id": owner,
                "projectPath": project,
                "conversationId": conversation_id,
            }),
        );
        self.conversations.lock().unwrap().insert(
            conversation_id.to_owned(),
            json!({"settings": {"projectPath": project}, "metadata":{"settings":{"projectPath":project}}}),
        );
    }
}

impl ApiStoragePort for DispatchStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
        let project = payload
            .get("project_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let project_key = Self::project_key(owner, project);
        match operation {
            "project.dispatch.get" => {
                let collection = payload
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                let entry = if collection == "head" {
                    self.heads.lock().unwrap().get(&project_key).cloned()
                } else {
                    self.docs
                        .lock()
                        .unwrap()
                        .get(&Self::doc_key(owner, project, collection, id))
                        .cloned()
                };
                Ok(match entry {
                    Some((value, version)) => {
                        json!({"value": value, "version": version, "updated_at_ms": 0})
                    }
                    None => Value::Null,
                })
            }
            "project.dispatch.list" => {
                let collection = payload
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = format!("{project_key}:{collection}:");
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(64) as usize;
                let docs = self.docs.lock().unwrap();
                let rows: Vec<Value> = docs
                    .iter()
                    .filter(|(key, _)| key.starts_with(&prefix) && key.as_str() > after)
                    .take(limit)
                    .map(|(key, (_, version))| {
                        json!({"key": key, "version": version, "updated_at_ms": 0})
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            "project.dispatch.projects" => {
                let prefix = format!("{owner}:");
                let heads = self.heads.lock().unwrap();
                let rows: Vec<Value> = heads
                    .iter()
                    .filter(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, (value, version))| {
                        json!({"key": key, "value": value, "version": version, "updated_at_ms": 0})
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            "record.get" => {
                let namespace = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                if namespace == "project.coordination.binding.v1" {
                    return Ok(match self.bindings.lock().unwrap().get(key) {
                        Some(value) => json!({"value": value, "version": 1, "updated_at_ms": 0}),
                        None => Value::Null,
                    });
                }
                Ok(Value::Null)
            }
            "conversation.get" => {
                let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(conv_id)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            other => Err(RouteStorageError::new(
                "database_unsupported",
                format!("unsupported query {other}"),
                false,
                None,
                None,
            )),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        let conflict = || {
            RouteStorageError::new(
                "database_conflict",
                "Storage record version conflict",
                false,
                None,
                None,
            )
        };
        match operation {
            "project.dispatch.commit" => {
                if self.conflicts_remaining.load(Ordering::SeqCst) > 0 {
                    self.conflicts_remaining.fetch_sub(1, Ordering::SeqCst);
                    return Err(conflict());
                }
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
                let project = payload
                    .get("project_path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let project_key = Self::project_key(owner, project);
                let expected = payload
                    .get("expected_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let head = payload.get("head").cloned().unwrap_or(Value::Null);
                let changes = payload
                    .get("changes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                let mut heads = self.heads.lock().unwrap();
                let mut docs = self.docs.lock().unwrap();
                let current = heads.get(&project_key).map(|(_, v)| *v).unwrap_or(0);
                if current != expected || !head.is_object() {
                    return Err(conflict());
                }
                // Two-phase: validate every expected version before writing any.
                let mut prepared = Vec::new();
                for change in &changes {
                    let collection = change
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let id = change.get("id").and_then(Value::as_str).unwrap_or("");
                    let expected_version = change
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
                    let value = change.get("value").cloned().unwrap_or(Value::Null);
                    if collection.is_empty() || id.is_empty() || !value.is_object() {
                        return Err(conflict());
                    }
                    let key = Self::doc_key(owner, project, collection, id);
                    let actual = docs.get(&key).map(|(_, v)| *v).unwrap_or(0);
                    if actual != expected_version {
                        return Err(conflict());
                    }
                    prepared.push((key, actual + 1, value));
                }
                for (key, version, value) in prepared {
                    docs.insert(key, (value, version));
                }
                heads.insert(project_key.clone(), (json!({"format":"tofu.project-dispatch-storage/v2","owner":owner,"projectPath":project,"state":head}), current + 1));
                self.commits.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"key": project_key, "version": current + 1, "updated_at_ms": 0}))
            }
            other => Err(RouteStorageError::new(
                "database_unsupported",
                format!("unsupported command {other}"),
                false,
                None,
                None,
            )),
        }
    }
}

/// Records the effect calls the host makes and the head revision visible at
/// call time, so a test can prove the commit was already durable.
#[derive(Default)]
struct RecordingEffects {
    fail_next_spawn: std::sync::atomic::AtomicBool,
    store: Option<Arc<DispatchStore>>,
    calls: Mutex<Vec<(String, String)>>,
    head_at_call: Mutex<Vec<i64>>,
    /// What the execution owner reports for every worker: `"active"`,
    /// `"stalled"`, or unset for the default `Unknown` verdict.
    probe: Mutex<&'static str>,
    /// Forward-progress evidence (assistant output units) the execution owner
    /// proves for every worker. Frozen unless a test advances it, exactly like
    /// a wedged provider stream.
    progress: Mutex<u64>,
}

impl RecordingEffects {
    fn set_probe(&self, verdict: &'static str) {
        *self.probe.lock().unwrap() = verdict;
    }

    fn set_progress(&self, assistant_units: u64) {
        *self.progress.lock().unwrap() = assistant_units;
    }
    fn new(store: Arc<DispatchStore>) -> Arc<Self> {
        Arc::new(Self {
            store: Some(store),
            ..Self::default()
        })
    }

    fn record(&self, kind: &str, key: &str) {
        self.calls
            .lock()
            .unwrap()
            .push((kind.to_owned(), key.to_owned()));
        if let Some(store) = &self.store {
            self.head_at_call
                .lock()
                .unwrap()
                .push(store.head_version(7, PROJECT));
        }
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

impl DispatchEffectPort for RecordingEffects {
    fn probe_worker(&self, _owner: i64, _conversation: &str) -> Result<WorkerProbe, String> {
        Ok(match *self.probe.lock().unwrap() {
            "active" => WorkerProbe::Active,
            "stalled" => WorkerProbe::Stalled,
            _ => WorkerProbe::Unknown,
        })
    }

    fn worker_progress(&self, _owner: i64, _conversation: &str) -> Option<WorkerProgress> {
        Some(WorkerProgress {
            assistant_units: *self.progress.lock().unwrap(),
        })
    }

    fn abort_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &AbortWorkerCommand,
    ) -> Result<(), String> {
        assert_eq!(owner_user_id, 7);
        assert_eq!(project_path, PROJECT);
        self.record("abort", &command.worker_conv_id);
        Ok(())
    }

    fn wake_coordinator(
        &self,
        _owner: i64,
        _project: &str,
        _conversation: &str,
        key: &str,
        _brief: &str,
    ) -> Result<tofu_front_host::project_dispatch_service::CoordinatorWakeOutcome, String> {
        self.record("wake", key);
        Ok(tofu_front_host::project_dispatch_service::CoordinatorWakeOutcome::Dispatched)
    }

    fn spawn_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(), String> {
        assert_eq!(owner_user_id, 7);
        assert_eq!(project_path, PROJECT);
        self.record("spawn", &command.spawn_idempotency_key);
        assert!(!command.frozen_task_prompt.is_empty());
        if self.fail_next_spawn.swap(false, Ordering::SeqCst) {
            return Err("fixture transient spawn failure".into());
        }
        Ok(())
    }
}

fn routes_with_effects(store: Arc<DispatchStore>) -> (Arc<NativeRoutes>, Arc<RecordingEffects>) {
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);
    (routes, port)
}

fn auth_ctx(owner_user_id: i64) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner_user_id}"),
        name: format!("user-{owner_user_id}"),
        scopes: ["api:read", "api:write", "chat"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_user_id),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
    .unwrap()
}

struct ResponseBody {
    status: StatusCode,
    data: Value,
}

fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("host clock after the epoch")
        .as_millis() as i64
}

async fn call(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    body: &Value,
) -> ResponseBody {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        "idempotency-key",
        HeaderValue::from_static("dag-test-command"),
    );
    let body = if body.is_null() {
        Bytes::new()
    } else {
        Bytes::from(serde_json::to_vec(body).unwrap())
    };
    let ctx = auth_ctx(7);
    let response = routes
        .handle(
            &method,
            path,
            query,
            &headers,
            body,
            Some(&ctx),
            "rid-dispatch",
        )
        .await
        .expect("native route claims the path");
    let status = response.status();
    let collected = response.into_body().collect().await.unwrap().to_bytes();
    let envelope: Value = serde_json::from_slice(&collected).unwrap_or(Value::Null);
    ResponseBody {
        status,
        data: envelope.get("data").cloned().unwrap_or(Value::Null),
    }
}

const PROJECT: &str = "/workspace/proj-alpha";

fn decision_doc(
    id: &str,
    node_id: &str,
    revision: u64,
    context: &str,
    expires_at_ms: i64,
) -> Value {
    json!({
        "decisionId": id,
        "ownerId": 7,
        "projectPath": PROJECT,
        "coordinatorConvId": "conv-c1",
        "taskNodeId": node_id,
        "category": "destructive_data_delete",
        "redlineEvidence": "DROP COLUMN legacy_blob (irreversible)",
        "questionTitle": "Drop legacy_blob column?",
        "options": [
            {"optionId": "keep", "label": "Keep column", "impactSummary": "Safe"},
            {"optionId": "drop", "label": "Drop column", "impactSummary": "Frees 8GB"}
        ],
        "timeoutFallback": {"mode": "skip_as_safe_noop", "fallback_note": "Kept legacy_blob intact"},
        "expectedDagRevision": revision,
        "contextSha256": context,
        "createdAtMs": 1000,
        "state": {"state": "pending_owner", "expires_at_ms": expires_at_ms,
                  "presenter_surface": "studio_unified_inbox"},
    })
}

fn node_doc(id: &str, revision: u64, directive: Option<&str>) -> Value {
    json!({
        "nodeId": id,
        "dagRevision": revision,
        "specFingerprint": format!("fp-{id}"),
        "sourceDirectiveId": directive,
        "title": id,
        "promptSpec": format!("Implement {id}"),
        "dependsOn": [],
        "unmetDepsCount": 0,
        "waveIndex": 0,
        "criticalPathWeight": 0,
        "readScopes": [],
        "writeScopes": [format!("src/{id}")],
        "allowRepoWideWrite": false,
        "allowBarrierDep": false,
        "acceptanceChecks": ["cargo test"],
        "resolvedDecisionNotes": [],
        "maxRetries": 1,
        "retryCount": 0,
        "state": {"status": "blocked",
                  "blocker": {"code": "WAIT_REDLINE_DECISION",
                              "decision_id": "dec-placeholder",
                              "expires_at_ms": 60_000}},
    })
}

fn head_state(revision: u64, node_ids: &[&str]) -> Value {
    json!({
        "dagPump": {
            "dagRevision": revision,
            "maxParallelSlots": 2,
            "nodeIds": node_ids,
            "updatedAtMs": 1_000,
        }
    })
}

/// Context fingerprint of the seeded project: revision + sorted node specs
/// (mirrors `tofu_project::dag_pump::compute_project_context_sha256`).
fn context_for(node_ids: &[&str], revision: u64) -> String {
    let mut nodes: Vec<String> = node_ids.iter().map(|id| format!("{id}:fp-{id}")).collect();
    nodes.sort();
    sha256_hex(format!("r{revision}|{}", nodes.join(",")).as_bytes())
}

/// Expiry of the seeded live card: 60 s after the current wall clock, so the
/// route's own `now_millis()` boundary reads it as live.
fn live_expiry_ms() -> i64 {
    wall_clock_ms() + 60_000
}

fn seeded_store() -> Arc<DispatchStore> {
    let store = DispatchStore::new();
    let context = context_for(&["ui-layout"], 2);
    store.seed_head(7, PROJECT, head_state(2, &["ui-layout"]), 1);
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "ui-layout",
        node_doc("ui-layout", 2, None),
    );
    store.seed(
        7,
        PROJECT,
        "decisions",
        "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        decision_doc(
            "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "ui-layout",
            2,
            &context,
            live_expiry_ms(),
        ),
    );
    // An expired and a context-mismatched card must never surface as live.
    store.seed(
        7,
        PROJECT,
        "decisions",
        "dec:expired00000000000000000000000",
        decision_doc(
            "dec:expired00000000000000000000000",
            "ui-layout",
            2,
            &context,
            500,
        ),
    );
    store.seed(
        7,
        PROJECT,
        "decisions",
        "dec:stale0000000000000000000000000",
        decision_doc(
            "dec:stale0000000000000000000000000",
            "ui-layout",
            1,
            "moved-context",
            live_expiry_ms(),
        ),
    );
    store
}

#[tokio::test]
async fn topology_board_projects_only_live_cards_and_does_not_write() {
    let store = seeded_store();
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let response = call(
        &routes,
        Method::GET,
        "/api/v4/projects/topology-board",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &Value::Null,
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let inbox = response.data["activeRedlineInbox"].as_array().unwrap();
    assert_eq!(inbox.len(), 1, "only the live card may be projected");
    assert_eq!(
        inbox[0]["decisionId"],
        json!("dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert_eq!(
        response.data["topology"]["saturation"]["waitingRedlineCount"],
        json!(1)
    );
    assert_eq!(
        response.data["topology"]["waves"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        response.data["contextSha256"],
        json!(context_for(&["ui-layout"], 2)),
        "the board publishes the fingerprint a redline proposal must bind"
    );
    assert_eq!(store.commits.load(Ordering::SeqCst), 0);
    assert_eq!(store.head_version(7, PROJECT), 1);
}

#[tokio::test]
async fn resolve_decision_commits_before_start_and_acknowledgement() {
    let store = seeded_store();
    let (routes, _port) = routes_with_effects(Arc::clone(&store));
    let response = call(
        &routes,
        Method::POST,
        "/api/v4/projects/decisions/dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/resolve",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "keep"}),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.data["decision"]["state"]["state"],
        json!("resolved_by_owner")
    );
    assert_eq!(store.commits.load(Ordering::SeqCst), 2);
    assert_eq!(store.head_version(7, PROJECT), 3);

    let (decision, _) = store.doc(
        7,
        PROJECT,
        "decisions",
        "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    assert_eq!(decision["state"]["state"], json!("resolved_by_owner"));
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "ui-layout");
    assert_eq!(node["state"]["status"], json!("running"));
    assert!(node["resolvedDecisionNotes"][0]
        .as_str()
        .unwrap()
        .contains("[OWNER_APPROVED_REDLINE]: Keep column"));
}

#[tokio::test]
async fn head_cas_retries_after_a_concurrent_conflict() {
    let store = seeded_store();
    store.fail_next_commits(2);
    let (routes, _port) = routes_with_effects(Arc::clone(&store));
    let response = call(
        &routes,
        Method::POST,
        "/api/v4/projects/decisions/dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/resolve",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "drop"}),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(store.commits.load(Ordering::SeqCst), 2);
    assert_eq!(store.head_version(7, PROJECT), 3);
}

#[tokio::test]
async fn memo_rework_emits_a_single_target_directive() {
    let store = seeded_store();
    let memo_id = "memo:0123456789abcdef01234567";
    store.seed(
        7,
        PROJECT,
        "decision_memos",
        memo_id,
        json!({
            "memoId": memo_id,
            "ownerId": 7,
            "projectPath": PROJECT,
            "dagRevision": 2,
            "taskNodeId": "ui-layout",
            "title": "Card density",
            "appliedDefaultOption": "Compact",
            "alternativeOptions": [
                {"optionId": "spacious", "label": "Spacious", "impactSummary": "More padding"}
            ],
            "reworkObjectiveTemplate": "Switch card layout to {option_label}",
            "createdAtMs": 1000,
            "status": {"status": "active_default_applied"},
        }),
    );
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let response = call(
        &routes,
        Method::POST,
        &format!("/api/v4/projects/memos/{memo_id}/rework"),
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "spacious"}),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let directive = &response.data["directive"];
    assert_eq!(
        directive["cleanObjective"],
        json!("Switch card layout to Spacious")
    );
    assert_eq!(directive["targetProjectPath"], json!(PROJECT));
    assert_eq!(
        response.data["memo"]["status"]["status"],
        json!("superseded_by_owner_rework")
    );

    let board = call(
        &routes,
        Method::GET,
        "/api/v4/projects/topology-board",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &Value::Null,
    )
    .await;
    assert_eq!(board.data["optimisticMemos"], json!([]));
    assert_eq!(board.data["recentDirectives"].as_array().unwrap().len(), 1);
    // The memo's rework directive is the only new document the CAS wrote.
    assert_eq!(store.head_version(7, PROJECT), 2);
}

#[tokio::test]
async fn revoking_a_directive_cancels_its_active_subtree() {
    let store = seeded_store();
    let directive_id = "dir:0123456789abcdef0123456789abcdef";
    let context = context_for(&["ui-layout"], 2);
    store.seed(
        7,
        PROJECT,
        "scoped_directives",
        directive_id,
        json!({
            "directiveId": directive_id,
            "ownerId": 7,
            "sourceRouterConvId": "conv-r0",
            "sourceTurnId": "turn-1",
            "targetProjectPath": PROJECT,
            "cleanObjective": "Enlarge login primary CTA",
            "constraints": [],
            "originKind": {"kind": "global_router_triage"},
            "createdAtMs": 900,
            "revokedAtMs": null,
            "revokeReason": null,
        }),
    );
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "ui-layout",
        node_doc("ui-layout", 2, Some(directive_id)),
    );
    store.seed(
        7,
        PROJECT,
        "decisions",
        "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        decision_doc(
            "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "ui-layout",
            2,
            &context,
            60_000,
        ),
    );

    let (routes, _port) = routes_with_effects(Arc::clone(&store));
    let response = call(
        &routes,
        Method::POST,
        &format!("/api/v4/projects/directives/{directive_id}/revoke"),
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"reason": "owner changed direction"}),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let revoked_at = response.data["directive"]["revokedAtMs"].as_i64().unwrap();
    assert!(
        revoked_at > 900,
        "revocation is stamped with the caller clock"
    );
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "ui-layout");
    assert_eq!(node["state"]["status"], json!("cancelled"));

    // A revoked directive is no longer "recent", and its pending card is gone
    // from the live inbox projection.
    let board = call(
        &routes,
        Method::GET,
        "/api/v4/projects/topology-board",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &Value::Null,
    )
    .await;
    assert_eq!(board.data["recentDirectives"], json!([]));
    assert_eq!(board.data["activeRedlineInbox"], json!([]));
}

#[tokio::test]
async fn sweeper_auto_resolves_expired_redline_with_its_fallback() {
    let store = seeded_store();
    let (routes, port) = routes_with_effects(Arc::clone(&store));
    // One millisecond past the seeded card's expiry.
    let changed = project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        live_expiry_ms() + 1,
    )
    .await
    .expect("sweep succeeds");
    assert_eq!(changed, 1);

    let (decision, _) = store.doc(
        7,
        PROJECT,
        "decisions",
        "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    assert_eq!(
        decision["state"]["state"],
        json!("auto_resolved_on_timeout")
    );
    assert_eq!(
        decision["state"]["applied_fallback"]["mode"],
        json!("skip_as_safe_noop")
    );
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "ui-layout");
    assert_eq!(node["state"]["status"], json!("succeeded"));
    assert_eq!(node["state"]["note"], json!("Kept legacy_blob intact"));

    // Nothing is live after the fallback; a second Tick is a no-op.
    let board = call(
        &routes,
        Method::GET,
        "/api/v4/projects/topology-board",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &Value::Null,
    )
    .await;
    assert_eq!(board.data["activeRedlineInbox"], json!([]));
    let commits_after_first = store.commits.load(Ordering::SeqCst);
    let changed = project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        live_expiry_ms() + 2,
    )
    .await
    .expect("second sweep succeeds");
    assert_eq!(changed, 0);
    assert_eq!(store.commits.load(Ordering::SeqCst), commits_after_first);
}

#[tokio::test]
async fn missing_project_path_and_unknown_option_are_rejected() {
    let store = seeded_store();
    let (routes, _port) = routes_with_effects(Arc::clone(&store));

    let missing = call(
        &routes,
        Method::GET,
        "/api/v4/projects/topology-board",
        None,
        &Value::Null,
    )
    .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);

    let bad_option = call(
        &routes,
        Method::POST,
        "/api/v4/projects/decisions/dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/resolve",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "not-an-option"}),
    )
    .await;
    assert_eq!(bad_option.status, StatusCode::BAD_REQUEST);
    assert_eq!(store.head_version(7, PROJECT), 1, "no partial write");
}

#[tokio::test]
async fn unauthorized_requests_never_touch_storage() {
    let store = seeded_store();
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let headers = HeaderMap::new();
    let response = routes
        .handle(
            &Method::GET,
            "/api/v4/projects/topology-board",
            Some("project_path=%2Fworkspace%2Fproj-alpha"),
            &headers,
            Bytes::new(),
            None,
            "rid-no-auth",
        )
        .await
        .expect("native route claims the path");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(store.head_version(7, PROJECT), 1);
}

#[tokio::test]
async fn served_openapi_document_declares_the_project_dispatch_endpoints() {
    let routes = NativeRoutes::with_store(DispatchStore::new() as Arc<dyn ApiStoragePort>);
    let headers = HeaderMap::new();
    let response = routes
        .handle(
            &Method::GET,
            "/api/v4/openapi.json",
            None,
            &headers,
            Bytes::new(),
            None,
            "rid-openapi",
        )
        .await
        .expect("openapi route is native");
    assert_eq!(response.status(), StatusCode::OK);
    let collected = response.into_body().collect().await.unwrap().to_bytes();
    let document: Value = serde_json::from_slice(&collected).expect("openapi JSON");
    for path in [
        "/api/v4/projects/topology-board",
        "/api/v4/projects/decisions/{decision_id}/resolve",
        "/api/v4/projects/memos/{memo_id}/rework",
        "/api/v4/projects/directives/{directive_id}/revoke",
    ] {
        assert!(
            document["paths"].get(path).is_some(),
            "served OpenAPI document is missing {path}"
        );
    }
    let schemas = &document["components"]["schemas"];
    for schema in [
        "ScopedDirective",
        "StoredRedlineDecision",
        "OptimisticDecisionMemo",
        "TopologyBoardSnapshot",
    ] {
        assert!(
            schemas.get(schema).is_some(),
            "served OpenAPI document is missing schema {schema}"
        );
    }
}

#[tokio::test]
async fn publishing_a_revision_writes_the_append_only_record_and_head_pointer() {
    let store = seeded_store();
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let result = project_dispatch_service::publish_dag_revision(
        &routes,
        7,
        PROJECT,
        3,
        &["ui-layout".to_owned(), "api".to_owned()],
        4,
        Some("dir:0123456789abcdef0123456789abcdef"),
        wall_clock_ms(),
    )
    .await
    .expect("revision published");
    assert_eq!(result["revisionId"], json!("rev:00000003"));
    assert_eq!(store.head_version(7, PROJECT), 2);

    let (record, version) = store.doc(7, PROJECT, "dag_revisions", "rev:00000003");
    assert_eq!(version, 1);
    assert_eq!(record["revision"], json!(3));
    assert_eq!(record["nodeIds"], json!(["ui-layout", "api"]));
    assert_eq!(
        record["sourceDirectiveId"],
        json!("dir:0123456789abcdef0123456789abcdef")
    );

    // The head pointer moved with the same CAS commit.
    let (head, _) = store
        .heads
        .lock()
        .unwrap()
        .get(&DispatchStore::project_key(7, PROJECT))
        .cloned()
        .unwrap();
    assert_eq!(head["state"]["dagPump"]["dagRevision"], json!(3));
    assert_eq!(head["state"]["dagPump"]["maxParallelSlots"], json!(4));
    assert_eq!(
        head["state"]["dagPump"]["nodeIds"],
        json!(["api", "ui-layout"])
    );

    // An identical republish after a conflict is an idempotent no-op.
    store.fail_next_commits(1);
    let again = project_dispatch_service::publish_dag_revision(
        &routes,
        7,
        PROJECT,
        3,
        &["ui-layout".to_owned(), "api".to_owned()],
        4,
        Some("dir:0123456789abcdef0123456789abcdef"),
        wall_clock_ms(),
    )
    .await
    .expect("identical revision replays");
    assert_eq!(again["replayed"], json!(true));
    let (record, version) = store.doc(7, PROJECT, "dag_revisions", "rev:00000003");
    assert_eq!(version, 1, "an immutable revision is written exactly once");
    assert_eq!(record["nodeIds"], json!(["ui-layout", "api"]));

    // A different payload under the same revision number is refused.
    let refused = project_dispatch_service::publish_dag_revision(
        &routes,
        7,
        PROJECT,
        3,
        &["ui-layout".to_owned()],
        4,
        None,
        wall_clock_ms() + 1,
    )
    .await
    .expect_err("a revision number is immutable");
    assert!(matches!(
        refused,
        project_dispatch_service::DispatchError::Conflict(_)
    ));
}

fn stalled_node_doc(
    id: &str,
    revision: u64,
    conversation_id: &str,
    lease_expires_at_ms: i64,
) -> Value {
    json!({
        "nodeId": id,
        "dagRevision": revision,
        "specFingerprint": format!("fp-{id}"),
        "sourceDirectiveId": null,
        "title": id,
        "promptSpec": format!("Implement {id}"),
        "dependsOn": [],
        "unmetDepsCount": 0,
        "waveIndex": 0,
        "criticalPathWeight": 0,
        "readScopes": [],
        "writeScopes": [format!("src/{id}")],
        "allowRepoWideWrite": false,
        "allowBarrierDep": false,
        "acceptanceChecks": ["cargo test"],
        "resolvedDecisionNotes": [],
        "maxRetries": 1,
        "retryCount": 0,
        "state": {"status": "running", "worker_conv_id": conversation_id,
                  "attempt_id": "attempt-1", "isolation": {"isolation": "shared_checkout_disjoint"},
                  "started_at_ms": 0, "lease_expires_at_ms": lease_expires_at_ms,
                  "step_count": 0, "last_tool_name": null, "touched_files_count": 0},
    })
}

/// A running node that already carries the no-progress bookkeeping, so a test
/// can choose how long the turn has been frozen.
fn progress_node_doc(
    id: &str,
    revision: u64,
    conversation_id: &str,
    lease_expires_at_ms: i64,
    last_progress_at_ms: i64,
    step_count: u32,
) -> Value {
    let mut doc = stalled_node_doc(id, revision, conversation_id, lease_expires_at_ms);
    doc["state"]["last_progress_at_ms"] = json!(last_progress_at_ms);
    doc["state"]["step_count"] = json!(step_count);
    doc
}

#[tokio::test]
async fn resolving_without_an_execution_owner_is_a_typed_503_and_writes_nothing() {
    let store = seeded_store();
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let response = call(
        &routes,
        Method::POST,
        "/api/v4/projects/decisions/dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/resolve",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "keep"}),
    )
    .await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(store.head_version(7, PROJECT), 1);
    let (decision, _) = store.doc(
        7,
        PROJECT,
        "decisions",
        "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    assert_eq!(decision["state"]["state"], json!("pending_owner"));
}

#[tokio::test]
async fn effects_are_applied_only_after_the_commit_won() {
    let store = seeded_store();
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);
    let response = call(
        &routes,
        Method::POST,
        "/api/v4/projects/decisions/dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/resolve",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "keep"}),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.data["effects"]["errors"], json!([]));
    assert_eq!(
        response.data["effects"]["spawned"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let calls = port.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "spawn");
    // The commit is durable (head revision 2) before the spawn is requested.
    assert_eq!(*port.head_at_call.lock().unwrap(), vec![2]);
    assert_eq!(store.head_version(7, PROJECT), 3);
}

#[tokio::test]
async fn a_commit_that_never_converges_applies_no_effects() {
    let store = seeded_store();
    store.fail_next_commits(project_dispatch_service::MAX_HEAD_CAS_RETRIES);
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);
    let response = call(
        &routes,
        Method::POST,
        "/api/v4/projects/decisions/dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/resolve",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({"chosenOptionId": "keep"}),
    )
    .await;

    assert_eq!(response.status, StatusCode::CONFLICT);
    assert!(
        port.calls().is_empty(),
        "a failed CAS must never start or abort a worker"
    );
    assert_eq!(store.head_version(7, PROJECT), 1);
    assert_eq!(store.commits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_sweeper_aborts_a_stalled_worker_and_spawns_the_requeued_node() {
    let now = wall_clock_ms();
    let store = DispatchStore::new();
    store.seed_head(7, PROJECT, head_state(2, &["stalled"]), 1);
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "stalled",
        stalled_node_doc("stalled", 2, "conv-stalled", now - 1),
    );
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);

    let changed = project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        now,
    )
    .await
    .expect("sweep succeeds");
    assert_eq!(changed, 1);

    let calls = port.calls();
    assert!(
        calls
            .iter()
            .any(|(kind, key)| kind == "abort" && key == "conv-stalled"),
        "the stalled worker conversation is aborted: {calls:?}"
    );
    assert!(
        calls.iter().any(|(kind, _)| kind == "spawn"),
        "the re-queued node is started in the same tick: {calls:?}"
    );
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "stalled");
    assert_eq!(node["state"]["status"], json!("running"));
}

/// Regression: the lease used to renew only on a tool step, so an attempt that
/// thought, generated, or wrote a long report for more than three minutes was
/// aborted mid-work with an empty answer. Executor progress now keeps the lease
/// alive even though no tool ran for five simulated minutes.
#[tokio::test]
async fn the_sweeper_keeps_a_tool_silent_but_progressing_worker_alive() {
    let now = 5_000_000i64;
    let store = DispatchStore::new();
    store.seed_head(7, PROJECT, head_state(2, &["progressing"]), 1);
    // Last tool step five minutes ago: the three-minute step lease is two
    // minutes overdue, but the execution owner still reports the attempt live.
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "progressing",
        stalled_node_doc("progressing", 2, "conv-progressing", now - 120_000),
    );
    let port = RecordingEffects::new(Arc::clone(&store));
    port.set_probe("active");
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);

    project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        now,
    )
    .await
    .expect("sweep succeeds");

    let calls = port.calls();
    assert!(
        !calls
            .iter()
            .any(|(kind, key)| kind == "abort" && key == "conv-progressing"),
        "a live, tool-silent attempt must never be aborted: {calls:?}"
    );
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "progressing");
    assert_eq!(node["state"]["status"], json!("running"));
    assert_eq!(
        node["state"]["lease_expires_at_ms"].as_i64(),
        Some(now + DEFAULT_WORKER_LEASE_TTL_MS),
        "the durable lease follows executor progress, not tool cadence: {node}"
    );
    assert_eq!(
        node["state"]["step_count"],
        json!(0),
        "a renewal is not a phantom tool step"
    );
}

/// The watchdog must keep working: an attempt that reports no progress at all
/// (stalled probe, expired step lease) is still aborted and requeued.
#[tokio::test]
async fn the_sweeper_still_aborts_a_worker_with_no_progress_at_all() {
    let now = 5_000_000i64;
    let store = DispatchStore::new();
    store.seed_head(7, PROJECT, head_state(2, &["dead"]), 1);
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "dead",
        stalled_node_doc("dead", 2, "conv-dead", now - 120_000),
    );
    let port = RecordingEffects::new(Arc::clone(&store));
    port.set_probe("stalled");
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);

    let changed = project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        now,
    )
    .await
    .expect("sweep succeeds");
    assert_eq!(changed, 1);

    let calls = port.calls();
    assert!(
        calls
            .iter()
            .any(|(kind, key)| kind == "abort" && key == "conv-dead"),
        "an attempt with no progress is aborted: {calls:?}"
    );
}

/// The lease renewal is what keeps a live attempt safe when the execution
/// owner's probe momentarily answers `Unknown` (a transient storage blip): the
/// attempt already proved progress, so a later probe gap must not abort it. On
/// the unpatched tree the lease stayed frozen at the last tool step and this
/// second tick aborted a working worker.
#[tokio::test]
async fn a_probe_gap_never_aborts_an_attempt_that_already_proved_progress() {
    let now = 5_000_000i64;
    let store = DispatchStore::new();
    store.seed_head(7, PROJECT, head_state(2, &["progressing"]), 1);
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "progressing",
        stalled_node_doc("progressing", 2, "conv-progressing", now - 120_000),
    );
    let port = RecordingEffects::new(Arc::clone(&store));
    port.set_probe("active");
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);

    project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        now,
    )
    .await
    .expect("first sweep succeeds");

    // The next tick cannot reach the execution owner (transient failure).
    port.set_probe("unknown");
    project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        now + 15_000,
    )
    .await
    .expect("second sweep succeeds");

    let calls = port.calls();
    assert!(
        !calls
            .iter()
            .any(|(kind, key)| kind == "abort" && key == "conv-progressing"),
        "progress already renewed the lease; a probe gap must not abort: {calls:?}"
    );
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "progressing");
    assert_eq!(node["state"]["status"], json!("running"));
}

/// The one death mode a healthy heartbeat cannot hide: the durable worker-job
/// claim is live for the whole run (`HeartbeatGuard` renews it every 20 s
/// against a 60 s lease) while the turn makes no forward progress at all — a
/// provider stream that never returns, or an infinite tool loop. Before the
/// no-progress budget this attempt was never aborted, because every probe said
/// `Active` and nothing ever expired.
#[tokio::test]
async fn the_sweeper_aborts_a_live_claim_whose_turn_makes_no_progress() {
    let admitted_at = 5_000_000i64;
    let store = DispatchStore::new();
    store.seed_head(7, PROJECT, head_state(2, &["wedged"]), 1);
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "wedged",
        progress_node_doc(
            "wedged",
            2,
            "conv-wedged",
            admitted_at + DEFAULT_WORKER_LEASE_TTL_MS,
            admitted_at,
            0,
        ),
    );
    let port = RecordingEffects::new(Arc::clone(&store));
    // The durable claim stays live and healthy for the entire run.
    port.set_probe("active");
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);

    let mut aborted_at = None;
    // Thirty simulated minutes of 15 s sweeps with no progress whatsoever.
    for tick in 0..=120u32 {
        let now = admitted_at + i64::from(tick) * 15_000;
        project_dispatch_service::sweep_active_projects(
            &routes,
            7,
            Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
            now,
        )
        .await
        .expect("sweep succeeds");
        if port
            .calls()
            .iter()
            .any(|(kind, key)| kind == "abort" && key == "conv-wedged")
        {
            aborted_at = Some(now);
            break;
        }
    }
    let aborted_at = aborted_at.expect(
        "a claim renewed forever by a heartbeat must not hide a wedged turn: no abort in 30 minutes",
    );
    let elapsed = aborted_at - admitted_at;
    assert!(
        elapsed <= WORKER_NO_PROGRESS_BUDGET_MS + 15_000,
        "the abort is bounded by the budget plus one tick, took {elapsed} ms"
    );
    assert!(
        elapsed > WORKER_NO_PROGRESS_BUDGET_MS,
        "the budget is not shortened: aborted after {elapsed} ms"
    );
}

/// The counterpart the budget must never break: a worker that calls no tool for
/// forty simulated minutes but keeps streaming assistant output is still
/// working, so it survives even though its `step_count` stays zero.
#[tokio::test]
async fn a_tool_silent_worker_that_keeps_generating_survives_the_no_progress_budget() {
    let admitted_at = 5_000_000i64;
    let store = DispatchStore::new();
    store.seed_head(7, PROJECT, head_state(2, &["generating"]), 1);
    store.seed(
        7,
        PROJECT,
        "task_nodes",
        "generating",
        progress_node_doc(
            "generating",
            2,
            "conv-generating",
            admitted_at + DEFAULT_WORKER_LEASE_TTL_MS,
            admitted_at,
            0,
        ),
    );
    let port = RecordingEffects::new(Arc::clone(&store));
    port.set_probe("active");
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);

    for tick in 0..=160u32 {
        let now = admitted_at + i64::from(tick) * 15_000;
        // Streamed assistant output: never a tool step, always progress.
        port.set_progress(u64::from(tick) * 512);
        project_dispatch_service::sweep_active_projects(
            &routes,
            7,
            Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
            now,
        )
        .await
        .expect("sweep succeeds");
        assert!(
            !port
                .calls()
                .iter()
                .any(|(kind, key)| kind == "abort" && key == "conv-generating"),
            "a generating worker must never be reaped (tick {tick})"
        );
    }
    let (node, _) = store.doc(7, PROJECT, "task_nodes", "generating");
    assert_eq!(node["state"]["status"], json!("running"));
    assert_eq!(
        node["state"]["step_count"],
        json!(0),
        "no tool ran, yet the attempt kept its node: {node}"
    );
}

#[tokio::test]
async fn a_coordinator_wake_is_delivered_once_after_the_commit() {
    let store = seeded_store();
    store.seed_coordinator(7, PROJECT, "conv-l1");
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);
    let effects = TransitionEffects {
        spawn_commands: Vec::new(),
        abort_commands: Vec::new(),
        coordinator_wake: Some(CoordinatorWakeSignal::DagAllTerminal {
            dag_revision: 2,
            succeeded_count: 1,
            failed_count: 0,
            cancelled_count: 0,
        }),
    };
    let report = project_dispatch_service::apply_transition_effects(
        &routes,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        7,
        PROJECT,
        effects,
    )
    .await;
    assert_eq!(report.wake.as_deref(), Some("dag_all_terminal"));
    assert_eq!(report.wake_target.as_deref(), Some("conv-l1"));
    assert!(report.errors.is_empty());
    assert_eq!(
        port.calls()
            .iter()
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>(),
        ["wake"]
    );
}

#[tokio::test]
async fn the_coordinator_wake_is_durably_delivered_at_most_once() {
    let store = seeded_store();
    store.seed_coordinator(7, PROJECT, "conv-l1");
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);
    let signal = CoordinatorWakeSignal::DagAllTerminal {
        dag_revision: 2,
        succeeded_count: 1,
        failed_count: 0,
        cancelled_count: 0,
    };
    let transition = |_snapshot: &mut project_dispatch_service::DispatchSnapshot| {
        Ok((
            (),
            TransitionEffects {
                spawn_commands: Vec::new(),
                abort_commands: Vec::new(),
                coordinator_wake: Some(signal.clone()),
            },
        ))
    };
    let (_, _, first) = project_dispatch_service::commit_dag_transition_with_effects(
        &routes,
        7,
        PROJECT,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        transition,
        None,
    )
    .await
    .expect("first wake commits its durable marker");
    assert_eq!(first.wake.as_deref(), Some("dag_all_terminal"));
    assert_eq!(first.wake_target.as_deref(), Some("conv-l1"));
    assert_eq!(store.head_version(7, PROJECT), 3);

    // A replay of the exact same transition finds the durable marker and does
    // not publish a revision or deliver a second wake.
    let (_, _, second) = project_dispatch_service::commit_dag_transition_with_effects(
        &routes,
        7,
        PROJECT,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        |_snapshot: &mut project_dispatch_service::DispatchSnapshot| {
            Ok((
                (),
                TransitionEffects {
                    spawn_commands: Vec::new(),
                    abort_commands: Vec::new(),
                    coordinator_wake: Some(signal.clone()),
                },
            ))
        },
        None,
    )
    .await
    .expect("replay is a no-op");
    assert_eq!(second.wake, None, "the wake must not repeat on replay");
    assert_eq!(store.head_version(7, PROJECT), 3);
    assert_eq!(store.commits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn duplicate_spawn_keys_in_one_transition_reach_the_port_once() {
    let store = seeded_store();
    let port = RecordingEffects::new(Arc::clone(&store));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_dispatch_effects(Arc::clone(&port) as Arc<dyn DispatchEffectPort>);
    let command = SpawnWorkerCommand {
        spawn_idempotency_key: "spw:0123456789abcdef0123456789abcdef".into(),
        node_id: "n1".into(),
        dag_revision: 2,
        wave_index: 0,
        isolation: tofu_project::write_lease_arbiter::WriteIsolationMode::ReadOnly,
        frozen_task_prompt: "Implement n1".into(),
        read_scopes: vec![],
        write_scopes: vec![],
        acceptance_checks: vec![],
        model: None,
    };
    let report = project_dispatch_service::apply_transition_effects(
        &routes,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        7,
        PROJECT,
        TransitionEffects {
            spawn_commands: vec![command.clone(), command],
            abort_commands: Vec::new(),
            coordinator_wake: None,
        },
    )
    .await;
    assert_eq!(report.spawned.len(), 1);
    assert_eq!(port.calls().len(), 1);
}

#[tokio::test]
async fn an_attached_but_missing_port_reports_every_dropped_effect() {
    let store = seeded_store();
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let report = project_dispatch_service::apply_transition_effects(
        &routes,
        None,
        7,
        PROJECT,
        TransitionEffects {
            spawn_commands: vec![SpawnWorkerCommand {
                spawn_idempotency_key: "spw:0123456789abcdef0123456789abcdef".into(),
                node_id: "n1".into(),
                dag_revision: 2,
                wave_index: 0,
                isolation: tofu_project::write_lease_arbiter::WriteIsolationMode::ReadOnly,
                frozen_task_prompt: "Implement n1".into(),
                read_scopes: vec![],
                write_scopes: vec![],
                acceptance_checks: vec![],
                model: None,
            }],
            abort_commands: Vec::new(),
            coordinator_wake: None,
        },
    )
    .await;
    assert_eq!(report.spawned.len(), 0);
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].contains("dispatch_effect_port_unavailable"));
}

#[tokio::test]
async fn archive_drains_an_admitted_dag_and_fences_new_work() {
    let store = DispatchStore::new();
    store.seed_coordinator(7, PROJECT, "conv-l1");
    let (routes, port) = routes_with_effects(Arc::clone(&store));
    let query = Some("project_path=%2Fworkspace%2Fproj-alpha");
    let dag = "/api/v4/projects/dags";
    let lifecycle = "/api/v4/project/coordination/lifecycle";

    let plan = json!({
        "expectedDagRevision": 0,
        "nodes": [
            {"nodeId":"first", "title":"Inspect", "promptSpec":"Inspect input", "model":"fixture"},
            {"nodeId":"next", "title":"Synthesize", "promptSpec":"Check output", "model":"fixture",
             "dependsOn":["first"], "acceptanceChecks":["claims cite the input"]}
        ],
    });
    let admitted = call(&routes, Method::POST, dag, query, &plan).await;
    assert_eq!(admitted.status, StatusCode::OK);
    assert_eq!(port.calls().len(), 1);
    let archive = json!({"action":"archive","expectedRevision":0,"reason":"Conclude project"});
    let result = call(&routes, Method::POST, lifecycle, query, &archive).await;
    assert_eq!(result.status, StatusCode::OK);
    assert_eq!(result.data["state"], "archiving");
    assert_eq!(result.data["openNodes"].as_array().unwrap().len(), 2);
    let repeated = call(&routes, Method::POST, lifecycle, query, &archive).await;
    assert_eq!(repeated.data["revision"], 1);
    let blocked = call(
        &routes,
        Method::POST,
        dag,
        query,
        &json!({
            "expectedDagRevision":1,"resumePaused":true,"nodes":plan["nodes"]
        }),
    )
    .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT);

    for node_id in ["first", "next"] {
        let (node, _) = store.doc(7, PROJECT, "task_nodes", node_id);
        let conversation = node["state"]["worker_conv_id"].as_str().unwrap();
        let attempt = node["state"]["attempt_id"].as_str().unwrap();
        project_dispatch_service::settle_dag_worker(
            &routes,
            7,
            PROJECT,
            project_dispatch_service::WorkerCompletion {
                dag_revision: 1,
                node_id,
                conversation_id: conversation,
                attempt_id: attempt,
                success: true,
                checkpoint_sha: None,
                detail: "",
            },
        )
        .await
        .unwrap();
    }
    let spawn_calls = port
        .calls()
        .into_iter()
        .filter(|(kind, _)| kind == "spawn")
        .count();
    let wake_calls = port
        .calls()
        .into_iter()
        .filter(|(kind, _)| kind == "wake")
        .count();
    assert_eq!(spawn_calls, 2);
    // Semantic acceptance check on `next` wakes the Coordinator instead of
    // leaving the node stranded in Verifying.
    assert_eq!(wake_calls, 1);
    let verification = call(&routes, Method::POST, "/api/v4/projects/dags/verify", query, &json!({
        "dagRevision":1,"nodeId":"next",
        "workerConversationId":store.doc(7, PROJECT, "task_nodes", "next").0["state"]["worker_conv_id"],
        "passed":true,"evidence":"Checked claims against the input"
    })).await;
    assert_eq!(verification.status, StatusCode::OK);
    let archived = call(&routes, Method::GET, lifecycle, query, &Value::Null).await;
    assert_eq!(archived.data["state"], "archived");
    assert_eq!(archived.data["openNodes"], json!([]));
}

#[tokio::test]
async fn main_coordinator_archives_only_with_current_grant_and_verified_revision() {
    let store = DispatchStore::new();
    let data = tempfile::tempdir().unwrap();
    let home = data.path().join("router").join("7");
    std::fs::create_dir_all(&home).unwrap();
    store.seed_coordinator(7, home.to_str().unwrap(), "main-lead");
    store.seed_coordinator(7, PROJECT, "project-lead");
    store.seed_head(7, PROJECT, head_state(2, &["done"]), 1);
    let mut terminal = node_doc("done", 2, None);
    terminal["state"] = json!({
        "status":"succeeded","worker_conv_id":"worker","landed_sha":null,
        "completed_at_ms":1,"note":"Validated fixture",
    });
    store.seed(7, PROJECT, "task_nodes", "done", terminal);
    let path = data.path().join("lifecycle_approvals.json");
    let mut approval = json!({"delegations":{"7":{
        "owner":7,"state":"granted","revision":1,
        "grantee":{"kind":"global_router","conversationId":"main-lead","bindingRevision":1,"tenant":null},
    }}});
    std::fs::write(&path, approval.to_string()).unwrap();
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(data.path().to_owned());
    let mut args = json!({
        "projectPath":PROJECT,"action":"archive","expectedRevision":0,"evidenceDagRevision":1,
        "reason":"Verified closure","idempotencyKey":"archive-autonomous",
    });
    assert!(project_dispatch_service::router_project_follow_up(
        &routes,
        7,
        "main-lead",
        "turn-archive",
        None,
        &args,
    )
    .await
    .is_err());
    args["evidenceDagRevision"] = json!(2);
    assert!(project_dispatch_service::router_project_follow_up(
        &routes,
        7,
        "project-lead",
        "turn-archive",
        None,
        &args,
    )
    .await
    .is_err());
    approval["delegations"]["7"]["state"] = json!("revoked");
    std::fs::write(&path, approval.to_string()).unwrap();
    assert!(project_dispatch_service::router_project_follow_up(
        &routes,
        7,
        "main-lead",
        "turn-archive",
        None,
        &args,
    )
    .await
    .is_err());
    approval["delegations"]["7"]["state"] = json!("granted");
    std::fs::write(path, approval.to_string()).unwrap();
    let archived = project_dispatch_service::router_project_follow_up(
        &routes,
        7,
        "main-lead",
        "turn-archive",
        None,
        &args,
    )
    .await
    .unwrap();
    assert_eq!(archived["state"], "archived");
}

#[tokio::test]
async fn recovery_replays_committed_spawn_under_its_original_attempt_identity() {
    let store = DispatchStore::new();
    store.seed_coordinator(7, PROJECT, "project-lead");
    let (routes, port) = routes_with_effects(Arc::clone(&store));
    port.fail_next_spawn.store(true, Ordering::SeqCst);
    let response = call(
        &routes,
        Method::POST,
        "/api/v4/projects/dags",
        Some("project_path=%2Fworkspace%2Fproj-alpha"),
        &json!({
            "expectedDagRevision":0,
            "nodes":[{"nodeId":"one","title":"Inspect","promptSpec":"Inspect","model":"fixture"}],
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.data["effects"]["errors"].as_array().unwrap().len(),
        1
    );
    let before = store.doc(7, PROJECT, "task_nodes", "one").0;
    assert_eq!(before["state"]["status"], "running");
    project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        wall_clock_ms(),
    )
    .await
    .unwrap();
    assert_eq!(port.calls().len(), 2);
    assert_eq!(port.calls()[0], port.calls()[1]);
    assert_eq!(store.doc(7, PROJECT, "task_nodes", "one").0, before);
    project_dispatch_service::sweep_active_projects(
        &routes,
        7,
        Some(Arc::clone(&port) as Arc<dyn DispatchEffectPort>),
        wall_clock_ms(),
    )
    .await
    .unwrap();
    assert_eq!(port.calls().len(), 2);
}

#[tokio::test]
async fn reconcile_flag_extends_running_dag_and_wait_failed_upstream_unblocks_next_dag() {
    let store = DispatchStore::new();
    store.seed_coordinator(7, PROJECT, "conv-l1");
    let (routes, port) = routes_with_effects(Arc::clone(&store));
    let query = Some("project_path=%2Fworkspace%2Fproj-alpha");
    let dag = "/api/v4/projects/dags";

    let plan1 = json!({
        "expectedDagRevision": 0,
        "nodes": [
            {"nodeId": "root", "title": "Root", "promptSpec": "Do root", "model": "fixture", "maxRetries": 0},
            {"nodeId": "leaf", "title": "Leaf", "promptSpec": "Do leaf", "model": "fixture", "dependsOn": ["root"], "allowBarrierDep": true}
        ],
    });
    assert_eq!(
        call(&routes, Method::POST, dag, query, &plan1).await.status,
        StatusCode::OK
    );

    let plan_reconcile = json!({
        "expectedDagRevision": 1,
        "reconcile": true,
        "nodes": [
            {"nodeId": "root", "title": "Root", "promptSpec": "Do root", "model": "fixture", "maxRetries": 0},
            {"nodeId": "leaf", "title": "Leaf", "promptSpec": "Do leaf", "model": "fixture", "dependsOn": ["root"], "allowBarrierDep": true},
            {"nodeId": "side", "title": "Side", "promptSpec": "Run in parallel", "model": "fixture"}
        ],
    });
    let res = call(&routes, Method::POST, dag, query, &plan_reconcile).await;
    assert_eq!(res.status, StatusCode::OK);
    let spawns: Vec<_> = port
        .calls()
        .into_iter()
        .filter(|(k, _)| k == "spawn")
        .collect();
    assert_eq!(spawns.len(), 2);

    let (root_doc, _) = store.doc(7, PROJECT, "task_nodes", "root");
    project_dispatch_service::settle_dag_worker(
        &routes,
        7,
        PROJECT,
        project_dispatch_service::WorkerCompletion {
            dag_revision: 2,
            node_id: "root",
            conversation_id: root_doc["state"]["worker_conv_id"].as_str().unwrap(),
            attempt_id: root_doc["state"]["attempt_id"].as_str().unwrap(),
            success: false,
            checkpoint_sha: None,
            detail: "compile error",
        },
    )
    .await
    .unwrap();
    let (side_doc, _) = store.doc(7, PROJECT, "task_nodes", "side");
    project_dispatch_service::settle_dag_worker(
        &routes,
        7,
        PROJECT,
        project_dispatch_service::WorkerCompletion {
            dag_revision: 2,
            node_id: "side",
            conversation_id: side_doc["state"]["worker_conv_id"].as_str().unwrap(),
            attempt_id: side_doc["state"]["attempt_id"].as_str().unwrap(),
            success: true,
            checkpoint_sha: None,
            detail: "",
        },
    )
    .await
    .unwrap();

    let fresh = json!({
        "expectedDagRevision": 2,
        "nodes": [
            {"nodeId": "retry_root", "title": "Retry", "promptSpec": "Fixed approach", "model": "fixture"}
        ],
    });
    assert_eq!(
        call(&routes, Method::POST, dag, query, &fresh).await.status,
        StatusCode::OK
    );
}
