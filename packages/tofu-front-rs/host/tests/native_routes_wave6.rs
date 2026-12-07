//! Integration tests for Phase 5 Strangler Highway Wave 6 domains & write
//! expansion — covering all 129 newly migrated API v4 endpoints across 5 new
//! domain modules (`usage`, `activity`, `local_serve`, `model_intelligence`,
//! `dispatch`) and 28 deepened Wave 1–5 modules (`credentials`, `users`,
//! `skills`, `providers`, `automations`, `config_surface`, `browser`,
//! `devices`, `adapter`, `scheduler`, `uploads`, `channels`, `paper`,
//! `daily_report`, `mcp`, `research`, `oauth`, `oauth_accounts`, `router`,
//! `site_packs`, `logs`, `projects`, `swarm`, `agents`, `tasks`,
//! `conversations`, `orchestrations`, `motion`):
//! - Full read/write lifecycles with zero upstream hits
//! - Multi-owner isolation & fail-closed AuthGate/scope/admin refusal (401/403)
//! - RFC 7807 error envelopes, weak ETags (`304`), PBKDF2/Fernet vault round-trips,
//!   bound secret envelopes, SyncTeX/layout over pure-Rust gzip
//! - Dynamic proxy fallthrough verification for live-runtime/LLM/render cases.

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

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

type PaperArtifactMap = HashMap<(i64, String, String), (Value, Vec<String>)>;

#[derive(Default)]
struct Wave6MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    attempts: Mutex<HashMap<(i64, String), Value>>,
    active_workers: Mutex<Vec<Value>>,
    paper_artifacts: Mutex<PaperArtifactMap>,
    model_routing: Mutex<HashMap<i64, Value>>,
    task_results: Mutex<HashMap<(i64, String), Value>>,
    events: Mutex<HashMap<String, Vec<Value>>>,
    orch_runs: Mutex<HashMap<(i64, String), Value>>,
    timers: Mutex<HashMap<(i64, String), String>>,
    tenant_users: Mutex<HashMap<i64, Value>>,
    next_user_id: AtomicUsize,
}

impl Wave6MockStore {
    fn new() -> Arc<Self> {
        let s = Self::default();
        s.next_user_id.store(100, Ordering::SeqCst);
        Arc::new(s)
    }

    fn seed_record(&self, ns: &str, key: &str, value: Value, version: i64) {
        self.records
            .lock()
            .unwrap()
            .insert((ns.to_owned(), key.to_owned()), (value, version));
    }

    fn seed_conversation(&self, owner: i64, id: &str, conv: Value) {
        self.conversations
            .lock()
            .unwrap()
            .insert((owner, id.to_owned()), conv);
    }

    fn seed_turn(&self, owner: i64, conv_id: &str, turn_id: &str, turn: Value) {
        self.turns
            .lock()
            .unwrap()
            .insert((owner, conv_id.to_owned(), turn_id.to_owned()), turn);
    }

    fn seed_attempt(&self, owner: i64, attempt_id: &str, attempt: Value) {
        self.attempts
            .lock()
            .unwrap()
            .insert((owner, attempt_id.to_owned()), attempt);
    }

    fn seed_task_result(&self, owner: i64, task_id: &str, rec: Value, evs: Vec<Value>) {
        self.task_results
            .lock()
            .unwrap()
            .insert((owner, task_id.to_owned()), rec);
        self.events.lock().unwrap().insert(task_id.to_owned(), evs);
    }

    fn seed_orch_run(&self, owner: i64, run_id: &str, run: Value) {
        self.orch_runs
            .lock()
            .unwrap()
            .insert((owner, run_id.to_owned()), run);
    }
}

impl ApiStoragePort for Wave6MockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "timer.get" => {
                let key = (owner, payload["timer_id"].as_str().unwrap().to_owned());
                Ok(self.timers.lock().unwrap().get(&key).map_or(Value::Null, |status| {
                    json!({"status": status})
                }))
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
                    .map(|(val, ver)| json!({"key": key, "value": val, "version": ver}))
                    .unwrap_or(Value::Null))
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
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                let guard = self.records.lock().unwrap();
                let mut rows: Vec<Value> = guard
                    .iter()
                    .filter(|((row_ns, key), _)| {
                        row_ns == ns
                            && key.starts_with(prefix)
                            && (after.is_empty() || key.as_str() > after)
                    })
                    .map(|((_, key), (val, ver))| json!({"key": key, "value": val, "version": ver}))
                    .collect();
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "conversation.get" => {
                // The native authority selects messages with `derive_messages`;
                // `include_messages` is the retired Python read-boundary name.
                // Catch a route regression here instead of materializing a
                // multi-megabyte transcript for a metadata-only read.
                if !payload.contains_key("derive_messages")
                    && payload.contains_key("include_messages")
                {
                    return Err(RouteStorageError::new(
                        "database_protocol_error",
                        "conversation.get requires derive_messages",
                        false,
                        None,
                        None,
                    ));
                }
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
            "conversation.list" => {
                let guard = self.conversations.lock().unwrap();
                let items: Vec<Value> = guard
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(items))
            }
            "conversation.turn_usage" => Ok(json!({"turns": []})),
            "conversation.activity_dates" => {
                let n = payload
                    .get("day_boundaries_ms")
                    .and_then(Value::as_array)
                    .map(|a| a.len().saturating_sub(1))
                    .unwrap_or(0);
                Ok(json!({"counts": vec![0; n]}))
            }
            "turn.get" => {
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
            "attempt.get" => {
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
                let items: Vec<Value> = self
                    .active_workers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|row| {
                        owner == 0
                            || row
                                .get("userId")
                                .or_else(|| row.get("user_id"))
                                .and_then(Value::as_i64)
                                .is_none_or(|u| u == owner)
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(items))
            }
            "model_routing.get" => Ok(self
                .model_routing
                .lock()
                .unwrap()
                .get(&owner)
                .cloned()
                .unwrap_or(Value::Null)),
            "usage.query" => {
                let entries = self
                    .records
                    .lock()
                    .unwrap()
                    .get(&("usage.rows".to_owned(), owner.to_string()))
                    .map(|(v, _)| v.clone())
                    .unwrap_or_else(|| json!([]));
                Ok(entries)
            }
            "usage.summary" => Ok(json!({
                "total_tokens": 1200,
                "input_tokens": 800,
                "output_tokens": 400,
                "total_cost": 0.012,
                "call_count": 3,
                "by_model": {},
            })),
            "task_results.replay_get" => {
                let tid = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .task_results
                    .lock()
                    .unwrap()
                    .get(&(owner, tid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "event.bounds" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let guard = self.events.lock().unwrap();
                let count = guard.get(tid).map(Vec::len).unwrap_or(0) as i64;
                if count == 0 {
                    Ok(json!({"retained_count": 0, "base_cursor": 0, "next_cursor": 0}))
                } else {
                    Ok(json!({"retained_count": count, "base_cursor": 1, "next_cursor": count + 1}))
                }
            }
            "event.list" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let after_seq = payload
                    .get("after_sequence")
                    .or_else(|| payload.get("after_seq"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let guard = self.events.lock().unwrap();
                let rows: Vec<Value> = guard
                    .get(tid)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, ev)| {
                        let seq = (i as i64) + 1;
                        if seq > after_seq {
                            Some(json!({"sequence": seq, "event": ev}))
                        } else {
                            None
                        }
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            "orchestration.run.get" => {
                let run_id = payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .orch_runs
                    .lock()
                    .unwrap()
                    .get(&(owner, run_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "paper.artifact.get" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let build_id = payload
                    .get("build_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let key = (owner, format!("{doc_id}/{build_id}"), name);
                Ok(self
                    .paper_artifacts
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map(|(meta, _)| meta.clone())
                    .unwrap_or(Value::Null))
            }
            "paper.artifact.chunk.get" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let build_id = payload
                    .get("build_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let idx = payload
                    .get("chunk_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let key = (owner, format!("{doc_id}/{build_id}"), name);
                Ok(self
                    .paper_artifacts
                    .lock()
                    .unwrap()
                    .get(&key)
                    .and_then(|(_, chunks)| chunks.get(idx))
                    .map(|b64| json!({"data_base64": b64}))
                    .unwrap_or(Value::Null))
            }
            "paper.document.get" | "paper.report.get" | "paper.build.get" => Ok(Value::Null),
            "paper.document.list"
            | "paper.library.list"
            | "paper.notes.list"
            | "paper.folders.list"
            | "daily_report.list"
            | "queue.list"
            | "credential.list"
            | "scheduled_task.list"
            | "automation.definition.list"
            | "automation.run.list"
            | "orchestration.definition.list"
            | "orchestration.run.list"
            | "device.wait.list"
            | "device.node.list" => Ok(json!([])),
            "daily_report.get" | "scheduled_task.get" | "channel.outbox.get" => Ok(Value::Null),
            "channel.outbox.list" => Ok(json!([])),
            "tenant.user.get" => {
                let uid = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let email = payload.get("email").and_then(Value::as_str);
                let guard = self.tenant_users.lock().unwrap();
                if let Some(em) = email {
                    Ok(guard
                        .values()
                        .find(|u| {
                            u.get("email")
                                .and_then(Value::as_str)
                                .is_some_and(|e| e.eq_ignore_ascii_case(em))
                        })
                        .cloned()
                        .unwrap_or(Value::Null))
                } else {
                    Ok(guard.get(&uid).cloned().unwrap_or(Value::Null))
                }
            }
            "tenant.user.get_by_email" => {
                let email = payload.get("email").and_then(Value::as_str).unwrap_or("");
                let guard = self.tenant_users.lock().unwrap();
                Ok(guard
                    .values()
                    .find(|u| {
                        u.get("email")
                            .and_then(Value::as_str)
                            .is_some_and(|e| e.eq_ignore_ascii_case(email))
                    })
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "tenant.user.authentication" => {
                let email = payload.get("email").and_then(Value::as_str).unwrap_or("");
                let guard = self.tenant_users.lock().unwrap();
                let found = guard.values().find(|u| {
                    u.get("email")
                        .and_then(Value::as_str)
                        .is_some_and(|e| e.eq_ignore_ascii_case(email))
                });
                Ok(found
                    .map(|u| {
                        json!({
                            "user": u,
                            "password_hash": u.get("password_hash").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .unwrap_or(Value::Null))
            }
            "tenant.user.list" => {
                let guard = self.tenant_users.lock().unwrap();
                Ok(Value::Array(guard.values().cloned().collect()))
            }
            "billing.wallet.get" => Ok(json!({
                "user_id": owner,
                "balance_cents": 0,
                "currency": "USD",
            })),
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "orchestration.run.create" => {
                let run_id = payload["run_id"].as_str().unwrap().to_owned();
                assert!(payload["user_id"].as_i64().is_some());
                assert!(_command_id.is_some_and(|id| id.ends_with(&run_id)));
                assert!(!payload.contains_key("definition"));
                let completed = &payload["completed_control_flow"];
                assert_eq!(completed["events"][0]["type"], "execution_journal_start");
                assert_eq!(completed["events"][1]["type"], "execution_journal_ready");
                assert_eq!(completed["events"][2]["type"], "flow_start");
                assert_eq!(completed["events"][3]["type"], "flow_complete");
                self.orch_runs.lock().unwrap().insert((owner, run_id.clone()), json!({
                    "id": run_id, "status": "done", "final": completed["final"],
                    "definition": completed["definition"],
                }));
                Ok(json!({"created":true,"completed_control_flow":true}))
            }
            "timer.cancel" => {
                assert!(_command_id.is_some_and(|id| id.starts_with("timer.cancel:")));
                assert!(!payload["now"].as_str().unwrap().is_empty());
                let key = (owner, payload["timer_id"].as_str().unwrap().to_owned());
                let mut timers = self.timers.lock().unwrap();
                let changed = timers.get_mut(&key).is_some_and(|status| {
                    if status != "active" {
                        return false;
                    }
                    *status = "cancelled".to_owned();
                    true
                });
                Ok(json!({"changed": changed}))
            }
            "record.put" => {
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
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let expected = payload.get("expected_version").and_then(Value::as_i64);
                let mut guard = self.records.lock().unwrap();
                let current_ver = guard
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if let Some(exp) = expected {
                    if exp != current_ver {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version conflict",
                            false,
                            None,
                            None,
                        ));
                    }
                }
                let next_ver = current_ver + 1;
                guard.insert((ns, key), (value, next_ver));
                Ok(json!({"version": next_ver}))
            }
            "record.delete" => {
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
                let removed = self.records.lock().unwrap().remove(&(ns, key)).is_some();
                Ok(json!({"deleted": removed}))
            }
            "tenant.user.create" => {
                let uid = self.next_user_id.fetch_add(1, Ordering::SeqCst) as i64;
                let mut row = payload.clone();
                let str_id = row
                    .get("user_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("usr_{uid}"));
                row.insert("id".to_owned(), Value::String(str_id.clone()));
                row.insert("user_id".to_owned(), Value::String(str_id));
                row.insert("owner_user_id".to_owned(), Value::from(uid));
                row.entry("status".to_owned())
                    .or_insert_with(|| Value::String("active".to_owned()));
                row.entry("role".to_owned())
                    .or_insert_with(|| Value::String("user".to_owned()));
                row.entry("created_at".to_owned())
                    .or_insert_with(|| json!(1_700_000_000));
                let val = Value::Object(row);
                self.tenant_users.lock().unwrap().insert(uid, val.clone());
                Ok(val)
            }
            "automation.skills.source.update" => {
                let owner_id = payload.get("owner_id").and_then(Value::as_i64).unwrap_or(1);
                let env = payload
                    .get("environment")
                    .and_then(Value::as_str)
                    .unwrap_or("prod");
                let active = payload
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let cred_ref = payload
                    .get("credential_ref")
                    .cloned()
                    .unwrap_or(Value::Null);
                let cred_seal = payload
                    .get("credential_seal")
                    .cloned()
                    .unwrap_or(Value::Null);
                let req_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("req-1");
                let now_ms = payload
                    .get("now_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(1_700_000_000_000);
                let entity = json!({
                    "contract": "tofu.automation-skill-source/v1",
                    "id": "mtskills",
                    "ownerId": owner_id,
                    "tenantId": Value::Null,
                    "environment": env,
                    "active": active,
                    "credentialRef": cred_ref,
                    "credentialSeal": cred_seal,
                    "createdAt": now_ms,
                    "updatedAt": now_ms,
                    "command": {
                        "id": req_id,
                        "digest": "0".repeat(64),
                        "actorSubjectId": "usr_1",
                    }
                });
                Ok(json!({
                    "key": format!("{owner_id}:mtskills"),
                    "value": entity,
                    "version": 1,
                }))
            }
            "credential.create" => Ok(json!({
                "key_id": "key_w6_test",
                "prefix": "tofu_w6",
                "created_at": 1_700_000_000,
            })),
            "billing.deposit" => Ok(json!({"ok": true, "balance_cents": 500})),
            "model_routing.put" => {
                let doc = payload.get("document").cloned().unwrap_or(json!({}));
                let mut guard = self.model_routing.lock().unwrap();
                let next_ver = guard
                    .get(&owner)
                    .and_then(|v| v.get("version"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    + 1;
                guard.insert(owner, json!({"document": doc, "version": next_ver}));
                Ok(json!({"version": next_ver}))
            }
            "paper.artifact.lease.create" => Ok(json!({"lease_id": "lease-w6"})),
            "paper.artifact.lease.release" => Ok(json!({"released": true})),
            "device_policy.commit" => Ok(json!({"version": 1})),
            _ => Ok(json!({"ok": true})),
        }
    }
}

struct MockValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for MockValidator {
    fn validate(&self, raw_token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(raw_token).cloned())
    }
}

fn auth_ctx(owner_id: i64, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("key_{owner_id}"),
        name: format!("User {owner_id}"),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_id),
        account_user_id: format!("usr_{owner_id}"),
        tenant_id: None,
    }
}

fn unique_scratch_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("tofu_w6_test_{}_{}_{}", tag, std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    dir
}

struct TestServer {
    addr: SocketAddr,
    upstream_hits: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    data_dir: PathBuf,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

async fn spawn_host(
    store: Arc<Wave6MockStore>,
    mode: AuthMode,
    tokens: HashMap<String, AuthContext>,
    data_dir: PathBuf,
) -> TestServer {
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&upstream_hits);
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = up_listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"data":{"upstream":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Proxied-By: upstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mode_provider = Arc::new(move || AuthModeState {
        mode,
        since: 0.0,
        set_by: "env".to_owned(),
        source: "env",
    });
    let validator = Arc::new(MockValidator { tokens });
    let auth_gate = Arc::new(AuthGate::with_policy(validator, mode, false));
    let native_routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(mode_provider)
        .with_data_dir(&data_dir)
        .with_logs_dir(data_dir.join("logs"));

    let host_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_addr = host_listener.local_addr().unwrap();
    let cfg = Config {
        listen: host_addr,
        upstream: format!("http://{up_addr}").parse().unwrap(),
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(cfg)
        .unwrap()
        .with_auth(auth_gate)
        .with_native_routes(native_routes);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(host_listener, host, rx).await;
    });

    TestServer {
        addr: host_addr,
        upstream_hits,
        shutdown: Some(tx),
        data_dir,
    }
}

struct HttpResp {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "invalid json (status {}): {e}; body={:?}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn send_body(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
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
    let body_bytes = if hdrs
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(&raw[split + 4..])
    } else {
        raw[split + 4..].to_vec()
    };
    HttpResp {
        status,
        headers: hdrs,
        body: body_bytes,
    }
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let len_str = std::str::from_utf8(&data[..pos]).unwrap_or("0").trim();
        let len = usize::from_str_radix(len_str.split(';').next().unwrap_or("0"), 16).unwrap_or(0);
        data = &data[pos + 2..];
        if len == 0 || data.len() < len {
            break;
        }
        out.extend_from_slice(&data[..len]);
        data = if data.len() >= len + 2 {
            &data[len + 2..]
        } else {
            &[]
        };
    }
    out
}

async fn send(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> HttpResp {
    send_body(addr, method, path, headers, b"").await
}

fn default_tokens() -> HashMap<String, AuthContext> {
    let mut m = HashMap::new();
    m.insert(
        "tofu_admin_1".to_owned(),
        auth_ctx(
            1,
            &[
                "admin",
                "chat",
                "conversations",
                "tasks",
                "usage",
                "agents:swarm",
                "agents:paper",
            ],
        ),
    );
    m.insert(
        "tofu_user_1".to_owned(),
        auth_ctx(
            1,
            &[
                "chat",
                "conversations",
                "tasks",
                "usage",
                "agents:swarm",
                "agents:paper",
            ],
        ),
    );
    m.insert(
        "tofu_user_2".to_owned(),
        auth_ctx(
            2,
            &[
                "chat",
                "conversations",
                "tasks",
                "usage",
                "agents:swarm",
                "agents:paper",
            ],
        ),
    );
    m.insert("tofu_chat_only".to_owned(), auth_ctx(1, &["chat"]));
    m
}

#[tokio::test]
async fn orchestration_run_retains_owned_ephemeral_cursor_replay() {
    let store = Wave6MockStore::new();
    let host = spawn_host(
        Arc::clone(&store),
        AuthMode::Private,
        default_tokens(),
        unique_scratch_dir("orchestration-ephemeral"),
    ).await;
    let owner = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];
    let path = "/api/v4/orchestrations/run";
    let input = json!({
        "definition": {
            "name":"Ephemeral flow",
            "nodes":[
                {"id":"start","type":"control","kind":"start","params":{"seed":"seed"}},
                {"id":"stop","type":"control","kind":"stop"}
            ],
            "edges":[{"from":"start","to":"stop"}]
        }
    });
    let response = send_body(host.addr, "POST", path, &owner, input.to_string().as_bytes()).await;
    assert_eq!(response.status, 200, "{:?}", response.json());
    let response = response.json();
    assert_eq!(response["data"]["start"]["kind"], "ephemeral");
    let id = response["data"]["start"]["id"].as_str().unwrap();
    let poll = format!("{path}/poll/{id}");
    let replay = send(host.addr, "GET", &poll, &owner).await;
    assert_eq!(replay.status, 200);
    let replay = replay.json();
    let data = &replay["data"];
    assert_eq!(data["format"], "tofu.task-replay/v1");
    assert_eq!(data["done"], true);
    assert_eq!(data["caught_up"], true);
    assert_eq!(data["result"]["final"], "seed");
    assert_eq!(data["events"][0]["type"], "flow_start");
    assert_eq!(data["events"][1]["type"], "flow_complete");
    assert_eq!(data["events"][2]["type"], "done");
    assert_eq!(data["next_cursor"], 3);
    let tail = send(host.addr, "GET", &format!("{poll}?cursor=2"), &owner).await.json();
    assert_eq!(tail["data"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(tail["data"]["events"][0]["seq"], 2);
    let future = send(host.addr, "GET", &format!("{poll}?cursor=9"), &owner).await.json();
    assert_eq!(future["data"]["cursor"], json!({"requested":9,"next":3,"reset":true}));
    let abort = format!("{path}/abort/{id}");
    assert_eq!(send_body(host.addr, "POST", &abort, &owner, b"{}").await.status, 409);
    let other = [("Authorization", "Bearer tofu_user_2")];
    assert_eq!(send(host.addr, "GET", &poll, &other).await.status, 404);
    assert_eq!(send_body(host.addr, "POST", &abort, &other, b"{}").await.status, 404);
    assert!(store.orch_runs.lock().unwrap().is_empty());
    let effectful = json!({"definition": tofu_orchestration::specs::build_autopilot_definition(
        "Autopilot", 2, "worker", "standard", "standard",
    )});
    let response = send_body(host.addr, "POST", path, &owner, effectful.to_string().as_bytes()).await;
    assert_eq!(response.status, 501);
    assert_eq!(host.upstream_hits.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn orchestration_task_runs_inline_control_flow_and_refuses_effects() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("orchestration-control");
    let host = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let headers = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];
    let path = "/api/v4/orchestrations/tasks";
    let input = json!({
        "definition": {
            "name":"Control flow",
            "nodes":[
                {"id":"start","type":"control","kind":"start"},
                {
                    "id":"child","type":"subflow",
                    "params":{"scope":"inline","definition":{
                        "name":"Inline child",
                        "nodes":[
                            {"id":"start","type":"control","kind":"start"},
                            {"id":"stop","type":"control","kind":"stop"}
                        ],
                        "edges":[{"from":"start","to":"stop"}]
                    }}
                },
                {"id":"stop","type":"control","kind":"stop"}
            ],
            "edges":[{"from":"start","to":"child"},{"from":"child","to":"stop"}]
        },
        "input":"result"
    });
    let response = send_body(host.addr, "POST", path, &headers, input.to_string().as_bytes()).await;
    assert_eq!(response.status, 201, "{:?}", response.json());
    let response = response.json();
    assert_eq!(response["data"]["start"]["kind"], "durable");
    assert_eq!(response["data"]["definitionSource"], "inline");
    let id = response["data"]["start"]["id"].as_str().unwrap();
    let run_path = format!("{path}/{id}");
    let detail = send(host.addr, "GET", &run_path, &headers).await;
    assert_eq!(detail.status, 200);
    assert_eq!(detail.json()["data"]["run"]["status"], "done");
    assert_eq!(detail.json()["data"]["run"]["final"], "result");
    let other = [("Authorization", "Bearer tofu_user_2")];
    assert_eq!(send(host.addr, "GET", &run_path, &other).await.status, 404);

    let effectful = json!({"definition": tofu_orchestration::specs::build_autopilot_definition(
        "Autopilot", 2, "worker", "standard", "standard",
    )});
    let response = send_body(host.addr, "POST", path, &headers, effectful.to_string().as_bytes()).await;
    assert_eq!(response.status, 501);
    assert_eq!(response.json()["code"], "execution_operation_unsupported");
    assert_eq!(store.orch_runs.lock().unwrap().len(), 1);
    assert_eq!(host.upstream_hits.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn managed_local_deployments_reopen_the_owner_ledger() {
    let dir = unique_scratch_dir("managed-local-ledger");
    let ledger = dir.join("config/local_serve.json");
    let models = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = models.local_addr().unwrap().port();
    let model_hit = tokio::spawn(async move {
        let (mut socket, _) = models.accept().await.unwrap();
        let mut request = [0; 1024];
        let count = socket.read(&mut request).await.unwrap();
        assert!(request[..count].starts_with(b"GET /v1/models HTTP/1.1\r\n"));
        let body = r#"{"data":[{"id":"native-test-model"}]}"#;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
    });
    let persisted = json!({"instances":[
        {"id":"ls_owned","owner_user_id":1,"status":"planned"},
        {"id":"ls_legacy","status":"running","pid":2147483647},
        {"id":"ls_interrupted","owner_user_id":"1","status":"starting"},
        {"id":"ls_other","owner_user_id":2,"status":"planned"},
        {"id":"ls_ready","owner_user_id":1,"status":"running","port":port,
         "pid":std::process::id(),"served_name":"native-test-model"},
    ]});
    let raw = persisted.to_string();
    std::fs::write(&ledger, &raw).unwrap();
    let logs = dir.join("local_serve/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("ls_ready.log"), "native test model ready\n").unwrap();
    let srv = spawn_host(Wave6MockStore::new(), AuthMode::Private, default_tokens(), dir).await;
    let auth = [("Authorization", "Bearer tofu_admin_1")];
    let path = "/api/v4/local-serve/deployments";
    let response = send(srv.addr, "GET", path, &auth).await;
    assert_eq!(response.status, 200, "{}", response.json());
    let body = response.json();
    let rows = body["data"]["instances"].as_array().expect("native ledger rows");
    assert_eq!(rows.iter().map(|row| row["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["ls_owned", "ls_legacy", "ls_interrupted", "ls_ready"]);
    assert_eq!(rows[0]["status"], "planned");
    assert_eq!(rows[1]["status"], "stopped");
    assert_eq!(rows[1]["pid_alive"], false);
    assert_eq!(rows[2]["status"], "failed");
    assert!(rows[2]["diagnosis"].is_object());
    assert_eq!(rows[3]["pid_alive"], true);
    assert_eq!(rows[3]["serving"], true);
    assert_eq!(rows[3]["log_tail"], "native test model ready\n");
    model_hit.await.unwrap();
    assert_eq!(body["data"]["engines"]["llamacpp"], "llama.cpp");
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_to_string(&ledger).unwrap(), raw);
    std::fs::write(&ledger, "invalid ledger").unwrap();
    assert_eq!(send(srv.addr, "GET", path, &auth).await.status, 500);
    assert_eq!(std::fs::read_to_string(ledger).unwrap(), "invalid ledger");
}

#[tokio::test]
async fn wave6_new_domains_usage_activity_local_serve_model_intel_dispatch() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("new_domains");
    // Seed a fresh OpenRouter pricing cache so GET /openrouter-pricing serves natively.
    let or_dir = dir.join("openrouter");
    std::fs::create_dir_all(&or_dir).unwrap();
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    std::fs::write(
        or_dir.join("models.json"),
        serde_json::to_string(&json!({"fetched_at": now_s, "models": []})).unwrap(),
    )
    .unwrap();
    // Seed a dummy record to exercise record.get/list
    store.seed_record("test.ns", "k1", json!({"ok": true}), 1);
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [("Authorization", "Bearer tofu_admin_1")];
    let h_chat = [("Authorization", "Bearer tofu_chat_only")];

    // 401 unauthenticated & 403 scope refusal on /api/v4/usage
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/usage", &[]).await.status,
        401
    );
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/usage", &h_chat).await.status,
        403
    );

    // GET /api/v4/usage + ETag 304 + /usage/summary
    let u = send(srv.addr, "GET", "/api/v4/usage", &h_admin).await;
    assert_eq!(u.status, 200);
    let etag = u.headers.get("etag").expect("weak etag").clone();
    let u304 = send(
        srv.addr,
        "GET",
        "/api/v4/usage",
        &[
            ("Authorization", "Bearer tofu_admin_1"),
            ("If-None-Match", &etag),
        ],
    )
    .await;
    assert_eq!(u304.status, 304);
    let us = send(srv.addr, "GET", "/api/v4/usage/summary", &h_admin).await;
    assert_eq!(us.status, 200);

    // GET /api/v4/activity/background
    let act = send(srv.addr, "GET", "/api/v4/activity/background", &h_admin).await;
    assert_eq!(act.status, 200);
    assert!(act.json()["data"].is_object());

    // GET /api/v4/local-serve/{deployments,hardware,recommendations}
    for ep in [
        "/api/v4/local-serve/deployments",
        "/api/v4/local-serve/hardware",
        "/api/v4/local-serve/recommendations",
    ] {
        let r = send(srv.addr, "GET", ep, &h_admin).await;
        assert_eq!(r.status, 200, "GET {ep}");
    }

    // model-intelligence: GET aa & openrouter-pricing + PUT aa/key (admin-only)
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/model-intelligence/aa", &h_admin)
            .await
            .status,
        200
    );
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/model-intelligence/openrouter-pricing",
            &h_admin,
        )
        .await
        .status,
        200
    );
    assert_eq!(
        send_body(
            srv.addr,
            "PUT",
            "/api/v4/model-intelligence/aa/key",
            &[
                ("Authorization", "Bearer tofu_user_1"),
                ("Content-Type", "application/json")
            ],
            br#"{"api_key":"aa_secret"}"#,
        )
        .await
        .status,
        403
    );
    let put_aa = send_body(
        srv.addr,
        "PUT",
        "/api/v4/model-intelligence/aa/key",
        &[
            ("Authorization", "Bearer tofu_admin_1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"api_key":""}"#,
    )
    .await;
    assert_eq!(put_aa.status, 200);

    // dispatch: 4 read endpoints (all native when 0 offerings and no proxied traffic yet)
    for ep in [
        "/api/v4/dispatch/endpoint-metrics",
        "/api/v4/dispatch/key-stats",
        "/api/v4/dispatch/model-health",
        "/api/v4/dispatch/quota",
    ] {
        let r = send(srv.addr, "GET", ep, &h_admin).await;
        assert_eq!(r.status, 200, "GET {ep}");
    }

    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);

    // Non-empty AA key save triggers live HTTPS refresh -> dynamic fallthrough!
    let put_aa_live = send_body(
        srv.addr,
        "PUT",
        "/api/v4/model-intelligence/aa/key",
        &[
            ("Authorization", "Bearer tofu_admin_1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"api_key":"aa_secret_1234567890"}"#,
    )
    .await;
    assert_eq!(put_aa_live.status, 200);
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wave6_fernet_credentials_users_skills_and_provider_secrets() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("vault_users");
    // Seed a dummy record to exercise record.get/list
    store.seed_record("test.ns", "k1", json!({"ok": true}), 1);
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];

    // Credentials vault CRUD + Fernet reveal + 401 unauthenticated check
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/credentials",
            &[("Content-Type", "application/json")],
            br#"{"name":"my_token","value":"secret-1234567890"}"#,
        )
        .await
        .status,
        401
    );
    let c_post = send_body(
        srv.addr,
        "POST",
        "/api/v4/credentials",
        &h_admin,
        br#"{"name":"my_token","value":"secret-1234567890","note":"wave6"}"#,
    )
    .await;
    assert_eq!(c_post.status, 200);
    let c_rev = send_body(
        srv.addr,
        "POST",
        "/api/v4/credentials/my_token/reveal",
        &h_admin,
        b"{}",
    )
    .await;
    assert_eq!(c_rev.status, 200);
    assert_eq!(c_rev.json()["data"]["value"], "secret-1234567890");
    let c_del = send(srv.addr, "DELETE", "/api/v4/credentials/my_token", &h_admin).await;
    assert_eq!(c_del.status, 200);

    // Users: POST /users (admin), POST /users/signup, POST /users/login
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/users",
            &h_user,
            br#"{"email":"new@example.com","password":"password1234"}"#,
        )
        .await
        .status,
        403
    );
    let u_create = send_body(
        srv.addr,
        "POST",
        "/api/v4/users",
        &h_admin,
        br#"{"email":"alice@example.com","password":"strongpassword123","display_name":"Alice"}"#,
    )
    .await;
    assert!(
        matches!(u_create.status, 200 | 201),
        "status={}",
        u_create.status
    );
    let u_login = send_body(
        srv.addr,
        "POST",
        "/api/v4/users/login",
        &[("Content-Type", "application/json")],
        br#"{"email":"alice@example.com","password":"strongpassword123"}"#,
    )
    .await;
    assert_eq!(u_login.status, 200);
    assert!(u_login.headers.contains_key("set-cookie"));
    let u_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/users/login",
        &[("Content-Type", "application/json")],
        br#"{"email":"alice@example.com","password":"wrongpassword"}"#,
    )
    .await;
    assert_eq!(u_bad.status, 401);

    // Skills: PUT /api/v4/skills/{id}/env (checks skill existence -> 404 before body parse, matching Python)
    let sk_miss = send_body(
        srv.addr,
        "PUT",
        "/api/v4/skills/demo-skill/env",
        &h_admin,
        br#"{"name":"bad-name!","value":"x"}"#,
    )
    .await;
    assert_eq!(sk_miss.status, 404);

    // Providers: GET /providers/catpaw/local-import + model-routing credential secret replace/reveal
    let cat = send(
        srv.addr,
        "GET",
        "/api/v4/providers/catpaw/local-import",
        &h_admin,
    )
    .await;
    assert_eq!(cat.status, 200);
    let sec_miss = send_body(
        srv.addr,
        "POST",
        "/api/v4/model-routing/credentials/missing-cred/secret/reveal",
        &h_admin,
        b"{}",
    )
    .await;
    assert_eq!(sec_miss.status, 404);
    let sec_put_miss = send_body(
        srv.addr,
        "PUT",
        "/api/v4/model-routing/credentials/missing-cred/secret",
        &h_admin,
        br#"{"expected_revision":0,"secret":"sk-test-1234567890"}"#,
    )
    .await;
    assert_eq!(sec_put_miss.status, 404);

    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn standalone_push_authenticates_subscribes_and_delivers_native_events() {
    #[derive(Default)]
    struct AbortRecorder(Mutex<Vec<(i64, String)>>);

    impl tofu_front_host::routes::execution::TaskExecutionPort for AbortRecorder {
        fn start_task(
            &self,
            _: i64,
            _: &Value,
        ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
            unreachable!("socket admission does not start tasks")
        }

        fn abort_task(
            &self,
            owner: i64,
            task_id: &str,
        ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
            self.0.lock().unwrap().push((owner, task_id.to_owned()));
            Ok(json!({"accepted": true}))
        }
    }

    async fn handshake(addr: SocketAddr, extra: &str) -> (TcpStream, String) {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /api/push HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Protocol: tofu.push.v1, tofu.origin-proof.test\r\n{extra}\r\n"
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            response.push(socket.read_u8().await.unwrap());
        }
        (socket, String::from_utf8(response).unwrap().to_ascii_lowercase())
    }
    async fn send_frame(socket: &mut TcpStream, text: &str) {
        let length = u8::try_from(text.len()).unwrap();
        assert!(length < 126);
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut frame = vec![0x81, 0x80 | length];
        frame.extend(mask);
        frame.extend(text.bytes().enumerate().map(|(i, byte)| byte ^ mask[i % 4]));
        socket.write_all(&frame).await.unwrap();
    }
    async fn read_frame(socket: &mut TcpStream) -> (u8, Vec<u8>) {
        let kind = socket.read_u8().await.unwrap();
        let length = match socket.read_u8().await.unwrap() {
            126 => usize::from(socket.read_u16().await.unwrap()),
            length if length < 126 => usize::from(length),
            length => panic!("expected an unmasked short or extended frame, got {length}"),
        };
        let mut data = vec![0; length];
        socket.read_exact(&mut data).await.unwrap();
        (kind, data)
    }

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hub = Arc::new(tofu_front_host::push::hub::PushHub::new());
        let aborts = Arc::new(AbortRecorder::default());
        let host = FrontHost::new(Config {
            listen: addr,
            upstream: "http://127.0.0.1:1".parse().unwrap(),
            static_root: PathBuf::new(),
            index_file: PathBuf::new(),
            push_secret: None,
            push_bridge: None,
            proxy_secret: None,
        })
        .unwrap()
        .with_standalone(true)
        .with_auth(Arc::new(AuthGate::with_policy(
            Arc::new(MockValidator { tokens: default_tokens() }),
            AuthMode::Private,
            false,
        )))
        .with_native_routes(NativeRoutes::with_store(Wave6MockStore::new())
            .with_task_execution(aborts.clone()))
        .with_native_push(Arc::clone(&hub));
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(serve(listener, host, stopped));

        let (_, response) = handshake(addr, "").await;
        assert!(response.starts_with("http/1.1 401"));
        let (_, response) = handshake(
            addr,
            "Origin: https://foreign.example\r\nCookie: tofu_session=tofu_admin_1\r\n",
        )
        .await;
        assert!(response.starts_with("http/1.1 403"));
        let (mut socket, response) = handshake(
            addr,
            &format!("Origin: http://{addr}\r\nCookie: tofu_session=tofu_admin_1\r\n"),
        )
        .await;
        assert!(response.starts_with("http/1.1 101"), "{response}");
        assert!(response.contains("sec-websocket-protocol: tofu.push.v1\r\n"));
        assert!(!response.contains("tofu.origin-proof"));
        send_frame(&mut socket, r#"{"action":"subscribe","channel":"timer"}"#).await;
        send_frame(&mut socket, r#"{"action":"abort","channel":"chat","taskId":"owned-task","userId":"2"}"#).await;
        send_frame(&mut socket, r#"{"action":"ping","t":17}"#).await;
        let (kind, pong) = read_frame(&mut socket).await;
        assert_eq!(kind, 0x81);
        assert_eq!(
            serde_json::from_slice::<Value>(&pong).unwrap(),
            json!({"channel":"system","type":"pong","t":17}),
        );
        assert_eq!(*aborts.0.lock().unwrap(), vec![(1, "owned-task".to_owned())]);
        let event: Arc<str> = Arc::from(r#"{"type":"timer_changed"}"#);
        assert_eq!(hub.deliver("timer", "*", "2", None, Arc::clone(&event)), 0);
        assert_eq!(hub.deliver("timer", "*", "1", None, Arc::clone(&event)), 1);
        assert_eq!(read_frame(&mut socket).await, (0x81, event.as_bytes().to_vec()));
        send_frame(&mut socket, r#"{"jsonrpc":"2.0","id":1,"method":"task.peek"}"#).await;
        let (_, rpc_response) = read_frame(&mut socket).await;
        let rpc_response: Value = serde_json::from_slice(&rpc_response).unwrap();
        assert_eq!(rpc_response["error"]["code"], -32601);
        assert_eq!(rpc_response["id"], 1);
        send_frame(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":"browse","method":"project.browse","params":{"path":"/","showHidden":true}}"#,
        )
        .await;
        let (_, rpc_response) = read_frame(&mut socket).await;
        let rpc_response: Value = serde_json::from_slice(&rpc_response).unwrap();
        let http_response = send_body(
            addr,
            "POST",
            "/api/v4/project/browse",
            &[
                ("Authorization", "Bearer tofu_admin_1"),
                ("Content-Type", "application/json"),
            ],
            br#"{"path":"/","showHidden":true}"#,
        )
        .await;
        assert_eq!(http_response.status, 200);
        let mut expected = http_response.json()["data"].clone();
        expected["ok"] = json!(true);
        assert_eq!(rpc_response["id"], "browse");
        assert_eq!(rpc_response["result"], expected);
        send_frame(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":"invalid","method":"project.browse","params":{"path":3}}"#,
        )
        .await;
        let (_, rpc_response) = read_frame(&mut socket).await;
        let rpc_response: Value = serde_json::from_slice(&rpc_response).unwrap();
        assert_eq!(rpc_response["error"]["code"], -32602);
        shutdown.send(()).unwrap();
        assert_eq!(read_frame(&mut socket).await, (0x88, 1001u16.to_be_bytes().to_vec()));
        serving.await.unwrap().unwrap();
    })
    .await
    .expect("native socket journey completed");
}

#[tokio::test]
async fn active_timer_cancellation_is_native_and_owner_scoped() {
    let store = Wave6MockStore::new();
    store.timers.lock().unwrap().extend([
        ((1, "owned".to_owned()), "active".to_owned()),
        ((2, "foreign".to_owned()), "active".to_owned()),
    ]);
    let srv = spawn_host(
        Arc::clone(&store),
        AuthMode::Private,
        default_tokens(),
        unique_scratch_dir("timer_cancel"),
    )
    .await;
    let admin = [("Authorization", "Bearer tofu_admin_1")];
    let user = [("Authorization", "Bearer tofu_user_1")];

    for (id, headers, expected) in [
        ("owned", &user, 403),
        ("foreign", &admin, 404),
        ("owned", &admin, 200),
        ("owned", &admin, 404),
    ] {
        let response = send_body(
            srv.addr,
            "POST",
            &format!("/api/v4/timer/{id}/cancel"),
            headers,
            b"",
        )
        .await;
        assert_eq!(response.status, expected, "cancel {id}: {:?}", response.json());
        if expected == 200 {
            assert_eq!(response.json()["data"], json!({}));
        }
    }
    let timers = store.timers.lock().unwrap();
    assert_eq!(timers[&(1, "owned".to_owned())], "cancelled");
    assert_eq!(timers[&(2, "foreign".to_owned())], "active");
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn desktop_status_offers_the_latest_downloadable_windows_installer() {
    let dir = unique_scratch_dir("desktop_download");
    let dist = dir.join("desktop_dist");
    std::fs::create_dir(&dist).unwrap();
    let asset = |filename, version, source, kind| {
        json!({"filename": filename, "os": "windows", "arch": "x86_64",
            "label": "Windows installer", "size": 9, "version": version,
            "source": source, "kind": kind})
    };
    let built = "Tofu-Setup-0.19.10-win64.exe";
    let mirrored = "Tofu-Setup-0.19.9-win64.exe";
    let missing = "Tofu-Setup-0.19.11-win64.exe";
    let node = "tofu-node-0.19.12.exe";
    let manifest = dist.join("manifest.json");
    std::fs::write(
        &manifest,
        json!({"artifacts": {
            built: asset(built, "0.19.10", "built", "full"),
            mirrored: asset(mirrored, "0.19.9", "mirrored", "full"),
            missing: asset(missing, "0.19.11", "mirrored", "full"),
            node: asset(node, "0.19.12", "built", "node")
        }})
        .to_string(),
    )
    .unwrap();
    for filename in [built, mirrored, node] {
        std::fs::write(dist.join(filename), b"installer").unwrap();
    }
    let srv = spawn_host(
        Wave6MockStore::new(),
        AuthMode::Private,
        default_tokens(),
        dir,
    )
    .await;
    let headers = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
    ];
    let status = send(srv.addr, "GET", "/api/v4/desktop/status", &headers).await;
    assert_eq!(status.status, 200);
    let body = status.json();
    let downloads = body["data"]["downloads"].as_array().unwrap();
    assert_eq!(downloads.len(), 1, "{body}");
    let path = format!("/api/v4/desktop/download/{built}");
    assert_eq!(downloads[0]["filename"], built);
    assert!(downloads[0]["url"].as_str().unwrap().ends_with(&path));
    assert_eq!(downloads[0]["source"], "built");
    assert_eq!(downloads[0]["hosted"], "server");
    let download = send(srv.addr, "GET", &path, &headers).await;
    assert_eq!(download.status, 200);
    assert_eq!(download.body, b"installer");

    std::fs::remove_file(manifest).unwrap();
    let fallback = send(srv.addr, "GET", "/api/v4/desktop/status", &headers).await;
    assert_eq!(fallback.status, 200);
    let body = fallback.json();
    assert_eq!(body["data"]["downloads"], json!([]));
    assert!(body["data"]["download_url"]
        .as_str()
        .unwrap()
        .ends_with("/releases/latest"));
}

#[tokio::test]
async fn wave6_batch_a_automations_config_browser_devices_adapter_scheduler() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("batch_a");
    // Seed a dummy record to exercise record.get/list
    store.seed_record("test.ns", "k1", json!({"ok": true}), 1);
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // automations skill-source PUT (exact management contract)
    let auto_put = send_body(
        srv.addr,
        "PUT",
        "/api/v4/automations/skill-source",
        &h_admin,
        br#"{"expectedRevision":0,"requestId":"req-skill-src-1","environment":"prod","active":true,"credential":"tok-skill-123"}"#,
    )
    .await;
    assert_eq!(auto_put.status, 200);

    // config_surface: feishu/status, database/migration, database/migration/cancel
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/feishu/status", &h_admin)
            .await
            .status,
        200
    );
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/database/migration", &h_admin)
            .await
            .status,
        200
    );
    let mig_cancel = send_body(
        srv.addr,
        "POST",
        "/api/v4/database/migration/cancel",
        &h_admin,
        b"{}",
    )
    .await;
    assert!(matches!(mig_cancel.status, 200 | 409));

    // browser: adapters, status, test (test returns 200 if Chrome present or 503 if unavailable)
    for ep in ["/api/v4/browser/adapters", "/api/v4/browser/status"] {
        let r = send(srv.addr, "GET", ep, &h_admin).await;
        assert_eq!(r.status, 200, "GET {ep}");
    }
    let br_test = send(srv.addr, "GET", "/api/v4/browser/test", &h_admin).await;
    assert!(
        matches!(br_test.status, 200 | 503),
        "GET /api/v4/browser/test -> {}",
        br_test.status
    );

    // devices & desktop nodes
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/desktop/status", &h_admin)
            .await
            .status,
        200
    );
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/desktop/streams/cmd-none",
            &h_admin
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "PATCH",
            "/api/v4/desktop/nodes/n1",
            &h_admin,
            br#"{"name":"Desk"}"#
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send(srv.addr, "DELETE", "/api/v4/desktop/nodes/n1", &h_admin)
            .await
            .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/desktop/nodes/n1/confirm",
            &h_admin,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/desktop/nodes/n1/reject",
            &h_admin,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "PUT",
            "/api/v4/devices/defaults",
            &h_admin,
            br#"{"computer":null}"#,
        )
        .await
        .status,
        200
    );
    assert_eq!(
        send_body(
            srv.addr,
            "PUT",
            "/api/v4/devices/n1/ceiling",
            &h_admin,
            br#"{"expected_revision":0,"tiers":{"read":true}}"#,
        )
        .await
        .status,
        404
    );

    // adapter 7/7 (400 missing params, 400 unknown agent_id)
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/adapter/oauth/status", &h_admin)
            .await
            .status,
        400
    );
    let r = send(
        srv.addr,
        "GET",
        "/api/v4/adapter/oauth/status?agent_id=missing&state=abc123456789",
        &h_admin,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["detail"], "unknown agent_id");
    let r = send_body(
        srv.addr,
        "POST",
        "/api/v4/adapter/stop",
        &h_admin,
        br#"{"agent_id":"missing"}"#,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["detail"], "unknown agent_id");
    let r = send_body(
        srv.addr,
        "POST",
        "/api/v4/adapter/ensure",
        &h_admin,
        br#"{"agent_id":"missing"}"#,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["detail"], "unknown agent_id");
    let r = send_body(
        srv.addr,
        "POST",
        "/api/v4/adapter/oauth/start",
        &h_admin,
        br#"{"agent_id":"missing","provider":"codex"}"#,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["detail"], "unknown agent_id");
    let r = send_body(
        srv.addr,
        "POST",
        "/api/v4/adapter/oauth/callback",
        &h_admin,
        br#"{"agent_id":"missing","provider":"codex","state":"abc123","code":"xyz"}"#,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["detail"], "unknown agent_id");
    let r = send_body(
        srv.addr,
        "DELETE",
        "/api/v4/adapter/accounts",
        &h_admin,
        br#"{"agent_id":"missing","name":"acct1"}"#,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["detail"], "unknown agent_id");

    // scheduler 14/14
    let r = send(
        srv.addr,
        "GET",
        "/api/v4/scheduler/tasks/t1/history",
        &h_admin,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["history"], json!([]));
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/scheduler/tasks/t1/trigger",
            &h_admin,
            b"{}"
        )
        .await
        .status,
        404
    );
    for act in ["cancel", "check", "trigger"] {
        let r = send_body(
            srv.addr,
            "POST",
            &format!("/api/v4/timer/tm-missing/{act}"),
            &h_admin,
            b"{}",
        )
        .await;
        assert_eq!(r.status, 404, "POST timer {act}");
    }

    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wave6_batch_b_uploads_channels_and_paper_synctex() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("batch_b");
    // Seed a dummy record to exercise record.get/list
    store.seed_record("test.ns", "k1", json!({"ok": true}), 1);
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // uploads: pdf vlm tasks (missing filename -> 400; with filename -> 200)
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/pdf/vlm-tasks", &h_admin)
            .await
            .status,
        400
    );
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/pdf/vlm-tasks?filename=paper.pdf",
            &h_admin
        )
        .await
        .status,
        200
    );
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/pdf/vlm-parse/t-missing", &h_admin)
            .await
            .status,
        404
    );
    assert_eq!(
        send(
            srv.addr,
            "DELETE",
            "/api/v4/pdf/vlm-parse/t-missing",
            &h_admin
        )
        .await
        .status,
        404
    );

    // channels: PUT wecom/qq/wechat/github + outbox approve
    for ch in ["wecom", "qq", "wechat", "github"] {
        let r = send_body(
            srv.addr,
            "PUT",
            &format!("/api/v4/channels/{ch}"),
            &h_admin,
            br#"{"enabled":false}"#,
        )
        .await;
        assert_eq!(r.status, 200, "PUT /api/v4/channels/{ch}");
    }
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/channels/outbox/item-missing/approve",
            &h_admin,
            b"{}",
        )
        .await
        .status,
        404
    );

    // paper: translate/pdf/status, video/lookup, poll/abort/lookup routes
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/paper/translate/pdf/status",
            &h_admin
        )
        .await
        .status,
        200
    );
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/paper/video/lookup?paper_hash=abc123",
            &h_admin,
        )
        .await
        .status,
        200
    );
    for ep in [
        "/api/v4/paper/translate/poll?task_id=t1",
        "/api/v4/paper/report/poll?task_id=t1",
        "/api/v4/paper/podcast/poll?task_id=t1",
        "/api/v4/paper/qa/poll?task_id=t1",
        "/api/v4/paper/recommend/poll?task_id=t1",
        "/api/v4/paper/deepen/poll/t1",
    ] {
        assert_eq!(
            send(srv.addr, "GET", ep, &h_admin).await.status,
            404,
            "GET {ep}"
        );
    }
    for ep in [
        "/api/v4/paper/translate/abort/t1",
        "/api/v4/paper/report/abort/t1",
        "/api/v4/paper/podcast/abort/t1",
        "/api/v4/paper/qa/abort/t1",
        "/api/v4/paper/deepen/abort/t1",
    ] {
        assert_eq!(
            send_body(srv.addr, "POST", ep, &h_admin, b"{}")
                .await
                .status,
            404,
            "POST {ep}"
        );
    }
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/paper/recommend/abort",
            &h_admin,
            br#"{"task_id":"t1"}"#,
        )
        .await
        .status,
        404
    );
    for (ep, body_bytes) in [
        (
            "/api/v4/paper/translate/lookup",
            br#"{"paper_hash":"0123456789abcdef","lang":"zh"}"#.as_slice(),
        ),
        (
            "/api/v4/paper/report/lookup",
            br#"{"paper_hash":"0123456789abcdef"}"#.as_slice(),
        ),
        (
            "/api/v4/paper/podcast/lookup",
            br#"{"paper_hash":"0123456789abcdef"}"#.as_slice(),
        ),
    ] {
        let r = send_body(srv.addr, "POST", ep, &h_admin, body_bytes).await;
        assert_eq!(r.status, 200, "POST {ep}");
    }

    // paper builds location / inverse / layout (missing artifact -> 404 cleanly)
    for ep in [
        "/api/v4/paper/builds/doc1/b1/location",
        "/api/v4/paper/builds/doc1/b1/location/inverse",
        "/api/v4/paper/builds/doc1/b1/layout",
    ] {
        let r = send_body(
            srv.addr,
            "POST",
            ep,
            &h_admin,
            br#"{"file":"main.tex","line":1,"page":1,"x":10,"y":10}"#,
        )
        .await;
        assert!(matches!(r.status, 400 | 404), "POST {ep} -> {}", r.status);
    }

    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wave6_batch_c_daily_report_mcp_research_oauth_router_site_packs_logs_projects() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("batch_c");
    // Prepare a real canonical project file for shared-files/register
    let proj_dir = std::fs::canonicalize(&dir).unwrap();
    let shared_file = proj_dir.join("notes.txt");
    std::fs::write(&shared_file, "hello shared world\n").unwrap();

    // Seed a plain human conversation & turn for shared-files/register authorization
    store.seed_conversation(
        1,
        "conv-auth-1",
        json!({
            "id": "conv-auth-1",
            "title": "Auth",
            "settings": {"projectPath": proj_dir.to_string_lossy()},
            "messages": [{"role": "user", "content": "share notes.txt"}]
        }),
    );
    store.seed_turn(
        1,
        "conv-auth-1",
        "turn-auth-1",
        json!({
            "conversationId": "conv-auth-1",
            "turnId": "turn-auth-1",
            "actor": "user",
            "kind": "input",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {"content": "share notes.txt"}
        }),
    );

    // Seed a dummy record to exercise record.get/list
    store.seed_record("test.ns", "k1", json!({"ok": true}), 1);
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // daily_report: future calendar month + empty backfill
    let cal = send(
        srv.addr,
        "GET",
        "/api/v4/daily-report/calendar/2099/12",
        &h_admin,
    )
    .await;
    assert_eq!(cal.status, 200);
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0, "after cal");
    let bf = send_body(
        srv.addr,
        "POST",
        "/api/v4/daily-report/backfill/2099-12-01",
        &h_admin,
        b"{}",
    )
    .await;
    assert!(matches!(bf.status, 200 | 400));
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0, "after bf");

    // mcp: install status (400 missing id, 404 unknown id), updates (0 servers), uninstall
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/mcp/catalog/install/status",
            &h_admin
        )
        .await
        .status,
        400
    );
    let inst = send(
        srv.addr,
        "GET",
        "/api/v4/mcp/catalog/install/status?id=srv-miss",
        &h_admin,
    )
    .await;
    assert_eq!(inst.status, 404);
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/mcp/updates", &h_admin)
            .await
            .status,
        200
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/mcp/catalog/uninstall",
            &h_admin,
            br#"{"id":"missing-srv","purge":true}"#,
        )
        .await
        .status,
        200
    );
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0, "after mcp");

    // research/capabilities (0 enabled MCP servers)
    let cap = send(srv.addr, "GET", "/api/v4/research/capabilities", &h_admin).await;
    assert_eq!(cap.status, 200);
    assert_eq!(
        srv.upstream_hits.load(Ordering::SeqCst),
        0,
        "after research"
    );

    // oauth: antigravity (unless agy binary exists on PATH), flows/{id} (404), usage/quotas (200)
    let flow = send(
        srv.addr,
        "GET",
        "/api/v4/oauth/accounts/flows/0123456789abcdef0123456789abcdef",
        &h_admin,
    )
    .await;
    assert_eq!(flow.status, 404);
    assert_eq!(
        send(srv.addr, "GET", "/api/v4/oauth/usage/quotas", &h_admin)
            .await
            .status,
        200
    );
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0, "after oauth");

    // router: owner-delegation (revoke false works natively with Idempotency-Key)
    let deleg = send_body(
        srv.addr,
        "POST",
        "/api/v4/router/owner-delegation",
        &[
            ("Authorization", "Bearer tofu_admin_1"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "idem-deleg-w6-1"),
        ],
        br#"{"granted":false}"#,
    )
    .await;
    assert_eq!(deleg.status, 200);
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0, "after router");

    // site-packs POST validation
    let sp_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/site-packs",
        &h_admin,
        br#"{"manifest":{}}"#,
    )
    .await;
    assert_eq!(sp_bad.status, 400);

    // project/status must read the conversation metadata-only; the mock
    // rejects the retired include_messages key at the storage boundary.
    let project_status = send(
        srv.addr,
        "GET",
        "/api/v4/project/status?conv_id=conv-auth-1",
        &h_admin,
    )
    .await;
    assert_eq!(project_status.status, 200);

    // A resume/regenerate carries the conversation's autoTranslate preference.
    // That presentation setting is not an execution owner and must not turn
    // the attempt into the 501 unsupported-operation refusal.
    let attempt = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-missing/turns/turn-missing/attempts",
        &h_admin,
        br#"{"commandId":"cmd-auto-translate","operation":"regenerate","expectedProjectionRevision":1,"config":{"autoTranslate":true}}"#,
    )
    .await;
    assert_ne!(attempt.status, 501, "autoTranslate must not refuse an attempt");

    // logs/client empty entries returns 200 natively
    let log_empty = send_body(
        srv.addr,
        "POST",
        "/api/v4/logs/client",
        &h_admin,
        br#"{"entries":[]}"#,
    )
    .await;
    assert_eq!(log_empty.status, 200);
    assert_eq!(log_empty.json()["data"]["relayed"], 0);

    // projects: responsibilities pause/cancel/reconcile & shared-files register/read/refresh
    for act in ["pause", "cancel", "reconcile"] {
        let r = send_body(
            srv.addr,
            "POST",
            &format!("/api/v4/project/coordination/responsibilities/{act}"),
            &h_admin,
            &serde_json::to_vec(&json!({
                "projectPath": proj_dir.to_string_lossy(),
                "responsibilityId": "resp-missing",
            }))
            .unwrap(),
        )
        .await;
        assert!(
            matches!(r.status, 200 | 400 | 404),
            "responsibilities/{act} -> {}",
            r.status
        );
    }
    let sf_reg = send_body(
        srv.addr,
        "POST",
        "/api/v4/project/coordination/shared-files/register",
        &h_admin,
        &serde_json::to_vec(&json!({
            "projectPath": proj_dir.to_string_lossy(),
            "path": "notes.txt",
            "purpose": "Notes",
            "authorizationSource": {
                "kind": "human_turn",
                "conversationId": "conv-auth-1",
                "turnId": "turn-auth-1",
            }
        }))
        .unwrap(),
    )
    .await;
    assert!(
        matches!(sf_reg.status, 200 | 400),
        "shared-files/register -> {}",
        sf_reg.status
    );

    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);

    // A non-empty relay burst is written natively; it must never proxy to the
    // retired Python host.
    let log_relay = send_body(
        srv.addr,
        "POST",
        "/api/v4/logs/client",
        &h_admin,
        br#"{"session":"wave6-native","entries":[{"t":1,"lv":"warn","msg":"durable browser relay fixture"}]}"#,
    )
    .await;
    assert_eq!(log_relay.status, 200);
    assert_eq!(log_relay.json()["data"], json!({"relayed":1,"dropped":0}));
    let log = std::fs::read_to_string(srv.data_dir.join("logs/frontend.log")).unwrap();
    assert!(log.contains("[WARNING] frontend [tofu-front-host]"), "{log}");
    assert!(log.contains("[client:wave6-native] durable browser relay fixture"), "{log}");
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wave6_batch_d_swarm_agents_tasks_conversations_orch_motion_and_fallthrough() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("batch_d");

    // Seed terminal durable task for GET /api/v4/tasks/{id}/stream
    store.seed_task_result(
        1,
        "task-done-1",
        json!({
            "status": "done",
            "conv_id": "conv-1",
            "content": "all done",
            "thinking": "",
            "created_at": 1_700_000_000_000i64,
            "completed_at": 1_700_000_005_000i64,
            "metadata": {"finishReason": "stop"},
        }),
        vec![json!({"type": "text", "text": "all done"})],
    );
    // Seed empty conversation + coordinator conversation + ordinary non-empty conversation
    store.seed_conversation(
        1,
        "conv-empty",
        json!({"id": "conv-empty", "title": "Empty", "msgCount": 0, "settings": {}, "messages": []}),
    );
    store.seed_conversation(
        1,
        "coordinator-proj1",
        json!({"id": "coordinator-proj1", "title": "Coord", "msgCount": 2, "settings": {}, "messages": [{"role":"user","content":"hi"}]}),
    );
    store.seed_conversation(
        1,
        "conv-ordinary",
        json!({"id": "conv-ordinary", "title": "Ord", "msgCount": 2, "settings": {}, "messages": [{"role":"user","content":"hi"},{"role":"assistant","content":"ok"}]}),
    );
    // Seed completed assistant turn (not applicable for usage-recovery)
    store.seed_turn(
        1,
        "conv-ordinary",
        "turn-ok-1",
        json!({
            "conversationId": "conv-ordinary",
            "turnId": "turn-ok-1",
            "actor": "assistant",
            "status": "completed",
            "currentAttemptId": "att-1",
            "projectionRevision": 4,
            "projection": {"usageComplete": true, "content": "ok"}
        }),
    );
    store.seed_attempt(
        1,
        "att-1",
        json!({
            "attemptId": "att-1",
            "conversationId": "conv-ordinary",
            "turnId": "turn-ok-1",
            "status": "completed",
            "config": {"model": "gpt-4o"}
        }),
    );
    // Seed terminal orchestration run (for abort 409 & resume 409)
    store.seed_orch_run(
        1,
        "run-done-1",
        json!({
            "id": "run-done-1",
            "status": "done",
            "terminal": true,
            "created_by": "studio",
            "definition": {"nodes": [], "edges": []},
        }),
    );

    // Seed a finished motion video job dir for fallthrough test
    let motion_done = dir.join("motion_video").join("jobs").join("mv-done-1");
    std::fs::create_dir_all(&motion_done).unwrap();
    std::fs::write(
        motion_done.join("job.json"),
        serde_json::to_string(&json!({"user_id": 1, "state": "done"})).unwrap(),
    )
    .unwrap();
    let motion_run = dir.join("motion_video").join("jobs").join("mv-run-1");
    std::fs::create_dir_all(&motion_run).unwrap();
    std::fs::write(
        motion_run.join("job.json"),
        serde_json::to_string(&json!({"user_id": 1, "state": "running"})).unwrap(),
    )
    .unwrap();

    // Seed a dummy record to exercise record.get/list
    store.seed_record("test.ns", "k1", json!({"ok": true}), 1);
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user2 = [
        ("Authorization", "Bearer tofu_user_2"),
        ("Content-Type", "application/json"),
    ];

    // 1. Swarm + Agents
    let sw_ab = send_body(srv.addr, "POST", "/api/v4/swarm/abort/t1", &h_user, b"{}").await;
    assert_eq!(sw_ab.status, 404);
    assert_eq!(sw_ab.json()["detail"], "Swarm not found");

    let sw_stop = send_body(
        srv.addr,
        "POST",
        "/api/v4/swarm/runs/r1/agents/a1/stop",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(sw_stop.status, 404);
    assert_eq!(sw_stop.json()["code"], "swarm_agent_not_found");

    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/agents/paper/report/poll?task_id=t1",
            &h_user
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/agents/paper/translate/poll?task_id=t1",
            &h_user
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/agents/swarm/abort/t1",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );

    // 2. Tasks: list, stream (terminal SSE + owner isolation!), abort, tool_result, DELETE (admin only!)
    let tl = send(srv.addr, "GET", "/api/v4/tasks", &h_user).await;
    assert_eq!(tl.status, 200);
    assert_eq!(tl.json()["data"], json!({"tasks": [], "total": 0}));

    let ts = send(srv.addr, "GET", "/api/v4/tasks/task-done-1/stream", &h_user).await;
    assert_eq!(ts.status, 200);
    assert!(ts.headers["content-type"].starts_with("text/event-stream"));
    let sse_txt = ts.text();
    assert!(sse_txt.contains("id: 1\n"));
    assert!(sse_txt.contains("\"type\":\"done\""));
    // Owner 2 cannot read Owner 1's durable task stream!
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/tasks/task-done-1/stream",
            &h_user2
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/tasks/task-done-1/abort",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/tasks/t-miss/tool_result",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send(srv.addr, "DELETE", "/api/v4/tasks/t-miss", &h_user)
            .await
            .status,
        403
    );
    assert_eq!(
        send(srv.addr, "DELETE", "/api/v4/tasks/t-miss", &h_admin)
            .await
            .status,
        404
    );

    // 3. Conversations & Chat: usage-recovery GET/POST, compact, stdin/human/abort/interrupt/bg/kick
    let ur_get = send(
        srv.addr,
        "GET",
        "/api/v4/conversations/conv-ordinary/turns/turn-ok-1/usage-recovery",
        &h_user,
    )
    .await;
    assert_eq!(ur_get.status, 200);
    assert_eq!(
        ur_get.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
    assert_eq!(ur_get.json()["state"], "blocked");
    assert_eq!(ur_get.json()["reason"], "not_applicable");

    let ur_post_conflict = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-ordinary/turns/turn-ok-1/usage-recovery",
        &h_user,
        br#"{"commandId":"c1","expectedProjectionRevision":1,"confirmed":true,"budget":{"maxTokens":100000,"maxToolCalls":100,"durationSeconds":900}}"#,
    )
    .await;
    assert_eq!(ur_post_conflict.status, 409);
    assert_eq!(
        ur_post_conflict.json()["error"]["kind"],
        "projection_conflict"
    );

    let ur_post_blocked = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-ordinary/turns/turn-ok-1/usage-recovery",
        &h_user,
        br#"{"commandId":"c2","expectedProjectionRevision":4,"confirmed":true,"budget":{"maxTokens":100000,"maxToolCalls":100,"durationSeconds":900}}"#,
    )
    .await;
    assert_eq!(ur_post_blocked.status, 409);
    assert_eq!(
        ur_post_blocked.json()["error"]["kind"],
        "usage_recovery_blocked"
    );

    // Compact: 404 missing, 422 empty, 200 scheduled coordinator (idempotent)
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/conversations/conv-miss/compact",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );
    let cmp_empty = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-empty/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(cmp_empty.status, 422);
    assert_eq!(cmp_empty.json()["code"], "nothing_to_compact");

    let cmp_coord1 = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/coordinator-proj1/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(cmp_coord1.status, 200);
    assert_eq!(cmp_coord1.json()["data"]["scheduled"], true);
    assert_eq!(cmp_coord1.json()["data"]["alreadyScheduled"], false);
    assert_eq!(cmp_coord1.json()["data"]["protection"], "coordinator");
    let req_id_1 = cmp_coord1.json()["data"]["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    let cmp_coord2 = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/coordinator-proj1/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(cmp_coord2.status, 200);
    assert_eq!(cmp_coord2.json()["data"]["alreadyScheduled"], true);
    assert_eq!(cmp_coord2.json()["data"]["requestId"], req_id_1);

    // Chat human I/O & control & autopilot kick
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/chat/stdin-response",
            &h_user,
            br#"{"stdinId":"s1","input":"ok"}"#
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/chat/human-response",
            &h_user,
            br#"{"guidanceId":"g1","response":"yes"}"#
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/chat/abort/task-done-1",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/chat/interrupt-command/t1",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/chat/background-command/t1",
            &h_user,
            br#"{"roundNum":1,"toolCallId":"tc-1"}"#,
        )
        .await
        .status,
        404
    );
    let kick_empty = send_body(
        srv.addr,
        "POST",
        "/api/v4/chat/autopilot/kick",
        &h_user,
        br#"{"convId":"conv-empty"}"#,
    )
    .await;
    assert_eq!(kick_empty.status, 409);
    assert_eq!(kick_empty.json()["detail"], "conversation_empty");

    // 4. Orchestrations: run/poll, run/abort, tasks/{id}/{abort,resume}, human-approve, human-input
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/orchestrations/run/poll/t1",
            &h_user
        )
        .await
        .status,
        404
    );
    let o_ra = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/run/abort/t1",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(o_ra.status, 404);
    assert_eq!(o_ra.json()["mutation"]["action"], "abort_run");

    let o_ta = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/tasks/run-done-1/abort",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(o_ta.status, 409);
    assert_eq!(o_ta.json()["mutation"]["reason"], "terminal");

    let o_tr = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/tasks/run-done-1/resume",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(o_tr.status, 409);

    let o_ha = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/run/human-approve",
        &h_user,
        br#"{"requestId":"req-1","approved":true}"#,
    )
    .await;
    assert_eq!(o_ha.status, 404);
    assert_eq!(o_ha.json()["mutation"]["action"], "approve_gate");

    let o_hi = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/run/human-input",
        &h_user,
        br#"{"requestId":"req-1","response":"continue"}"#,
    )
    .await;
    assert_eq!(o_hi.status, 404);
    assert_eq!(o_hi.json()["mutation"]["action"], "input_gate");

    // 5. Motion: poll, abort, scene regen/edit/revert, subtitle-style
    assert_eq!(
        send(
            srv.addr,
            "GET",
            "/api/v4/motion/videos/poll/mv-miss",
            &h_user
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/motion/videos/abort/mv-miss",
            &h_user,
            b"{}"
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/motion/videos/mv-run-1/scenes/scene-001/regen",
            &h_user,
            b"{}",
        )
        .await
        .status,
        400
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/motion/videos/mv-miss/scenes/scene-001/edit",
            &h_user,
            br#"{"instruction":"brighter","op":"rewrite"}"#,
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/motion/videos/mv-miss/scenes/scene-001/revert",
            &h_user,
            br#"{"version":1}"#,
        )
        .await
        .status,
        404
    );
    assert_eq!(
        send_body(
            srv.addr,
            "POST",
            "/api/v4/motion/videos/mv-done-1/subtitle-style",
            &h_user,
            br#"{"style":{"bad_key":1}}"#,
        )
        .await
        .status,
        400
    );

    // Every single native path above must have zero upstream hits!
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);

    // 6. A non-empty ordinary compaction needs the resident summarizer and
    // reports a typed conflict instead of proxying to a retired host.
    let cmp_ord = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-ordinary/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(cmp_ord.status, 409);
    assert_eq!(
        cmp_ord.json()["code"],
        "compaction_requires_execution_host"
    );
    assert_eq!(cmp_ord.headers.get("x-proxied-by"), None);

    // A regen launch belongs to the native motion runtime; the front host
    // reports worker unavailability without proxying to a retired Python host.
    let mv_regen_done = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-done-1/scenes/scene-001/regen",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(mv_regen_done.status, 503);
    assert_eq!(mv_regen_done.json()["code"], "motion_worker_unavailable");
    assert_eq!(mv_regen_done.headers.get("x-proxied-by"), None);
    assert_eq!(srv.upstream_hits.load(Ordering::SeqCst), 0);
}

#[test]
fn wave6_sha256_helper_sanity() {
    assert_eq!(sha256_hex(b"").len(), 64);
}
