//! Integration tests for Phase 5 Strangler Highway Wave 2 native Rust HTTP
//! domain modules (`tasks.rs`, `projects.rs`, `swarm.rs`, `knowledge.rs`,
//! `billing.rs`, `devices.rs`) — covering all 34 newly migrated API v4 read
//! endpoints, `GET`/`HEAD`, conditional `ETag`/`If-None-Match` (`304`),
//! ASCII-escaped ETag parity, RFC 7807 error envelopes, strict `owner_user_id`
//! & scope isolation, and clean upstream proxy fallthroughs.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::{AuthMode, AuthModeState};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
struct RecordedQuery {
    operation: String,
    payload: Map<String, Value>,
}

type DispatchKey = (i64, String, String, String);

/// Deterministic in-memory storage backing all 6 Wave 2 domains.
#[derive(Default)]
struct Wave2MockStore {
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    attempts: Mutex<HashMap<(i64, String), Value>>,
    active_workers: Mutex<Vec<Value>>,
    task_results: Mutex<HashMap<(i64, String), Value>>,
    task_events: Mutex<HashMap<String, Vec<Value>>>,
    inspector_summaries: Mutex<HashMap<String, Vec<Value>>>,
    timing_traces: Mutex<HashMap<(i64, String), Value>>,
    timing_trace_lists: Mutex<HashMap<(i64, String), Value>>,
    recent_projects: Mutex<HashMap<i64, Vec<Value>>>,
    project_brains: Mutex<HashMap<(i64, String), Value>>,
    dispatch_docs: Mutex<HashMap<DispatchKey, Value>>,
    dispatch_lists: Mutex<HashMap<DispatchKey, Vec<Value>>>,
    swarm_sessions: Mutex<HashMap<String, Value>>,
    swarm_agents: Mutex<HashMap<String, Vec<Value>>>,
    knowledge_catalogs: Mutex<HashMap<i64, Value>>,
    knowledge_activities: Mutex<HashMap<i64, Value>>,
    knowledge_contents: Mutex<HashMap<(i64, String), Value>>,
    knowledge_assets: Mutex<HashMap<(i64, String), Value>>,
    wallets: Mutex<HashMap<String, Value>>,
    ledgers: Mutex<HashMap<String, Vec<Value>>>,
    redeem_codes: Mutex<Vec<Value>>,
    payments: Mutex<Vec<Value>>,
    credentials: Mutex<HashMap<(i64, String), Vec<Value>>>,
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    fail_operations: Mutex<HashMap<String, RouteStorageError>>,
    queries: Mutex<Vec<RecordedQuery>>,
}

impl Wave2MockStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn seed_record(&self, namespace: &str, key: &str, value: Value, version: i64) {
        self.records
            .lock()
            .unwrap()
            .insert((namespace.to_owned(), key.to_owned()), (value, version));
    }

    fn clear_queries(&self) {
        self.queries.lock().unwrap().clear();
    }

    fn recorded_queries(&self) -> Vec<RecordedQuery> {
        self.queries.lock().unwrap().clone()
    }
}

impl ApiStoragePort for Wave2MockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.queries.lock().unwrap().push(RecordedQuery {
            operation: operation.to_owned(),
            payload: payload.clone(),
        });
        if let Some(err) = self.fail_operations.lock().unwrap().get(operation).cloned() {
            return Err(err);
        }
        match operation {
            "conversation.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let turn_id = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .turns
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id, turn_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.attempt.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let attempt_id = payload
                    .get("attempt_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .attempts
                    .lock()
                    .unwrap()
                    .get(&(owner, attempt_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "worker_job.active.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let rows: Vec<Value> = self
                    .active_workers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.get("userId").and_then(Value::as_i64) == Some(owner))
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "task_results.replay_get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .task_results
                    .lock()
                    .unwrap()
                    .get(&(owner, key))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "task_results.summary_list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload.get("conv_id").and_then(Value::as_str);
                let rows: Vec<Value> = self
                    .task_results
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((uid, _), row)| {
                        *uid == owner
                            && conv_id.is_none_or(|c| {
                                row.get("conv_id").and_then(Value::as_str) == Some(c)
                            })
                    })
                    .map(|(_, row)| row.clone())
                    .collect();
                Ok(json!({"records": rows, "has_more": false}))
            }
            "event.bounds" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let evs = self
                    .task_events
                    .lock()
                    .unwrap()
                    .get(tid)
                    .cloned()
                    .unwrap_or_default();
                let count = evs.len() as i64;
                let base_cursor = evs
                    .first()
                    .and_then(|e| e.get("sequence").and_then(Value::as_i64))
                    .unwrap_or(0);
                let next_cursor = evs
                    .last()
                    .and_then(|e| e.get("sequence").and_then(Value::as_i64))
                    .map(|s| s + 1)
                    .unwrap_or(0);
                Ok(json!({
                    "retained_count": count,
                    "base_cursor": base_cursor,
                    "next_cursor": next_cursor,
                }))
            }
            "event.list" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let after = payload
                    .get("after_sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(500) as usize;
                let evs = self
                    .task_events
                    .lock()
                    .unwrap()
                    .get(tid)
                    .cloned()
                    .unwrap_or_default();
                let out: Vec<Value> = evs
                    .into_iter()
                    .filter(|e| e.get("sequence").and_then(Value::as_i64).unwrap_or(0) > after)
                    .take(limit)
                    .collect();
                Ok(Value::Array(out))
            }
            "event.inspector_summary" => {
                let task_ids = payload
                    .get("task_ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut records = Vec::new();
                let map = self.inspector_summaries.lock().unwrap();
                for tid in task_ids {
                    if let Some(id) = tid.as_str() {
                        if let Some(rows) = map.get(id) {
                            records.extend(rows.iter().cloned());
                        }
                    }
                }
                Ok(json!({"records": records}))
            }
            "turn.timing_trace.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .timing_traces
                    .lock()
                    .unwrap()
                    .get(&(owner, tid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.timing_trace.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let cid = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .timing_trace_lists
                    .lock()
                    .unwrap()
                    .get(&(owner, cid))
                    .cloned()
                    .unwrap_or_else(|| json!({"records": [], "has_more": false})))
            }
            "project.recent.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                Ok(Value::Array(
                    self.recent_projects
                        .lock()
                        .unwrap()
                        .get(&owner)
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "project_brain.get" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let key = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .project_brains
                    .lock()
                    .unwrap()
                    .get(&(owner, key.clone()))
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({
                            "projectKey": key,
                            "headSequence": 0,
                            "checkpointSequence": 0,
                            "workItems": [],
                            "narratives": [],
                            "charter": {"decisions": []},
                            "checkers": [],
                            "watch": [],
                        })
                    }))
            }
            "project.dispatch.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let pp = payload
                    .get("project_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let col = payload
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .dispatch_docs
                    .lock()
                    .unwrap()
                    .get(&(owner, pp, col, id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "project.dispatch.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let pp = payload
                    .get("project_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let col = payload
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let prefix = payload
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Value::Array(
                    self.dispatch_lists
                        .lock()
                        .unwrap()
                        .get(&(owner, pp, col, prefix))
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "swarm.session.get" => {
                let key = payload
                    .get("swarm_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .swarm_sessions
                    .lock()
                    .unwrap()
                    .get(key)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "swarm.agents.page" => {
                let key = payload
                    .get("swarm_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let after = payload
                    .get("after_agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let all = self
                    .swarm_agents
                    .lock()
                    .unwrap()
                    .get(key)
                    .cloned()
                    .unwrap_or_default();
                let remaining: Vec<Value> = all
                    .into_iter()
                    .filter(|a| {
                        after.is_empty()
                            || a.get("agent_id").and_then(Value::as_str).unwrap_or("") > after
                    })
                    .collect();
                let (page, next) = if remaining.len() > 1 {
                    let first = remaining[0].clone();
                    let next_id = first
                        .get("agent_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    (vec![first], Value::String(next_id))
                } else {
                    (remaining, Value::Null)
                };
                Ok(json!({
                    "agents": page,
                    "next_after_agent_id": next,
                    "snapshot_cut": "a".repeat(64),
                }))
            }
            "knowledge.catalog" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                Ok(self
                    .knowledge_catalogs
                    .lock()
                    .unwrap()
                    .get(&owner)
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({
                            "documents": [],
                            "total": 0,
                            "total_documents": 0,
                            "ready_documents": 0,
                            "total_chunks": 0,
                            "total_bytes": 0,
                            "page": payload.get("page").cloned().unwrap_or(json!(1)),
                            "page_size": payload.get("page_size").cloned().unwrap_or(json!(30)),
                            "total_pages": 1,
                            "enabled": true,
                            "visual_enrichment": false,
                            "category_counts": {},
                            "activity": {"running": false, "pending_assets": 0, "in_progress_assets": 0, "done_assets": 0, "failed_assets": 0},
                        })
                    }))
            }
            "knowledge.enrichment.activity" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                Ok(self
                    .knowledge_activities
                    .lock()
                    .unwrap()
                    .get(&owner)
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({
                            "running": false,
                            "pending_assets": 0,
                            "in_progress_assets": 0,
                            "done_assets": 0,
                            "failed_assets": 0,
                        })
                    }))
            }
            "knowledge.document.content" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .knowledge_contents
                    .lock()
                    .unwrap()
                    .get(&(owner, doc_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "knowledge.asset.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let asset_id = payload
                    .get("asset_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .knowledge_assets
                    .lock()
                    .unwrap()
                    .get(&(owner, asset_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "billing.wallet.get" => {
                let uid = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .wallets
                    .lock()
                    .unwrap()
                    .get(uid)
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({
                            "user_id": uid,
                            "balance_micro": 0,
                            "currency": "CREDIT",
                            "low_balance_alert_micro": 0,
                            "updated_at": 0,
                        })
                    }))
            }
            "billing.ledger.list" => {
                let uid = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
                let kinds: Vec<String> = payload
                    .get("kinds")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let all = self
                    .ledgers
                    .lock()
                    .unwrap()
                    .get(uid)
                    .cloned()
                    .unwrap_or_default();
                let filtered: Vec<Value> = all
                    .into_iter()
                    .filter(|e| {
                        kinds.is_empty()
                            || e.get("kind")
                                .and_then(Value::as_str)
                                .is_some_and(|k| kinds.iter().any(|x| x == k))
                    })
                    .collect();
                Ok(Value::Array(filtered))
            }
            "billing.redeem_codes.list" => {
                let batch = payload.get("batch").and_then(Value::as_str).unwrap_or("");
                let status = payload
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("all");
                let rows: Vec<Value> = self
                    .redeem_codes
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| {
                        (batch.is_empty() || r.get("batch").and_then(Value::as_str) == Some(batch))
                            && match status {
                                "redeemed" => !r
                                    .get("redeemed_by")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .is_empty(),
                                "unredeemed" => r
                                    .get("redeemed_by")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .is_empty(),
                                _ => true,
                            }
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "billing.payment.list" => {
                let uid = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
                let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
                let rows: Vec<Value> = self
                    .payments
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| {
                        (uid.is_empty() || r.get("user_id").and_then(Value::as_str) == Some(uid))
                            && (status.is_empty()
                                || r.get("status").and_then(Value::as_str) == Some(status))
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "credential.list" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Value::Array(
                    self.credentials
                        .lock()
                        .unwrap()
                        .get(&(owner, tenant))
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "record.get" => {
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
                let records = self.records.lock().unwrap();
                match records.get(&(ns, key)) {
                    Some((val, version)) => Ok(json!({
                        "value": val,
                        "version": version,
                    })),
                    None => Ok(Value::Null),
                }
            }
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let records = self.records.lock().unwrap();
                let rows: Vec<Value> = records
                    .iter()
                    .filter(|((rns, rkey), _)| {
                        rns == ns
                            && rkey.starts_with(prefix)
                            && (after.is_empty() || rkey.as_str() > after)
                    })
                    .take(limit)
                    .map(|((_, rkey), (val, ver))| {
                        json!({"key": rkey, "value": val, "version": ver})
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            other => Err(RouteStorageError::new(
                "unknown_operation",
                format!("unexpected query {other}"),
                false,
                None,
                None,
            )),
        }
    }

    fn command(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Err(RouteStorageError::new(
            "unknown_operation",
            format!("unexpected command {operation}"),
            false,
            None,
            None,
        ))
    }
}

struct TokenMapValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for TokenMapValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

fn auth_ctx(owner_user_id: i64, account_user_id: &str, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner_user_id}-{account_user_id}"),
        name: format!("user-{owner_user_id}"),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_user_id),
        account_user_id: account_user_id.to_owned(),
        tenant_id: None,
    }
    .validate()
    .unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

async fn start_upstream() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let first_line = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                counter.fetch_add(1, Ordering::SeqCst);
                let body = json!({"proxied": true, "requestLine": first_line}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Proxied-By: upstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, hits, handle)
}

struct RawHttpReply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl RawHttpReply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "invalid json (status {}): {e}: {:?}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

async fn send_http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawHttpReply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("valid HTTP response");
    let head_str = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head_str.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut hdrs = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    RawHttpReply {
        status,
        headers: hdrs,
        body: raw[split + 4..].to_vec(),
    }
}

struct RunningHost {
    addr: SocketAddr,
    upstream_hits: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    upstream_task: tokio::task::JoinHandle<()>,
}

impl Drop for RunningHost {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.upstream_task.abort();
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "tofu-wave2-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn spawn_host(
    store: Arc<Wave2MockStore>,
    mode: AuthMode,
    tokens: HashMap<String, AuthContext>,
    data_dir: Option<PathBuf>,
    logs_dir: Option<PathBuf>,
) -> RunningHost {
    let (upstream_addr, upstream_hits, upstream_task) = start_upstream().await;
    let mode_provider = Arc::new(move || AuthModeState {
        mode,
        since: 0.0,
        set_by: if mode == AuthMode::Open {
            "default".to_owned()
        } else {
            "env".to_owned()
        },
        source: if mode == AuthMode::Open {
            "default"
        } else {
            "env"
        },
    });
    let gate = AuthGate::with_policy(Arc::new(TokenMapValidator { tokens }), mode, false);
    let mut routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(mode_provider)
        .with_server_build("0.9.9-wave2-test");
    if let Some(d) = data_dir {
        routes = routes.with_data_dir(d);
    }
    if let Some(l) = logs_dir {
        routes = routes.with_logs_dir(l);
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = Config {
        listen: addr,
        upstream: format!("http://{upstream_addr}").parse().unwrap(),
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(config)
        .unwrap()
        .with_auth(Arc::new(gate))
        .with_native_routes(routes);
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, rx).await;
    });
    RunningHost {
        addr,
        upstream_hits,
        shutdown: Some(tx),
        upstream_task,
    }
}

// ── 1. Tasks domain (5 endpoints) ────────────────────────────────────

#[tokio::test]
async fn tasks_routes_enforce_parity_isolation_validation_and_fallthrough() {
    let store = Wave2MockStore::new();
    store.conversations.lock().unwrap().insert(
        (1, "conv-1".to_owned()),
        json!({"id": "conv-1", "title": "Demo"}),
    );
    store.task_results.lock().unwrap().insert(
        (1, "task-1".to_owned()),
        json!({
            "key": "task-1",
            "task_id": "task-1",
            "conv_id": "conv-1",
            "user_id": 1,
            "status": "done",
            "content": "Finished natively",
            "thinking": "Checked",
            "error": Value::Null,
            "metadata": {"model": "claude-test"},
            "created_at": 1_700_000_000_000_i64,
            "updated_at": 1_700_000_002_000_i64,
            "completed_at": 1_700_000_002_000_i64,
            "finished_at": 1_700_000_002_000_i64,
            "updated_at_ms": 1_700_000_002_000_i64,
            "terminal_payload": {"type": "done", "content": "Finished natively"},
        }),
    );
    store.task_events.lock().unwrap().insert(
        "task-1".to_owned(),
        vec![
            json!({
                "sequence": 0,
                "event_type": "messages_snapshot",
                "created_at_ms": 1_700_000_000_500_i64,
                "event": {
                    "type": "messages_snapshot",
                    "roundNum": 1,
                    "model": "claude-test",
                    "provider": "anthropic",
                    "kind": "request",
                    "messageCount": 2,
                    "toolsCount": 1,
                }
            }),
            json!({
                "sequence": 1,
                "event_type": "round_usage",
                "created_at_ms": 1_700_000_001_000_i64,
                "event": {
                    "type": "round_usage",
                    "round": 1,
                    "model": "claude-test",
                    "provider": "anthropic",
                    "requestSpanId": "sp-1",
                    "dispatchSeq": 1,
                    "inputTokens": 100,
                    "outputTokens": 40,
                    "costUsd": 0.002,
                    "durationMs": 320,
                }
            }),
            json!({
                "sequence": 2,
                "event_type": "done",
                "created_at_ms": 1_700_000_002_000_i64,
                "event": {"type": "done", "content": "Finished natively"}
            }),
        ],
    );
    store.timing_traces.lock().unwrap().insert(
        (1, "task-1".to_owned()),
        json!({
            "timingTrace": {
                "version": 1,
                "taskId": "task-1",
                "convId": "conv-1",
                "status": "done",
                "running": false,
                "eventsAvailable": true,
                "eventLogAvailable": false,
                "source": "attempt-receipts",
                "totalMs": 2000,
                "summary": {"totalMs": 2000, "llmMs": 320},
                "spans": [],
            }
        }),
    );
    store.task_results.lock().unwrap().insert(
        (1, "task-no-trace".to_owned()),
        json!({
            "key": "task-no-trace",
            "task_id": "task-no-trace",
            "conv_id": "conv-1",
            "user_id": 1,
            "status": "done",
            "content": "No trace",
            "created_at": 1_699_000_000_000_i64,
            "updated_at_ms": 1_699_000_000_000_i64,
        }),
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, "", &["chat", "tasks", "conversations"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, "", &["chat", "tasks", "conversations"]),
    );
    tokens.insert("tofu_live_noscope".to_owned(), auth_ctx(1, "", &["chat"]));
    let host = spawn_host(Arc::clone(&store), AuthMode::Private, tokens, None, None).await;
    let h1 = [("Authorization", "Bearer tofu_live_owner1")];
    let h2 = [("Authorization", "Bearer tofu_live_owner2")];
    let h_no = [("Authorization", "Bearer tofu_live_noscope")];

    // Unauthenticated 401 & missing scope 403
    let r_unauth = send_http(host.addr, "GET", "/api/v4/tasks/task-1", &[], &[]).await;
    assert_eq!(r_unauth.status, 401);
    let r_scope = send_http(host.addr, "GET", "/api/v4/tasks/task-1", &h_no, &[]).await;
    assert_eq!(r_scope.status, 403);

    // 1. by-conv GET + HEAD + 304 + cross-owner 404
    let by_conv = send_http(host.addr, "GET", "/api/v4/tasks/by-conv/conv-1", &h1, &[]).await;
    assert_eq!(by_conv.status, 200);
    assert_eq!(by_conv.json()["data"]["tasks"][0]["taskId"], "task-1");
    let etag = by_conv.header("etag").unwrap().to_owned();
    let by_conv_304 = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/by-conv/conv-1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-None-Match", &etag),
        ],
        &[],
    )
    .await;
    assert_eq!(by_conv_304.status, 304);
    let by_conv_head = send_http(host.addr, "HEAD", "/api/v4/tasks/by-conv/conv-1", &h1, &[]).await;
    assert_eq!(by_conv_head.status, 200);
    assert!(by_conv_head.body.is_empty());
    let by_conv_o2 = send_http(host.addr, "GET", "/api/v4/tasks/by-conv/conv-1", &h2, &[]).await;
    assert_eq!(by_conv_o2.status, 404);

    // 2. task get durable/current + bad view 400 + cross-owner 404
    let tget = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-1?view=durable",
        &h1,
        &[],
    )
    .await;
    assert_eq!(tget.status, 200);
    assert_eq!(tget.json()["data"]["status"], "done");
    let tbad = send_http(host.addr, "GET", "/api/v4/tasks/task-1?view=nope", &h1, &[]).await;
    assert_eq!(tbad.status, 400);
    let to2 = send_http(host.addr, "GET", "/api/v4/tasks/task-1", &h2, &[]).await;
    assert_eq!(to2.status, 404);

    // 3. task events + bad cursor safely clamps to 0 + bad view 400
    let tevs = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-1/events?cursor=0",
        &h1,
        &[],
    )
    .await;
    assert_eq!(tevs.status, 200);
    assert_eq!(tevs.json()["data"]["events"].as_array().unwrap().len(), 3);
    let tevs_clamp = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-1/events?cursor=abc",
        &h1,
        &[],
    )
    .await;
    assert_eq!(tevs_clamp.status, 200);
    assert_eq!(
        tevs_clamp.json()["data"]["events"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let tevs_bad = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-1/events?view=nope",
        &h1,
        &[],
    )
    .await;
    assert_eq!(tevs_bad.status, 400);

    // 4. task trace persisted + empty accessible task + unknown 404
    let ttrace = send_http(host.addr, "GET", "/api/v4/tasks/task-1/trace", &h1, &[]).await;
    assert_eq!(ttrace.status, 200);
    assert_eq!(ttrace.json()["data"]["source"], "attempt-receipts");
    let ttrace_empty = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-no-trace/trace",
        &h1,
        &[],
    )
    .await;
    assert_eq!(ttrace_empty.status, 200);
    assert_eq!(ttrace_empty.json()["data"]["eventsAvailable"], false);
    let ttrace_404 = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/unknown-task/trace",
        &h1,
        &[],
    )
    .await;
    assert_eq!(ttrace_404.status, 404);

    // 5. task requests + percent-decoded instance on 404
    let treq = send_http(host.addr, "GET", "/api/v4/tasks/task-1/requests", &h1, &[]).await;
    assert_eq!(treq.status, 200);
    assert_eq!(treq.json()["data"]["requests"].as_array().unwrap().len(), 1);
    let tchild_404 = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-1%23agent%3Aw1/requests",
        &h1,
        &[],
    )
    .await;
    assert_eq!(tchild_404.status, 404);
    assert_eq!(
        tchild_404.json()["instance"],
        "/api/v4/tasks/task-1#agent:w1/requests"
    );

    // Zero upstream hits so far
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);

    // Live active worker triggers clean proxy fallthrough on view=current
    store.active_workers.lock().unwrap().push(json!({
        "taskId": "task-1",
        "conversationId": "conv-1",
        "userId": 1,
        "status": "running",
    }));
    let live_proxy = send_http(host.addr, "GET", "/api/v4/tasks/task-1", &h1, &[]).await;
    assert_eq!(live_proxy.status, 200);
    assert_eq!(live_proxy.json()["proxied"], true);
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 1);
    // Durable view STILL serves natively without touching upstream!
    let durable_still_native = send_http(
        host.addr,
        "GET",
        "/api/v4/tasks/task-1?view=durable",
        &h1,
        &[],
    )
    .await;
    assert_eq!(durable_still_native.status, 200);
    assert_eq!(durable_still_native.json()["data"]["status"], "done");
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 1);
}

// ── 2. Projects domain (12 endpoints) ────────────────────────────────

#[tokio::test]
async fn projects_routes_cover_all_twelve_endpoints_and_isolation() {
    let tmp = TempDir::new("projects");
    let existing_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&existing_dir).unwrap();
    let norm_alpha = std::fs::canonicalize(&existing_dir)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let missing_path = tmp.path().join("missing").to_string_lossy().into_owned();

    let store = Wave2MockStore::new();
    store.recent_projects.lock().unwrap().insert(
        1,
        vec![
            json!({"path": norm_alpha, "lastUsed": 2000}),
            json!({"path": missing_path, "lastUsed": 1000}),
        ],
    );
    store.project_brains.lock().unwrap().insert(
        (1, norm_alpha.clone()),
        json!({
            "projectKey": norm_alpha,
            "headSequence": 7,
            "checkpointSequence": 5,
            "workItems": [
                {"id": "w1", "title": "Active Work", "status": "active", "startedAt": 500},
                {"id": "w2", "title": "Done Work", "status": "completed", "finishedAt": 400},
            ],
            "narratives": [
                {"sequence": 6, "summary": "Started work"},
                {"sequence": 7, "summary": "Checked tests"},
            ],
            "charter": {"decisions": [{"id": "d1", "text": "Rust native"}]},
            "checkers": [{"checkerId": "c1", "label": "Clippy", "enabled": true}],
            "watch": [{"id": "wa1", "text": "Monitor CI", "kind": "question"}],
        }),
    );
    store.conversations.lock().unwrap().insert(
        (1, "conv-coord".to_owned()),
        json!({
            "id": "conv-coord",
            "title": "Router",
            "settings": {"projectPath": norm_alpha, "projectCoordinator": true},
        }),
    );
    store.turns.lock().unwrap().insert(
        (1, "conv-coord".to_owned(), "turn-r1".to_owned()),
        json!({
            "turnId": "turn-r1",
            "conversationId": "conv-coord",
            "actor": "assistant",
            "ordinal": 1,
            "kind": "coordinator_report.decision",
            "projection": {
                "content": "Original title\n\nBody text",
                "translatedContent": "中文标题\n\n正文内容",
            },
        }),
    );
    // Coordination binding
    let bind_key = format!("1:{}", sha256_hex(norm_alpha.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &bind_key,
        json!({
            "format": "tofu.project-coordination.binding/v1",
            "user_id": 1,
            "projectPath": norm_alpha,
            "conversationId": "conv-coord",
            "updatedAt": 1000,
        }),
        2,
    );
    // Coordinator report head
    let report_key = format!(
        "1:{}",
        sha256_hex(serde_json::to_string(&norm_alpha).unwrap().as_bytes())
    );
    store.seed_record(
        "project.coordinator.reports.v1",
        &report_key,
        json!({
            "scope": {
                "owner": 1,
                "projectPath": norm_alpha,
                "coordinatorId": "conv-coord",
                "bindingRevision": 2,
            },
            "latest": {
                "ordinal": 1,
                "turnId": "turn-r1",
                "kind": "decision",
                "title": "Original title",
                "summary": "Body text",
                "createdAt": 1200,
            },
            "readOrdinal": 0,
        }),
        1,
    );
    // Dispatch v2 head + request budget
    let req_hash = sha256_hex(b"bud-1");
    store.dispatch_docs.lock().unwrap().insert(
        (1, norm_alpha.clone(), "head".to_owned(), "root".to_owned()),
        json!({
            "value": {
                "format": "tofu.project-dispatch-storage/v2",
                "owner": 1,
                "projectPath": norm_alpha,
                "state": {
                    "format": "tofu.project-dispatch-cutover/v2",
                    "phase": "ready",
                    "latestBudgetId": "bud-1",
                },
            }
        }),
    );
    store.dispatch_docs.lock().unwrap().insert(
        (1, norm_alpha.clone(), "requests".to_owned(), req_hash),
        json!({
            "value": {
                "record": {
                    "id": "bud-1",
                    "coordinatorId": "conv-coord",
                    "sourceConversationId": "conv-coord",
                    "sourceTurnId": "turn-r1",
                    "holderConversationId": "conv-coord",
                    "bindingRevision": 2,
                    "policy": {"maxWorkers": 3, "maxTokens": 50000, "maxCostUsd": 1.5},
                    "createdAt": 1000,
                    "updatedAt": 1100,
                }
            }
        }),
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_o1".to_owned(),
        auth_ctx(1, "", &["chat", "conversations"]),
    );
    tokens.insert(
        "tofu_live_o2".to_owned(),
        auth_ctx(2, "", &["chat", "conversations"]),
    );
    let host = spawn_host(Arc::clone(&store), AuthMode::Private, tokens, None, None).await;
    let h1 = [("Authorization", "Bearer tofu_live_o1")];
    let h2 = [("Authorization", "Bearer tofu_live_o2")];
    let q_alpha: String = url::form_urlencoded::byte_serialize(norm_alpha.as_bytes()).collect();

    // 1. recent
    let r_recent = send_http(host.addr, "GET", "/api/v4/project/recent", &h1, &[]).await;
    assert_eq!(r_recent.status, 200);
    let rec_items = r_recent.json()["data"]["projects"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(rec_items.len(), 2);
    assert_eq!(rec_items[0]["exists"], true);
    assert_eq!(rec_items[1]["exists"], false);
    // Owner 2 sees empty recent list
    let r_recent_o2 = send_http(host.addr, "GET", "/api/v4/project/recent", &h2, &[]).await;
    assert_eq!(r_recent_o2.status, 200);
    assert!(r_recent_o2.json()["data"]["projects"]
        .as_array()
        .unwrap()
        .is_empty());

    // 2..8. All 7 Project Brain endpoints + missing path 400
    assert_eq!(
        send_http(host.addr, "GET", "/api/v4/project/board", &h1, &[])
            .await
            .status,
        400
    );
    let r_board = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/board?path={q_alpha}"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_board.status, 200);
    assert_eq!(
        r_board.json()["data"]["active"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        r_board.json()["data"]["recentOutcomes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let r_feed = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/feed?path={q_alpha}&since=6&limit=5"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_feed.status, 200);
    assert_eq!(r_feed.json()["data"]["events"].as_array().unwrap().len(), 1);

    for ep in [
        "charter",
        "brain/status",
        "brain/summary",
        "brain/watch",
        "brain/checkers",
    ] {
        let resp = send_http(
            host.addr,
            "GET",
            &format!("/api/v4/project/{ep}?path={q_alpha}"),
            &h1,
            &[],
        )
        .await;
        assert_eq!(resp.status, 200, "failed on {ep}");
        let head = send_http(
            host.addr,
            "HEAD",
            &format!("/api/v4/project/{ep}?path={q_alpha}"),
            &h1,
            &[],
        )
        .await;
        assert_eq!(head.status, 200, "HEAD failed on {ep}");
        assert!(head.body.is_empty());
    }

    // 9. coordination
    let r_coord = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination?path={q_alpha}"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_coord.status, 200);
    assert_eq!(r_coord.json()["data"]["availability"], "available");
    assert_eq!(r_coord.json()["data"]["conversationId"], "conv-coord");
    let r_coord_o2 = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination?path={q_alpha}"),
        &h2,
        &[],
    )
    .await;
    assert_eq!(r_coord_o2.status, 200);
    assert_eq!(r_coord_o2.json()["data"]["availability"], "unbound");

    // 10. coordination/reports (with non-ASCII translatedTitle!)
    let r_rep = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/reports?path={q_alpha}"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_rep.status, 200);
    assert_eq!(r_rep.json()["data"]["unread"], true);
    assert_eq!(
        r_rep.json()["data"]["latest"]["translatedTitle"],
        "中文标题"
    );

    // 11. coordination/messages (empty mailbox + bad before_id 400 + missing conv 400)
    let r_msg = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/messages?path={q_alpha}&conversation_id=conv-coord"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_msg.status, 200);
    assert!(r_msg.json()["data"]["messages"]
        .as_array()
        .unwrap()
        .is_empty());
    let binding_wire = format!(
        "{{\"owner\": 1, \"project\": {}, \"recipient\": \"conv-coord\"}}",
        serde_json::to_string(&norm_alpha).unwrap()
    );
    let mailbox = sha256_hex(binding_wire.as_bytes());
    let namespace = "project.conversation_messages.v1";
    let message = "789fbb87-fbba-5717-9a43-597549abe108";
    store.seed_record(
        namespace, &format!("{mailbox}:tickets"), json!({"messageId":message}), 1,
    );
    store.seed_record(
        namespace, &format!("{mailbox}:message:{message}"), json!({"ticket":1}), 1,
    );
    store.seed_record(namespace, &format!("{mailbox}:arrival:1"), json!({
        "id":message,"sender":"conv-coord","kind":"reference","state":"submitted","revision":1,
        "decision":null,"content":"Channel passthrough (nonhuman observation, no action required)"
    }), 1);
    let visible = send_http(
        host.addr, "GET",
        &format!("/api/v4/project/coordination/messages?path={q_alpha}&conversation_id=conv-coord"),
        &h1, &[],
    ).await;
    assert_eq!(visible.status, 200);
    assert_eq!(visible.json()["data"]["messages"][0]["id"], message);
    assert_eq!(visible.json()["data"]["messages"][0]["kind"], "reference");

    let r_msg_bad = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/messages?path={q_alpha}&conversation_id=conv-coord&before_id=bad"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_msg_bad.status, 400);

    // 12. coordination/budget
    let r_bud = send_http(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/budget?path={q_alpha}"),
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_bud.status, 200);
    assert_eq!(r_bud.json()["data"]["request"]["id"], "bud-1");

    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── 3. Swarm domain (3 endpoints) ────────────────────────────────────

#[tokio::test]
async fn swarm_routes_cover_config_status_agents_alias_and_owned_recovery() {
    let store = Wave2MockStore::new();
    store.swarm_sessions.lock().unwrap().insert(
        "sw-1".to_owned(),
        json!({
            "swarm_key": "sw-1",
            "conv_id": "conv-1",
            "task_id": "run-1",
            "status": "terminated",
            "created_at": 1000,
            "updated_at": 2000,
            "specs": [
                {"id": "a1", "role": "researcher", "goal": "Inspect"},
                {"id": "a2", "role": "coder", "goal": "Patch"},
            ],
            "config": {"user_id": 1, "max_rounds": 4},
        }),
    );
    store.swarm_agents.lock().unwrap().insert(
        "sw-1".to_owned(),
        vec![
            json!({
                "agent_id": "a1",
                "role": "researcher",
                "objective": "Inspect",
                "status": "completed",
                "rounds_used": 2,
                "delivered": true,
                "result": {"status": "completed", "summary": "OK"},
            }),
            json!({
                "agent_id": "a2",
                "role": "coder",
                "objective": "Patch",
                "status": "completed",
                "rounds_used": 1,
                "delivered": true,
                "result": {"status": "completed", "summary": "Done"},
            }),
        ],
    );
    let rr_key = format!("1:{}:{}", sha256_hex(b"run-old"), sha256_hex(b"a1"));
    store.seed_record(
        "swarm.run_results.v1",
        &rr_key,
        json!({
            "format": "tofu.swarm-run-result/v1",
            "ownerId": 1,
            "swarmKey": "sw-1",
            "swarmRunId": "run-old",
            "agentId": "a1",
            "role": "researcher",
            "objective": "Inspect",
            "status": "completed",
            "result": {"status": "completed", "summary": "OK"},
        }),
        1,
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_sw1".to_owned(),
        auth_ctx(1, "", &["chat", "tasks", "agents:swarm"]),
    );
    tokens.insert(
        "tofu_live_sw2".to_owned(),
        auth_ctx(2, "", &["chat", "tasks"]),
    );
    let host = spawn_host(Arc::clone(&store), AuthMode::Private, tokens, None, None).await;
    let h1 = [("Authorization", "Bearer tofu_live_sw1")];
    let h2 = [("Authorization", "Bearer tofu_live_sw2")];

    // 1. config
    let cfg = send_http(host.addr, "GET", "/api/v4/swarm/config", &h1, &[]).await;
    assert_eq!(cfg.status, 200);
    assert_eq!(cfg.json()["data"]["available"], true);
    assert_eq!(cfg.json()["data"]["roles"].as_array().unwrap().len(), 11);

    // 2. status (multi-page agent pagination + ?run&agent historical run_record + missing + owner isolation)
    let st = send_http(host.addr, "GET", "/api/v4/swarm/status/sw-1", &h1, &[]).await;
    assert_eq!(st.status, 200);
    assert_eq!(st.json()["data"]["known"], true);
    assert_eq!(st.json()["data"]["agents"].as_array().unwrap().len(), 2);

    let st_run = send_http(
        host.addr,
        "GET",
        "/api/v4/swarm/status/sw-1?run=run-old&agent=a1",
        &h1,
        &[],
    )
    .await;
    assert_eq!(st_run.status, 200);
    assert_eq!(st_run.json()["data"]["source"], "run_record");
    assert_eq!(st_run.json()["data"]["agents"].as_array().unwrap().len(), 1);

    let st_miss = send_http(host.addr, "GET", "/api/v4/swarm/status/nope", &h1, &[]).await;
    assert_eq!(st_miss.status, 200);
    assert_eq!(st_miss.json()["data"]["known"], false);
    assert_eq!(
        st_miss.json()["data"]["message"],
        "No swarm record for this task"
    );

    // Owner 2 cannot see owner 1's swarm session
    let st_o2 = send_http(host.addr, "GET", "/api/v4/swarm/status/sw-1", &h2, &[]).await;
    assert_eq!(st_o2.status, 200);
    assert_eq!(st_o2.json()["data"]["known"], false);

    // 3. agents/swarm/status alias (absent omits `message`; missing `agents:swarm` scope gets 403!)
    let ag_miss = send_http(
        host.addr,
        "GET",
        "/api/v4/agents/swarm/status/nope",
        &h1,
        &[],
    )
    .await;
    assert_eq!(ag_miss.status, 200);
    assert_eq!(ag_miss.json()["data"]["known"], false);
    assert!(ag_miss.json()["data"].get("message").is_none());

    let ag_403 = send_http(
        host.addr,
        "GET",
        "/api/v4/agents/swarm/status/sw-1",
        &h2,
        &[],
    )
    .await;
    assert_eq!(ag_403.status, 403);

    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);

    // An active conversation Worker does not prove a live Swarm session.
    store.active_workers.lock().unwrap().push(json!({
        "taskId": "sw-live",
        "conversationId": "conv-live",
        "userId": 1,
        "status": "running",
    }));
    let live = send_http(host.addr, "GET", "/api/v4/swarm/status/sw-live", &h1, &[]).await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json()["data"]["known"], false);
    assert!(live.json()["data"].get("agents").is_none());
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── 4. Knowledge domain (4 endpoints) ────────────────────────────────

#[tokio::test]
async fn knowledge_routes_cover_catalog_activity_content_and_native_previews() {
    let tmp = TempDir::new("knowledge");
    let data_dir = tmp.path().join("data");
    let asset_dir = data_dir.join("knowledge-files").join("1").join("assets");
    std::fs::create_dir_all(&asset_dir).unwrap();
    let raw_png = b"\x89PNG\r\n\x1a\nwave2-pixel-bytes";
    std::fs::write(asset_dir.join("pic.png"), raw_png).unwrap();

    let store = Wave2MockStore::new();
    store.knowledge_catalogs.lock().unwrap().insert(
        1,
        json!({
            "documents": [{
                "id": "doc-1",
                "title": "Design Doc",
                "filename": "design.md",
                "kind": ".md",
                "mime_type": "text/markdown",
                "size_bytes": 512,
                "chunk_count": 2,
                "asset_count": 1,
                "status": "ready",
                "scope": "library",
                "created_at": 1000,
                "updated_at": 2000,
                "media_metadata_json": "{\"warnings\":[\"w1\"]}",
            }],
            "total": 1,
            "total_documents": 1,
            "ready_documents": 1,
            "total_chunks": 2,
            "total_bytes": 512,
            "page": 1,
            "page_size": 30,
            "total_pages": 1,
            "enabled": true,
            "visual_enrichment": false,
            "category_counts": {"all": 1, "text": 1},
            "activity": {"running": false, "pending_assets": 0, "in_progress_assets": 0, "done_assets": 1, "failed_assets": 0},
        }),
    );
    store.knowledge_activities.lock().unwrap().insert(
        1,
        json!({"running": true, "pending_assets": 2, "in_progress_assets": 1, "done_assets": 3, "failed_assets": 0}),
    );
    store.knowledge_contents.lock().unwrap().insert(
        (1, "doc-1".to_owned()),
        json!({
            "document": {
                "id": "doc-1",
                "title": "Design Doc",
                "filename": "design.md",
                "kind": ".md",
                "mime_type": "text/markdown",
                "size_bytes": 512,
                "chunk_count": 2,
                "asset_count": 1,
                "status": "ready",
                "scope": "library",
                "created_at": 1000,
                "updated_at": 2000,
            },
            "chunks": [{"index": 0, "text": "Hello Wave 2", "locator": "p1"}],
            "total_chunks": 1,
            "offset": 0,
            "limit": 80,
            "has_more": false,
        }),
    );
    store.knowledge_assets.lock().unwrap().insert(
        (1, "asset-1".to_owned()),
        json!({
            "id": "asset-1",
            "document_id": "doc-1",
            "mime_type": "image/png",
            "stored_name": "pic.png",
        }),
    );

    let mut tokens = HashMap::new();
    tokens.insert("tofu_live_k1".to_owned(), auth_ctx(1, "", &["chat"]));
    tokens.insert("tofu_live_k2".to_owned(), auth_ctx(2, "", &["chat"]));
    let host = spawn_host(
        Arc::clone(&store),
        AuthMode::Private,
        tokens,
        Some(data_dir),
        None,
    )
    .await;
    let h1 = [("Authorization", "Bearer tofu_live_k1")];
    let h2 = [("Authorization", "Bearer tofu_live_k2")];

    // 1. catalog
    let cat = send_http(host.addr, "GET", "/api/v4/knowledge", &h1, &[]).await;
    assert_eq!(cat.status, 200);
    assert_eq!(
        cat.json()["data"]["supported_extensions"]
            .as_array()
            .unwrap()
            .len(),
        62
    );
    assert_eq!(cat.json()["data"]["documents"][0]["id"], "doc-1");
    let bad_cat = send_http(
        host.addr,
        "GET",
        "/api/v4/knowledge?category=nope",
        &h1,
        &[],
    )
    .await;
    assert_eq!(bad_cat.status, 400);

    // 2. activity
    let act = send_http(host.addr, "GET", "/api/v4/knowledge/activity", &h1, &[]).await;
    assert_eq!(act.status, 200);
    assert_eq!(act.json()["data"]["running"], true);

    // 3. document content + owner 2 isolation
    let cont = send_http(
        host.addr,
        "GET",
        "/api/v4/knowledge/documents/doc-1/content?offset=0&limit=10",
        &h1,
        &[],
    )
    .await;
    assert_eq!(cont.status, 200);
    assert_eq!(cont.json()["data"]["chunks"][0]["text"], "Hello Wave 2");
    let cont_o2 = send_http(
        host.addr,
        "GET",
        "/api/v4/knowledge/documents/doc-1/content",
        &h2,
        &[],
    )
    .await;
    assert_eq!(cont_o2.status, 404);

    // 4. raw asset bytes (exact headers: NO Content-Disposition, private no-store, nosniff)
    let raw_resp = send_http(
        host.addr,
        "GET",
        "/api/v4/knowledge/assets/asset-1",
        &h1,
        &[],
    )
    .await;
    assert_eq!(raw_resp.status, 200);
    assert_eq!(raw_resp.body, raw_png);
    assert_eq!(raw_resp.header("content-type"), Some("image/png"));
    assert_eq!(raw_resp.header("cache-control"), Some("private, no-store"));
    assert_eq!(raw_resp.header("x-content-type-options"), Some("nosniff"));
    assert!(raw_resp.header("content-disposition").is_none());
    let raw_head = send_http(
        host.addr,
        "HEAD",
        "/api/v4/knowledge/assets/asset-1",
        &h1,
        &[],
    )
    .await;
    assert_eq!(raw_head.status, 200);
    assert!(raw_head.body.is_empty());
    let raw_o2 = send_http(
        host.addr,
        "GET",
        "/api/v4/knowledge/assets/asset-1",
        &h2,
        &[],
    )
    .await;
    assert_eq!(raw_o2.status, 404);

    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);

    // The native preview URL serves the same original bytes.
    let thumb = send_http(
        host.addr,
        "GET",
        "/api/v4/knowledge/assets/asset-1?thumbnail=1",
        &h1,
        &[],
    )
    .await;
    assert_eq!(thumb.status, 200);
    assert_eq!(thumb.body, raw_png);
    assert_eq!(thumb.header("content-type"), Some("image/png"));
    assert_eq!(thumb.header("cache-control"), Some("private, no-store"));
    assert_eq!(thumb.header("x-proxied-by"), None);
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── 5. Billing domain (4 endpoints) ──────────────────────────────────

#[tokio::test]
async fn billing_routes_cover_wallet_ledger_redeem_codes_payments_and_ascii_etag() {
    let store = Wave2MockStore::new();
    store.wallets.lock().unwrap().insert(
        "usr_alice".to_owned(),
        json!({
            "user_id": "usr_alice",
            "balance_micro": 5_500_000,
            "currency": "CREDIT",
            "low_balance_alert_micro": 500_000,
            "updated_at": 1_700_000_000,
        }),
    );
    store.wallets.lock().unwrap().insert(
        "usr_bob".to_owned(),
        json!({
            "user_id": "usr_bob",
            "balance_micro": 1_250_000,
            "currency": "CREDIT",
            "low_balance_alert_micro": 0,
            "updated_at": 1_700_000_010,
        }),
    );
    store.ledgers.lock().unwrap().insert(
        "usr_alice".to_owned(),
        vec![json!({
            "id": "led-1",
            "ts": 1_700_000_000,
            "amount_micro": 5_500_000,
            "kind": "bonus",
            "ref_type": "seed",
            "ref_id": "s1",
            "balance_after_micro": 5_500_000,
            "note": "Welcome",
        })],
    );
    store.redeem_codes.lock().unwrap().push(json!({
        "code": "PROMO-1",
        "amount_micro": 2_000_000,
        "batch": "b1",
        "created_by": "admin",
        "created_at": 1_700_000_000,
        "expires_at": 0,
        "redeemed_by": "",
        "redeemed_at": 0,
        "note": "Launch",
    }));
    store.payments.lock().unwrap().push(json!({
        "id": "pay-1",
        "user_id": "usr_alice",
        "provider": "stripe",
        "provider_id": "cs_1",
        "amount_minor": 1000,
        "currency": "usd",
        "credit_micro": 10_000_000,
        "status": "settled",
        "created_at": 1_700_000_000,
        "settled_at": 1_700_000_005,
    }));

    let mut tokens = HashMap::new();
    tokens.insert("tofu_admin_root".to_owned(), auth_ctx(1, "", &["admin"]));
    tokens.insert(
        "tofu_live_alice".to_owned(),
        auth_ctx(2, "usr_alice", &["chat"]),
    );
    let host = spawn_host(Arc::clone(&store), AuthMode::Private, tokens, None, None).await;
    let h_admin = [("Authorization", "Bearer tofu_admin_root")];
    let h_alice = [("Authorization", "Bearer tofu_live_alice")];

    // Empty-account wallet carries UTF-8 em-dash `—` and MUST match Python's ensure_ascii=True ETag!
    let w_empty = send_http(host.addr, "GET", "/api/v4/billing/wallet", &h_admin, &[]).await;
    assert_eq!(w_empty.status, 200);
    assert_eq!(
        w_empty.header("etag"),
        Some("W/\"4987c30aab7e34974513f46f45d4b20d\"")
    );

    // Alice own wallet + admin inspecting Bob + Alice forbidden from inspecting Bob
    let w_alice = send_http(host.addr, "GET", "/api/v4/billing/wallet", &h_alice, &[]).await;
    assert_eq!(w_alice.status, 200);
    assert_eq!(w_alice.json()["data"]["balance_credits"], 5.5);
    let w_admin_bob = send_http(
        host.addr,
        "GET",
        "/api/v4/billing/wallet?user_id=usr_bob",
        &h_admin,
        &[],
    )
    .await;
    assert_eq!(w_admin_bob.status, 200);
    assert_eq!(w_admin_bob.json()["data"]["balance_credits"], 1.25);
    let w_alice_bob = send_http(
        host.addr,
        "GET",
        "/api/v4/billing/wallet?user_id=usr_bob",
        &h_alice,
        &[],
    )
    .await;
    assert_eq!(w_alice_bob.status, 403);

    // Ledger
    let l_alice = send_http(
        host.addr,
        "GET",
        "/api/v4/billing/ledger?kinds=bonus&limit=10&offset=0",
        &h_alice,
        &[],
    )
    .await;
    assert_eq!(l_alice.status, 200);
    assert_eq!(
        l_alice.json()["data"]["entries"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        send_http(
            host.addr,
            "GET",
            "/api/v4/billing/ledger?limit=abc",
            &h_alice,
            &[]
        )
        .await
        .status,
        400
    );

    // Redeem codes (admin allowed, non-admin 403, invalid status 400)
    let rc_admin = send_http(
        host.addr,
        "GET",
        "/api/v4/billing/redeem-codes?batch=b1&status=unredeemed",
        &h_admin,
        &[],
    )
    .await;
    assert_eq!(rc_admin.status, 200);
    assert_eq!(rc_admin.json()["data"]["codes"][0]["code"], "PROMO-1");
    assert_eq!(
        send_http(
            host.addr,
            "GET",
            "/api/v4/billing/redeem-codes",
            &h_alice,
            &[]
        )
        .await
        .status,
        403
    );
    assert_eq!(
        send_http(
            host.addr,
            "GET",
            "/api/v4/billing/redeem-codes?status=bogus",
            &h_admin,
            &[],
        )
        .await
        .status,
        400
    );

    // Payments
    let p_alice = send_http(
        host.addr,
        "GET",
        "/api/v4/billing/payments?status=settled",
        &h_alice,
        &[],
    )
    .await;
    assert_eq!(p_alice.status, 200);
    assert_eq!(p_alice.json()["data"]["payments"][0]["id"], "pay-1");
    assert_eq!(
        send_http(
            host.addr,
            "GET",
            "/api/v4/billing/payments?user_id=usr_bob",
            &h_alice,
            &[],
        )
        .await
        .status,
        403
    );

    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);

    // `/billing/pricing` is native in Wave 7 (zero upstream hops); `/usage` and
    // `/usage/summary` were promoted in Wave 6 (proxy only on missing storage/fallback).
    let bp = send_http(host.addr, "GET", "/api/v4/billing/pricing", &h_admin, &[]).await;
    assert_eq!(bp.status, 200);
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── 6. Devices domain (6 endpoints) ──────────────────────────────────

#[tokio::test]
async fn devices_routes_cover_all_six_endpoints_validation_isolation_and_live_poll_fallthrough() {
    let tmp = TempDir::new("devices");
    let logs_dir = tmp.path().join("logs");
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(
        logs_dir.join("desktop_client_diag.log"),
        format!(
            "{}\n{}\n{}\n",
            json!({"ts": 100, "owner_user_id": 1, "text": "first"}),
            json!({"ts": 200, "owner_user_id": 2, "text": "other-owner"}),
            json!({"ts": 300, "owner_user_id": 1, "text": "second"}),
        ),
    )
    .unwrap();

    let store = Wave2MockStore::new();
    store.seed_record(
        "desktop.device_policy.v1",
        "1",
        json!({
            "version": 1,
            "owner": 1,
            "defaults": {"computer": "node-1", "server": Value::Null, "browser": Value::Null},
            "ceilings": {},
        }),
        3,
    );
    store.seed_record(
        "desktop.node.v1",
        "1:node-1",
        json!({
            "version": 1,
            "owner": 1,
            "nodeId": "node-1",
            "credentialId": "cred-b1",
            "name": "MacBook",
            "platform": "darwin",
            "kind": "computer",
            "state": "active",
            "pairedAt": 900,
            "updatedAt": 1000,
        }),
        1,
    );
    store.seed_record(
        "desktop.device_wait.v1",
        "1:wait-1",
        json!({
            "version": 1,
            "owner": 1,
            "waitId": "wait-1",
            "state": "pending",
            "conversationId": "conv-1",
            "device": {"selector": "MacBook", "agentId": "node-1", "name": "MacBook", "key": "k1"},
            "reason": "Run backup",
            "createdAt": 1000,
            "delivery": Value::Null,
            "closedAt": Value::Null,
            "closeReason": Value::Null,
        }),
        1,
    );
    store.seed_record(
        "desktop.device_wait.pending.v1",
        "1:wait-1",
        json!({
            "version": 1,
            "owner": 1,
            "waitId": "wait-1",
            "conversationId": "conv-1",
            "createdAt": 1000,
        }),
        1,
    );
    store.credentials.lock().unwrap().insert(
        (1, String::new()),
        vec![json!({
            "id": "cred-b1",
            "name": "MacBook",
            "prefix": "tofu_live_abc",
            "scopes": ["agents:bridge"],
            "created_at": 900.0,
            "last_used_at": 950.0,
            "disabled": false,
            "metadata": {},
        })],
    );

    let mut tokens = HashMap::new();
    tokens.insert("tofu_admin_o1".to_owned(), auth_ctx(1, "", &["admin"]));
    tokens.insert(
        "tofu_live_o1".to_owned(),
        auth_ctx(1, "", &["chat", "conversations"]),
    );
    tokens.insert(
        "tofu_live_o2".to_owned(),
        auth_ctx(2, "", &["chat", "conversations"]),
    );
    tokens.insert("tofu_live_chatonly".to_owned(), auth_ctx(1, "", &["chat"]));
    tokens.insert(
        "tofu_bridge_o1".to_owned(),
        auth_ctx(1, "", &["agents:bridge"]),
    );
    let host = spawn_host(
        Arc::clone(&store),
        AuthMode::Private,
        tokens,
        None,
        Some(logs_dir),
    )
    .await;
    let h_admin = [("Authorization", "Bearer tofu_admin_o1")];
    let h1 = [("Authorization", "Bearer tofu_live_o1")];
    let h2 = [("Authorization", "Bearer tofu_live_o2")];
    let h_chatonly = [("Authorization", "Bearer tofu_live_chatonly")];

    // Scope enforcement on device-waits (requires `conversations`)
    let r_waits_403 = send_http(
        host.addr,
        "GET",
        "/api/v4/desktop/device-waits",
        &h_chatonly,
        &[],
    )
    .await;
    assert_eq!(r_waits_403.status, 403);

    // 1. defaults
    let r_def = send_http(host.addr, "GET", "/api/v4/devices/defaults", &h1, &[]).await;
    assert_eq!(r_def.status, 200);
    assert_eq!(r_def.json()["data"]["defaults"]["computer"], "node-1");

    // 2. permissions
    let r_perm = send_http(host.addr, "GET", "/api/v4/devices/permissions", &h1, &[]).await;
    assert_eq!(r_perm.status, 200);
    assert_eq!(
        r_perm.json()["data"]["permissions"]["node-1"]["node_id"],
        "node-1"
    );

    // 3. device-waits (pending + includeClosed=true + sorted multi-key error + repeated param)
    let r_waits = send_http(host.addr, "GET", "/api/v4/desktop/device-waits", &h1, &[]).await;
    assert_eq!(r_waits.status, 200);
    assert_eq!(r_waits.json()["data"]["waits"][0]["waitId"], "wait-1");
    let r_waits_all = send_http(
        host.addr,
        "GET",
        "/api/v4/desktop/device-waits?includeClosed=true",
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_waits_all.status, 200);
    assert_eq!(
        r_waits_all.json()["data"]["waits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let r_waits_bad = send_http(
        host.addr,
        "GET",
        "/api/v4/desktop/device-waits?z=1&a=2",
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_waits_bad.status, 400);
    assert_eq!(
        r_waits_bad.json()["detail"],
        "Invalid device wait waitListQuery (waitListQuery): Additional properties are not allowed ('a', 'z' were unexpected)"
    );
    let r_waits_dup = send_http(
        host.addr,
        "GET",
        "/api/v4/desktop/device-waits?includeClosed=true&includeClosed=false",
        &h1,
        &[],
    )
    .await;
    assert_eq!(r_waits_dup.status, 400);

    // 4. nodes
    let r_nodes = send_http(host.addr, "GET", "/api/v4/desktop/nodes", &h1, &[]).await;
    assert_eq!(r_nodes.status, 200);
    assert_eq!(r_nodes.json()["data"]["nodes"][0]["node_id"], "node-1");

    // 5. devices
    let r_devs = send_http(host.addr, "GET", "/api/v4/desktop/devices", &h1, &[]).await;
    assert_eq!(r_devs.status, 200);
    assert_eq!(r_devs.json()["data"]["tokens"][0]["id"], "cred-b1");

    // 6. client-diag (newest-first; non-admin owner-filtered vs admin unfiltered)
    let diag_user = send_http(host.addr, "GET", "/api/v4/desktop/client-diag", &h1, &[]).await;
    assert_eq!(diag_user.status, 200);
    let user_entries = diag_user.json()["data"]["entries"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(user_entries.len(), 2);
    assert_eq!(user_entries[0]["preview"], "second");
    assert_eq!(user_entries[1]["preview"], "first");

    let diag_o2 = send_http(host.addr, "GET", "/api/v4/desktop/client-diag", &h2, &[]).await;
    assert_eq!(diag_o2.status, 200);
    assert_eq!(
        diag_o2.json()["data"]["entries"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        diag_o2.json()["data"]["entries"][0]["preview"],
        "other-owner"
    );

    let diag_admin = send_http(
        host.addr,
        "GET",
        "/api/v4/desktop/client-diag",
        &h_admin,
        &[],
    )
    .await;
    assert_eq!(diag_admin.status, 200);
    assert_eq!(
        diag_admin.json()["data"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Zero upstream hits before live poll
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);

    // Verify every single storage query across owner 1 carried an explicit owner field!
    let queries = store.recorded_queries();
    assert!(!queries.is_empty());
    for q in &queries {
        let has_owner = q
            .payload
            .get("user_id")
            .and_then(Value::as_i64)
            .is_some_and(|v| v > 0)
            || q.payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .is_some_and(|v| v > 0);
        assert!(has_owner, "missing explicit owner on {}", q.operation);
    }

    // Desktop poll and the live device reads are native even when a bridge
    // secret is present: the Rust host owns the route, not the Python proxy.
    store.clear_queries();
    let h_bridge = [("X-Bridge-Secret", "tofu_bridge_o1")];
    let poll = send_http(host.addr, "POST", "/api/desktop/poll", &h_bridge, b"{}").await;
    assert_eq!(poll.status, 200);
    assert!(poll.json().get("proxied").is_none());
    for live_ep in [
        "/api/v4/devices/permissions",
        "/api/v4/desktop/nodes",
        "/api/v4/desktop/devices",
    ] {
        let r = send_http(host.addr, "GET", live_ep, &h1, &[]).await;
        assert_eq!(r.status, 200);
        assert!(
            r.json().get("proxied").is_none(),
            "{live_ep} must stay native during a live poll"
        );
    }
    // /devices/defaults, /desktop/device-waits, and /desktop/client-diag STILL serve natively!
    assert_eq!(
        send_http(host.addr, "GET", "/api/v4/devices/defaults", &h1, &[])
            .await
            .json()["data"]["defaults"]["computer"],
        "node-1"
    );
    assert_eq!(host.upstream_hits.load(Ordering::SeqCst), 0);
}
