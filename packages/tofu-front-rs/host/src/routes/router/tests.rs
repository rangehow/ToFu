use crate::routes::sha256_hex;
use http::StatusCode;
use serde_json::{json, Map, Value};

use super::bindings::*;
use super::delegation_grants::*;
use super::*;

#[test]
fn since_validator_accepts_integers_and_decimals_only() {
    assert!(is_valid_since_str("0"));
    assert!(is_valid_since_str("1733097600.5"));
    assert!(!is_valid_since_str(""));
    assert!(!is_valid_since_str("-1"));
    assert!(!is_valid_since_str("12."));
    assert!(!is_valid_since_str(".5"));
}

#[ignore]
#[tokio::test]
async fn bench_p2_router_office_facts_and_projects() {
    use crate::routes::storage_port::StorageFuture;
    use crate::routes::ApiStoragePort;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const RTT_US: u64 = 500;
    const NUM_PROJECTS: usize = 15;
    const NUM_ASSIGNMENTS: usize = 32;

    struct BenchRouterStore {
        rpc_round_trips: AtomicUsize,
        total_ops: AtomicUsize,
        bindings: Vec<Value>,
    }

    impl BenchRouterStore {
        fn new() -> Arc<Self> {
            let mut bindings = Vec::with_capacity(NUM_PROJECTS);
            for p in 0..NUM_PROJECTS {
                let path = format!("/workspace/proj-{p:02}");
                let key = format!("1:{}", sha256_hex(path.as_bytes()));
                bindings.push(json!({
                    "key": key,
                    "version": 3,
                    "value": {
                        "user_id": 1,
                        "projectPath": path,
                        "conversationId": format!("lead-{p:02}")
                    }
                }));
            }
            bindings.sort_by(|a, b| {
                a["key"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["key"].as_str().unwrap_or(""))
            });
            Arc::new(Self {
                rpc_round_trips: AtomicUsize::new(0),
                total_ops: AtomicUsize::new(0),
                bindings,
            })
        }

        fn reset(&self) {
            self.rpc_round_trips.store(0, Ordering::SeqCst);
            self.total_ops.store(0, Ordering::SeqCst);
        }

        fn eval(&self, operation: &str, payload: &Map<String, Value>) -> Value {
            self.total_ops.fetch_add(1, Ordering::SeqCst);
            match operation {
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ns == COORDINATION_BINDING_NAMESPACE {
                        let after = payload
                            .get("after_key")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let rows: Vec<Value> = self
                            .bindings
                            .iter()
                            .filter(|r| r["key"].as_str().unwrap_or("") > after)
                            .cloned()
                            .collect();
                        return Value::Array(rows);
                    }
                    Value::Array(Vec::new())
                }
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    if ns == COORDINATION_BINDING_NAMESPACE {
                        return self
                            .bindings
                            .iter()
                            .find(|r| r["key"].as_str() == Some(key))
                            .cloned()
                            .unwrap_or(Value::Null);
                    }
                    Value::Null
                }
                "conversation.get" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    if let Some(num) = cid.strip_prefix("lead-") {
                        let path = format!("/workspace/proj-{num}");
                        return json!({
                            "metadata": {
                                "id": cid,
                                "settings": { "projectPath": path }
                            }
                        });
                    }
                    Value::Null
                }
                "project.dispatch.get" => {
                    let col = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let proj = payload
                        .get("project_path")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let num = proj.rsplit('-').next().unwrap_or("00");
                    if col == "head" {
                        return json!({
                            "value": {
                                "format": "tofu.project-dispatch.storage/v2",
                                "owner": 1,
                                "projectPath": proj,
                                "state": {
                                    "format": DISPATCH_CUTOVER_FORMAT,
                                    "phase": "ready"
                                }
                            }
                        });
                    }
                    if col == "assignments" {
                        let id_hash = payload.get("id").and_then(Value::as_str).unwrap_or("");
                        return json!({
                            "value": {
                                "record": {
                                    "id": format!("asgn-{id_hash}"),
                                    "grant": { "owner": 1, "revision": 1 },
                                    "request": {
                                        "coordinatorId": format!("lead-{num}"),
                                        "recipientId": format!("worker-{num}")
                                    },
                                    "execution": {
                                        "attemptId": format!("att-{num}"),
                                        "turnId": format!("turn-{num}"),
                                        "status": "completed",
                                        "resultRevision": 1
                                    }
                                }
                            }
                        });
                    }
                    Value::Null
                }
                "project.dispatch.list" => {
                    let proj = payload
                        .get("project_path")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    if prefix == "assignments:order:" {
                        let entries: Vec<Value> = (0..NUM_ASSIGNMENTS)
                            .map(|i| {
                                json!({
                                    "key": format!("assignments:order:{i:06}"),
                                    "value": { "id": format!("a-{proj}-{i:03}") }
                                })
                            })
                            .collect();
                        return Value::Array(entries);
                    }
                    Value::Array(Vec::new())
                }
                "turn.timing_trace.list" => {
                    let cid = payload
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let records: Vec<Value> = (0..5)
                        .map(|i| {
                            json!({
                                "turn_id": format!("t-{cid}-{i}"),
                                "attempt_id": format!("att-{cid}-{i}")
                            })
                        })
                        .collect();
                    json!({ "has_more": false, "records": records })
                }
                "turn.get" => {
                    let cid = payload
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tid = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
                    let is_match = tid.ends_with("-3");
                    json!({
                        "turnId": tid,
                        "conversationId": cid,
                        "laneId": if is_match { "main" } else { "side" },
                        "currentAttemptId": format!("att-{}", tid.strip_prefix("t-").unwrap_or("")),
                        "status": "completed",
                        "settlement": {}
                    })
                }
                "worker_job.active.list" => Value::Array(Vec::new()),
                _ => Value::Null,
            }
        }
    }

    impl ApiStoragePort for BenchRouterStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
            Ok(self.eval(operation, payload))
        }

        fn query_async<'a>(
            &'a self,
            operation: &'a str,
            payload: &'a Map<String, Value>,
        ) -> Option<StorageFuture<'a, Value>> {
            Some(Box::pin(async move {
                self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_micros(RTT_US)).await;
                Ok(self.eval(operation, payload))
            }))
        }

        fn query_many_async<'a>(
            &'a self,
            operation: &'a str,
            payloads: &'a [Map<String, Value>],
        ) -> Option<StorageFuture<'a, Vec<Value>>> {
            Some(Box::pin(async move {
                self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_micros(RTT_US)).await;
                Ok(payloads.iter().map(|p| self.eval(operation, p)).collect())
            }))
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    let store = BenchRouterStore::new();
    let routes = NativeRoutes::with_store(store.clone());

    // 1. read_office_facts (15 projects x 32 assignments)
    store.reset();
    let t0 = Instant::now();
    let facts = read_office_facts(&routes, 1).await.unwrap();
    let facts_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let facts_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
    let facts_ops = store.total_ops.load(Ordering::SeqCst);
    assert_eq!(facts.coordinator_convs.len(), NUM_PROJECTS);

    // 2. GET /api/v4/router/projects (15 projects)
    let auth = AuthContext {
        key_id: "bench".to_owned(),
        name: "bench".to_owned(),
        scopes: BTreeSet::from(["conversations".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: "1".to_owned(),
        tenant_id: Some("default".to_owned()),
    };
    store.reset();
    let t1 = Instant::now();
    let resp = handle_router_projects(
        &routes,
        &Method::GET,
        "/api/v4/router/projects",
        None,
        &HeaderMap::new(),
        Some(&auth),
        "bench-req",
    )
    .await
    .expect("router projects response");
    let projects_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let projects_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
    let projects_ops = store.total_ops.load(Ordering::SeqCst);
    assert_eq!(resp.status(), StatusCode::OK);

    println!(
        "BENCH_P2_ROUTER read_office_facts(15x32, rtt=0.5ms): rpcs={} ops={} wall_ms={:.3} | router_projects(15, rtt=0.5ms): rpcs={} ops={} wall_ms={:.3}",
        facts_rpcs, facts_ops, facts_ms, projects_rpcs, projects_ops, projects_ms
    );
}
