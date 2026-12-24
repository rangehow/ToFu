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

struct DurablePayrollStore {
    turn_usage_calls: AtomicUsize,
    records: Mutex<std::collections::HashMap<(String, String), (u64, Value)>>,
    worker_rev: Mutex<u64>,
    usd_to_cny: Mutex<f64>,
}

impl DurablePayrollStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            turn_usage_calls: AtomicUsize::new(0),
            records: Mutex::new(std::collections::HashMap::new()),
            worker_rev: Mutex::new(1),
            usd_to_cny: Mutex::new(7.2),
        })
    }

    fn bump_worker_rev(&self) {
        *self.worker_rev.lock().unwrap() += 1;
    }

    fn set_usd_to_cny(&self, rate: f64) {
        *self.usd_to_cny.lock().unwrap() = rate;
    }

    fn reset_turn_usage_calls(&self) -> usize {
        self.turn_usage_calls.swap(0, Ordering::SeqCst)
    }
}

impl ApiStoragePort for DurablePayrollStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let rev = *self.worker_rev.lock().unwrap();
        let day_ts = 1_781_503_200_000_i64; // 2026-06-15T06:00:00Z (inside 2026-06-15 in UTC-5..UTC+12)
        match operation {
            "record.get" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                if ns == "pricing_cache" && key == "pricing" {
                    let rate = *self.usd_to_cny.lock().unwrap();
                    return Ok(json!({
                        "key": key,
                        "version": 1,
                        "value": { "usdToCny": rate }
                    }));
                }
                let guard = self.records.lock().unwrap();
                if let Some((ver, val)) = guard.get(&(ns.to_owned(), key.to_owned())) {
                    return Ok(json!({
                        "key": key,
                        "version": ver,
                        "value": val
                    }));
                }
                Ok(Value::Null)
            }
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                if ns == "project.coordination.binding.v1" {
                    if !prefix.is_empty() && !"1:proj-tofu".starts_with(prefix) {
                        return Ok(json!([]));
                    }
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
                let guard = self.records.lock().unwrap();
                let mut rows = Vec::new();
                for ((rns, rkey), (ver, val)) in guard.iter() {
                    if rns == ns && rkey.starts_with(prefix) {
                        rows.push(json!({
                            "key": rkey,
                            "version": ver,
                            "value": val
                        }));
                    }
                }
                Ok(Value::Array(rows))
            }
            "conversation.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                if owner != 1 {
                    return Ok(json!({ "items": [] }));
                }
                Ok(json!({
                    "items": [
                        {
                            "id": "empty-snake",
                            "title": "Empty snake_case row",
                            "rev": 0,
                            "created_at": day_ts,
                            "updated_at": day_ts,
                            "msg_count": 0,
                            "settings": {}
                        },
                        {
                            "id": "rev-zero-chat",
                            "title": "Zero-rev chat",
                            "rev": 0,
                            "created_at": day_ts,
                            "updated_at": day_ts + 100,
                            "msg_count": 2,
                            "settings": {}
                        },
                        {
                            "id": "lead-tofu",
                            "title": "ToFu Lead",
                            "rev": 3,
                            "created_at": day_ts,
                            "updated_at": day_ts + 200,
                            "msg_count": 4,
                            "settings": { "projectPath": "/workspace/tofu" }
                        },
                        {
                            "id": "worker-1",
                            "title": "[PERF] Durable payroll",
                            "rev": rev,
                            "created_at": day_ts,
                            "updated_at": day_ts + 300 + rev as i64,
                            "msg_count": 2,
                            "settings": { "coordinatorId": "lead-tofu", "projectPath": "/workspace/tofu" }
                        }
                    ]
                }))
            }
            "conversation.turn_usage" => {
                self.turn_usage_calls.fetch_add(1, Ordering::SeqCst);
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                match cid {
                    "empty-snake" => {
                        panic!("msg_count: 0 conversation must be skipped without turn_usage RPC")
                    }
                    "rev-zero-chat" => Ok(json!({
                        "turns": [{
                            "timestamp": day_ts + 100,
                            "model": "claude-sonnet-4-5",
                            "usage": {
                                "input_tokens": 10_000,
                                "output_tokens": 2_000
                            }
                        }]
                    })),
                    "lead-tofu" => Ok(json!({
                        "turns": [{
                            "timestamp": day_ts + 200,
                            "model": "claude-sonnet-4-5",
                            "apiRounds": [{
                                "model": "claude-sonnet-4-5",
                                "usage": {
                                    "input_tokens": 40_000,
                                    "output_tokens": 8_000,
                                    "cache_read_input_tokens": 100_000
                                }
                            }]
                        }]
                    })),
                    "worker-1" => Ok(json!({
                        "turns": [{
                            "timestamp": day_ts + 300,
                            "model": "claude-sonnet-4-5",
                            "usage": {
                                "input_tokens": 20_000 * rev as i64,
                                "output_tokens": 5_000 * rev as i64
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
        operation: &str,
        payload: &Map<String, Value>,
        _idempotency_key: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "record.put" {
            let ns = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let val = payload.get("value").cloned().unwrap_or(Value::Null);
            let expected = payload.get("expected_version").and_then(Value::as_u64);
            let mut guard = self.records.lock().unwrap();
            let cur_ver = guard
                .get(&(ns.clone(), key.clone()))
                .map(|(v, _)| *v)
                .unwrap_or(0);
            if let Some(exp) = expected {
                if cur_ver != exp {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version mismatch",
                        false,
                        None,
                        Some("record.put".to_owned()),
                    ));
                }
            }
            let next_ver = cur_ver + 1;
            guard.insert((ns, key), (next_ver, val));
            return Ok(json!({ "version": next_ver }));
        }
        Ok(Value::Null)
    }
}

#[tokio::test]
async fn office_payroll_durable_projection_survives_restart_handles_rev_zero_and_invalidates_on_pricing_change(
) {
    let store = DurablePayrollStore::new();
    let auth = principal(1);

    // 1. Cold first scan: skips `empty-snake` (msg_count: 0), scans 3 non-empty convs (including rev == 0).
    let routes_a = NativeRoutes::with_store(store.clone());
    let first = routes_a
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-06-15"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-cold",
        )
        .await
        .expect("payroll route");
    assert_eq!(first.status(), StatusCode::OK);
    let first_body = read_body_json(first).await;
    assert_eq!(first_body["data"]["partial"], false);
    assert_eq!(first_body["data"]["company"]["activeConversations"], 3);
    assert_eq!(store.reset_turn_usage_calls(), 3);
    let first_cost = first_body["data"]["company"]["costCny"].as_f64().unwrap();
    assert!(first_cost > 0.0);

    // Flush background day-projection write before inspecting durable storage / simulating restart.
    routes_a.flush_office_payroll_persistence().await;

    // Verify durable record persisted under explicit owner-scoped key.
    {
        let guard = store.records.lock().unwrap();
        assert!(
            guard.contains_key(&(
                "office.payroll.day_projection.v1".to_owned(),
                "1:2026-06-15".to_owned()
            )),
            "durable projection must be persisted under owner-scoped key"
        );
    }

    // 2. Simulated process restart (brand-new NativeRoutes with empty RAM cache):
    //    must hydrate from durable projection with ZERO turn_usage RPCs (including rev == 0!).
    let routes_b = NativeRoutes::with_store(store.clone());
    let after_restart = routes_b
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-06-15"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-restart",
        )
        .await
        .expect("payroll route");
    assert_eq!(after_restart.status(), StatusCode::OK);
    let restart_body = read_body_json(after_restart).await;
    assert_eq!(
        store.reset_turn_usage_calls(),
        0,
        "cold-after-restart hit must issue 0 turn_usage RPCs"
    );
    assert_eq!(
        restart_body["data"]["company"]["costCny"],
        first_body["data"]["company"]["costCny"]
    );
    assert_eq!(restart_body["data"]["company"]["activeConversations"], 3);

    // 3. Bump ONLY worker-1 revision + restart again: must scan ONLY 1 conversation!
    store.bump_worker_rev();
    let routes_c = NativeRoutes::with_store(store.clone());
    let after_one_change = routes_c
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-06-15"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-one-change",
        )
        .await
        .expect("payroll route");
    assert_eq!(after_one_change.status(), StatusCode::OK);
    let one_change_body = read_body_json(after_one_change).await;
    assert_eq!(
        store.reset_turn_usage_calls(),
        1,
        "single changed conversation must scan only 1 conversation even after restart"
    );
    let cost_after_bump = one_change_body["data"]["company"]["costCny"]
        .as_f64()
        .unwrap();
    assert!(cost_after_bump > first_cost);

    // 4. Changing pricing rate (`usdToCny`) invalidates pricingHash -> full rescan with new CNY totals.
    store.set_usd_to_cny(14.4); // 2x USD->CNY rate
    let routes_d = NativeRoutes::with_store(store.clone());
    let after_pricing = routes_d
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-06-15"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-pricing",
        )
        .await
        .expect("payroll route");
    assert_eq!(after_pricing.status(), StatusCode::OK);
    let pricing_body = read_body_json(after_pricing).await;
    assert_eq!(
        store.reset_turn_usage_calls(),
        3,
        "pricing change must invalidate durable projection and rescan all 3 active convs"
    );
    let cost_after_pricing = pricing_body["data"]["company"]["costCny"].as_f64().unwrap();
    assert!(
        (cost_after_pricing - cost_after_bump * 2.0).abs() < 0.01,
        "doubling usdToCny should double CNY payroll cost: got {cost_after_pricing} vs {}",
        cost_after_bump * 2.0
    );

    // 5. Owner isolation: owner 2 never hydrates from owner 1's projection.
    let auth_other = principal(2);
    let other_resp = routes_d
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-06-15"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth_other),
            "req-other-owner",
        )
        .await
        .expect("payroll route");
    assert_eq!(other_resp.status(), StatusCode::OK);
    let other_body = read_body_json(other_resp).await;
    assert_eq!(other_body["data"]["company"]["activeConversations"], 0);
    assert_eq!(other_body["data"]["company"]["costCny"], 0.0);
}

#[tokio::test]
async fn daily_report_calendar_reuses_office_payroll_durable_projection_with_zero_turn_usage_rpcs()
{
    let store = DurablePayrollStore::new();
    let auth = principal(1);

    // Populate durable day projection via Office Payroll.
    let routes_a = NativeRoutes::with_store(store.clone());
    let payroll = routes_a
        .handle(
            &Method::GET,
            "/api/v4/router/office/payroll",
            Some("date=2026-06-15"),
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-seed",
        )
        .await
        .expect("payroll route");
    assert_eq!(payroll.status(), StatusCode::OK);
    let payroll_body = read_body_json(payroll).await;
    let payroll_cny = payroll_body["data"]["company"]["costCny"].as_f64().unwrap();
    assert_eq!(store.reset_turn_usage_calls(), 3);
    routes_a.flush_office_payroll_persistence().await;

    // Fresh NativeRoutes (cold RAM) requests Daily Report month calendar for 2026/06:
    // must reuse durable day projection for 2026-06-15 with ZERO conversation.turn_usage RPCs!
    let routes_b = NativeRoutes::with_store(store.clone());
    let cal = routes_b
        .handle(
            &Method::GET,
            "/api/v4/daily-report/calendar/2026/6",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&auth),
            "req-cal",
        )
        .await
        .expect("daily-report calendar route");
    assert_eq!(cal.status(), StatusCode::OK);
    let cal_body = read_body_json(cal).await;
    assert_eq!(
        store.reset_turn_usage_calls(),
        0,
        "daily_report month calendar must reuse durable office payroll day projection"
    );
    let day_15_cost = cal_body["data"]["cost_days"]["15"]["cost"]
        .as_f64()
        .expect("day 15 cost present in calendar");
    assert!(
        (day_15_cost - payroll_cny).abs() < 0.01,
        "daily_report day 15 cost ({day_15_cost}) must match office_payroll cost ({payroll_cny})"
    );
}
