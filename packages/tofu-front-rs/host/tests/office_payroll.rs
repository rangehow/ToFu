//! Integration tests for `GET /api/v4/router/office/payroll`:
//! authn, date validation, real multi-department pricing attribution,
//! and exact `(rev, updated_at)` invalidation caching.

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

struct PayrollMockStore {
    turn_usage_calls: AtomicUsize,
    worker_rev: Mutex<u64>,
}

impl PayrollMockStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            turn_usage_calls: AtomicUsize::new(0),
            worker_rev: Mutex::new(1),
        })
    }

    fn bump_worker_rev(&self) {
        let mut rev = self.worker_rev.lock().unwrap();
        *rev += 1;
    }
}

impl ApiStoragePort for PayrollMockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let rev = *self.worker_rev.lock().unwrap();
        match operation {
            "record.get" => Ok(Value::Null),
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ns == "project.coordination.binding.v1" {
                    return Ok(json!([
                        {
                            "key": "1:proj-tofu",
                            "version": 1,
                            "value": {
                                "user_id": 1,
                                "projectPath": "/workspace/tofu",
                                "conversationId": "lead-tofu"
                            }
                        }
                    ]));
                }
                Ok(json!([]))
            }
            "conversation.list" => Ok(json!({
                "items": [
                    {
                        "id": "lead-tofu",
                        "title": "ToFu Lead",
                        "rev": 3,
                        "updatedAt": 1_800_000_000_000_i64,
                        "msgCount": 4,
                        "settings": { "projectPath": "/workspace/tofu" }
                    },
                    {
                        "id": "worker-1",
                        "title": "[PERF] Optimize canvas",
                        "rev": rev,
                        "updatedAt": 1_800_000_000_500_i64 + rev as i64,
                        "msgCount": 2,
                        "settings": { "coordinatorId": "lead-tofu", "projectPath": "/workspace/tofu" }
                    },
                    {
                        "id": "chat-personal",
                        "title": "Personal brainstorm",
                        "rev": 1,
                        "updatedAt": 1_800_000_001_000_i64,
                        "msgCount": 2,
                        "settings": {}
                    }
                ]
            })),
            "conversation.turn_usage" => {
                self.turn_usage_calls.fetch_add(1, Ordering::SeqCst);
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                match cid {
                    "lead-tofu" => Ok(json!({
                        "turns": [{
                            "model": "claude-sonnet-4-5",
                            "apiRounds": [{
                                "model": "claude-sonnet-4-5",
                                "usage": {
                                    "input_tokens": 50_000,
                                    "output_tokens": 10_000,
                                    "cache_read_input_tokens": 200_000
                                }
                            }]
                        }]
                    })),
                    "worker-1" => Ok(json!({
                        "turns": [{
                            "model": "claude-sonnet-4-5",
                            "usage": {
                                "input_tokens": 20_000 * rev as i64,
                                "output_tokens": 5_000 * rev as i64
                            }
                        }]
                    })),
                    "chat-personal" => Ok(json!({
                        "turns": [{
                            "model": "claude-sonnet-4-5",
                            "usage": {
                                "input_tokens": 5_000,
                                "output_tokens": 1_000
                            }
                        }]
                    })),
                    _ => Ok(json!({ "turns": [] })),
                }
            }
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _idempotency_key: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }
}

fn principal(owner: i64) -> AuthContext {
    let mut scopes = BTreeSet::new();
    scopes.insert("conversations".to_owned());
    AuthContext {
        key_id: "test-key".to_owned(),
        name: "test-key".to_owned(),
        scopes,
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: Some("default".to_owned()),
    }
}

async fn read_body_json(resp: http::Response<tofu_front_host::BoxBody>) -> Value {
    use http_body_util::BodyExt;
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn office_payroll_enforces_auth_and_validates_date() {
    let routes = NativeRoutes::with_store(PayrollMockStore::new());
    let unauth = routes
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            None,
            "req-unauth",
        )
        .await
        .expect("route handled");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let auth = principal(1);
    let bad_date = routes
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-02-30"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-bad-date",
        )
        .await
        .expect("route handled");
    assert_eq!(bad_date.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn office_payroll_aggregates_departments_and_caches_by_exact_revision() {
    let store = PayrollMockStore::new();
    let routes = NativeRoutes::with_store(store.clone());
    let auth = principal(1);

    let first = routes
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-12-13"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-1",
        )
        .await
        .expect("payroll route");
    assert_eq!(first.status(), StatusCode::OK);
    let first_json = read_body_json(first).await;
    let data = &first_json["data"];
    assert_eq!(data["contract"], "tofu.office-payroll/v1");
    assert_eq!(data["date"], "2026-12-13");
    assert_eq!(data["partial"], false);
    assert_eq!(data["company"]["activeConversations"], 3);
    assert_eq!(store.turn_usage_calls.load(Ordering::SeqCst), 3);

    let depts = data["departments"].as_array().expect("departments array");
    assert_eq!(depts.len(), 2);
    assert_eq!(depts[0]["key"], "/workspace/tofu");
    assert_eq!(depts[0]["kind"], "project");
    assert_eq!(depts[0]["coordinatorId"], "lead-tofu");
    assert_eq!(depts[0]["staffCount"], 2);
    assert!(depts[0]["costCny"].as_f64().unwrap() > 0.0);
    assert!(depts[0]["cacheSavingsCny"].as_f64().unwrap() > 0.0);
    assert!(depts[0]["cacheHitRate"].as_f64().unwrap() > 0.5);
    assert_eq!(depts[1]["key"], "__personal__");
    assert_eq!(depts[1]["kind"], "personal");
    let first_total = data["company"]["costCny"].as_f64().unwrap();

    // Second read with unchanged revisions must reuse cache with zero extra turn_usage calls.
    let second = routes
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-12-13"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-2",
        )
        .await
        .expect("payroll route");
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(store.turn_usage_calls.load(Ordering::SeqCst), 3);

    // Advancing worker-1 revision invalidates ONLY worker-1 (1 extra turn_usage call) and raises payroll.
    store.bump_worker_rev();
    let third = routes
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-12-13"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-3",
        )
        .await
        .expect("payroll route");
    assert_eq!(third.status(), StatusCode::OK);
    assert_eq!(store.turn_usage_calls.load(Ordering::SeqCst), 4);
    let third_json = read_body_json(third).await;
    assert!(third_json["data"]["company"]["costCny"].as_f64().unwrap() > first_total);
}
