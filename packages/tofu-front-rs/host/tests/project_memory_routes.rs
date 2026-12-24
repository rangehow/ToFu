//! HTTP-level integration tests for `/api/v4/project/memory*` routes:
//! CRUD with optimistic revision CAS, fail-closed secret refusal, supersede,
//! soft-delete + tombstone + restore + purge, online Coordinator compaction
//! sync (`archive_snapshot` + `rule_board` mirror), and portable server-migration
//! export/import.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::{HeaderValue, CONTENT_TYPE};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

#[path = "support/strict_storage.rs"]
mod strict_storage;

struct FakeMemoryStorage {
    project_path: String,
    bound_conv: Option<String>,
    episodes: Vec<Value>,
    rule_board: Value,
    mirrored_rule_mutations: Mutex<Vec<Value>>,
    unexpected_ops: Mutex<Vec<String>>,
}

impl Drop for FakeMemoryStorage {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let unexpected = self.unexpected_ops.lock().unwrap().clone();
        assert!(
            unexpected.is_empty(),
            "FakeMemoryStorage observed unexpected storage operations: {unexpected:?}"
        );
    }
}

impl ApiStoragePort for FakeMemoryStorage {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        strict_storage::assert_query_operation(operation);
        match operation {
            "record.get" => {
                if let Some(conv_id) = &self.bound_conv {
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    if key.is_empty() || key.starts_with("42:") || !key.contains(':') {
                        return Ok(json!({
                            "version": 1,
                            "value": {
                                "user_id": 42,
                                "projectPath": self.project_path,
                                "conversationId": conv_id,
                            }
                        }));
                    }
                }
                Ok(Value::Null)
            }
            "conversation.get" => Ok(json!({
                "settings": { "projectPath": self.project_path }
            })),
            "turn.compaction.load_slice" => {
                let kind = payload.get("kind").and_then(Value::as_str);
                assert_eq!(
                    kind,
                    Some("archive_snapshot"),
                    "unexpected compaction slice kind in FakeMemoryStorage: {kind:?}"
                );
                let after_ep = payload
                    .get("after_episode_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let episodes: Vec<Value> = self
                    .episodes
                    .iter()
                    .filter(|ep| {
                        ep.get("episode_id").and_then(Value::as_u64).unwrap_or(0) > after_ep
                    })
                    .cloned()
                    .collect();
                let latest_ep = self
                    .episodes
                    .iter()
                    .filter_map(|ep| ep.get("episode_id").and_then(Value::as_u64))
                    .max()
                    .unwrap_or(0);
                Ok(json!({
                    "episodes": episodes,
                    "eras": [],
                    "rule_board": self.rule_board,
                    "rule_board_revision": 1,
                    "latest_episode_id": latest_ep,
                    "latest_era_id": 0,
                }))
            }
            other => {
                self.unexpected_ops
                    .lock()
                    .unwrap()
                    .push(format!("query:{other}"));
                panic!("unexpected FakeMemoryStorage query operation: {other} payload={payload:?}")
            }
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        strict_storage::assert_command_operation(operation);
        match operation {
            "turn.rule_board.mutate" => {
                self.mirrored_rule_mutations
                    .lock()
                    .unwrap()
                    .push(Value::Object(payload.clone()));
                Ok(json!({ "ok": true }))
            }
            other => {
                self.unexpected_ops
                    .lock()
                    .unwrap()
                    .push(format!("command:{other}"));
                panic!(
                    "unexpected FakeMemoryStorage command operation: {other} payload={payload:?}"
                )
            }
        }
    }
}

fn owner_principal() -> AuthContext {
    AuthContext {
        key_id: "owner-key".into(),
        name: "owner".into(),
        scopes: ["projects", "conversations"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(42),
        account_user_id: "42".into(),
        tenant_id: None,
    }
}

async fn call_full(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    body: Option<Value>,
    principal: Option<&AuthContext>,
) -> (StatusCode, HeaderMap, Value) {
    let mut headers = HeaderMap::new();
    let bytes = if let Some(val) = body {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Bytes::from(val.to_string())
    } else {
        Bytes::new()
    };
    let resp = routes
        .handle(
            &method,
            path,
            query,
            &headers,
            bytes,
            principal,
            "proj-mem-route-test",
        )
        .await
        .expect("project memory route must be registered");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, resp_headers, parsed)
}

async fn call_json(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    body: Option<Value>,
    principal: Option<&AuthContext>,
) -> (StatusCode, Value) {
    let (status, _headers, parsed) = call_full(routes, method, path, query, body, principal).await;
    let unwrapped = parsed.get("data").cloned().unwrap_or(parsed);
    (status, unwrapped)
}

fn assert_problem(
    status: StatusCode,
    headers: &HeaderMap,
    body: &Value,
    expected_status: StatusCode,
    expected_code: &str,
) {
    assert_eq!(status, expected_status, "body={body}");
    assert_eq!(
        headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "application/problem+json",
        "expected RFC 7807 content-type, body={body}"
    );
    assert_eq!(body["status"], expected_status.as_u16(), "body={body}");
    assert_eq!(body["code"], expected_code, "body={body}");
    assert!(
        body["detail"].as_str().is_some_and(|s| !s.is_empty()),
        "expected non-empty problem detail, body={body}"
    );
    assert_eq!(body["requestId"], "proj-mem-route-test", "body={body}");
}

#[tokio::test]
async fn project_memory_http_lifecycle_cas_secret_sync_and_migration() {
    let source_ws = tempfile::tempdir().unwrap();
    let target_ws = tempfile::tempdir().unwrap();
    let src_path = source_ws.path().to_string_lossy().to_string();
    let dst_path = target_ws.path().to_string_lossy().to_string();

    let storage = Arc::new(FakeMemoryStorage {
        project_path: src_path.clone(),
        bound_conv: Some("coord-live-1".into()),
        episodes: vec![json!({
            "episode_id": 1,
            "covered_seq_range": [1, 10],
            "objective_narrative": "Selected repo-native .tofu/memory/ authority.",
            "pinned_decisions": ["Store project memory in .tofu/memory/ Markdown files"],
            "rejected_alternatives": ["Never rely on host-local SQLite for project portability"],
            "touched_files_and_symbols": ["packages/tofu-memory/src/project_memory/mod.rs"],
            "unresolved_threads": ["Add MCP stdio server"],
            "anchor_terms": ["project_memory", "portable"]
        })],
        rule_board: json!({
            "build.rust_only": "Never reintroduce Python tooling"
        }),
        mirrored_rule_mutations: Mutex::new(Vec::new()),
        unexpected_ops: Mutex::new(Vec::new()),
    });
    let routes = NativeRoutes::with_store(storage.clone());
    let auth = owner_principal();

    // 1. Auth boundary & missing path validation (RFC 7807 envelopes)
    let (status, headers, problem) = call_full(
        &routes,
        Method::GET,
        "/api/v4/project/memory",
        None,
        None,
        None,
    )
    .await;
    assert_problem(
        status,
        &headers,
        &problem,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
    );

    let (status, headers, problem) = call_full(
        &routes,
        Method::GET,
        "/api/v4/project/memory",
        None,
        None,
        Some(&auth),
    )
    .await;
    assert_problem(
        status,
        &headers,
        &problem,
        StatusCode::BAD_REQUEST,
        "bad_request",
    );

    // 2. Initial read on uninitialized project
    let query_src = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", &src_path)
        .finish();
    let (status, snap0) = call_json(
        &routes,
        Method::GET,
        "/api/v4/project/memory",
        Some(&query_src),
        None,
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap0["initialized"], false);
    assert_eq!(snap0["boundCoordinatorConversationId"], "coord-live-1");

    // 3. Fail-closed secret gate rejects API keys with RFC 7807 problem
    let (status, headers, secret_err) = call_full(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "create",
            "kind": "context",
            "title": "Leaked key test",
            "body": "Use token sk-proj-abcdefghijklmnopqrstuvwxyz1234567890 in prod"
        })),
        Some(&auth),
    )
    .await;
    assert_problem(
        status,
        &headers,
        &secret_err,
        StatusCode::BAD_REQUEST,
        "memory_secret_refused",
    );
    assert!(
        secret_err["detail"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("secret"),
        "expected secret error, got {secret_err}"
    );

    // 4. Create owner-locked decision, test CAS conflict (409) and valid update
    let (status, created) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "create",
            "kind": "decision",
            "title": "Single authority is .tofu/memory/",
            "body": "Keep Markdown cards in .tofu/memory/ so any agent can read them.",
            "tags": ["architecture"]
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let card_id = created["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["result"]["revision"], 1);
    assert_eq!(created["result"]["owner_locked"], true);

    let (status, headers, conflict_err) = call_full(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "update",
            "id": card_id,
            "expectedRevision": 99,
            "title": "Stale edit"
        })),
        Some(&auth),
    )
    .await;
    assert_problem(
        status,
        &headers,
        &conflict_err,
        StatusCode::CONFLICT,
        "memory_revision_conflict",
    );

    let (status, updated) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "update",
            "id": card_id,
            "expectedRevision": 1,
            "body": "Updated rationale for .tofu/memory/."
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["result"]["revision"], 2);

    // Read back via GET to verify the updated card persisted on disk.
    let (status, snap_after_update) = call_json(
        &routes,
        Method::GET,
        "/api/v4/project/memory",
        Some(&query_src),
        None,
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap_after_update["initialized"], true);
    let persisted_card = snap_after_update["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == card_id)
        .expect("updated decision card must be persisted on GET read-back");
    assert_eq!(persisted_card["revision"], 2);
    assert_eq!(
        persisted_card["body"],
        "Updated rationale for .tofu/memory/."
    );

    // 5. Online Coordinator compaction backfill sync + rule mirror
    let (status, synced) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory/sync",
        None,
        Some(json!({ "path": src_path })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(synced["conversationId"], "coord-live-1");
    assert!(
        !synced["report"]["created_ids"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected crystallized cards from online compaction episode"
    );
    assert_eq!(synced["report"]["rules_synced"], 1);
    assert!(
        synced["snapshot"]["counts"]["pendingReview"]
            .as_u64()
            .unwrap()
            >= 1
    );

    // Owner rule mutation mirrors back to bound Coordinator's RuleBoard
    let (status, _) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "rule",
            "op": "set",
            "key": "deploy.verify",
            "value": "Run make ci before deploy"
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    {
        let mirrored = storage.mirrored_rule_mutations.lock().unwrap();
        assert_eq!(mirrored.len(), 1);
        assert_eq!(mirrored[0]["key"], "deploy.verify");
        assert_eq!(mirrored[0]["conversation_id"], "coord-live-1");
    }

    // 6. Soft-delete, restore, delete again, and export/import onto a fresh workspace (server migration)
    let (status, deleted) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "delete",
            "id": card_id,
            "expectedRevision": 2,
            "reason": "superseded during test"
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["snapshot"]["counts"]["trash"], 1);

    let (status, restored) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        Some(json!({
            "path": src_path,
            "action": "restore",
            "id": card_id
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restored["snapshot"]["counts"]["trash"], 0);

    // Export portable bundle from source workspace
    let (status, exported) = call_json(
        &routes,
        Method::GET,
        "/api/v4/project/memory/export",
        Some(&query_src),
        None,
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let bundle = exported["bundle"].clone();
    assert!(bundle.is_object());

    // Import portable bundle into brand-new target workspace
    let (status, imported) = call_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory/import",
        None,
        Some(json!({
            "path": dst_path,
            "bundle": bundle
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(imported["report"]["items_imported"].as_u64().unwrap() >= 2);
    assert_eq!(
        imported["snapshot"]["manifest"]["project_uid"],
        exported["bundle"]["project_uid"]
    );

    // Read back imported project memory from target workspace via GET.
    let query_dst = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", &dst_path)
        .finish();
    let (status, dst_snap) = call_json(
        &routes,
        Method::GET,
        "/api/v4/project/memory",
        Some(&query_dst),
        None,
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dst_snap["initialized"], true);
    assert_eq!(
        dst_snap["manifest"]["project_uid"],
        exported["bundle"]["project_uid"]
    );
    assert!(
        dst_snap["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == card_id),
        "imported decision card must be readable from target workspace"
    );
}
