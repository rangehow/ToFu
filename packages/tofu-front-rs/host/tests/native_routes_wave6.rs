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

#[path = "support/strict_storage.rs"]
mod strict_storage;

use tofu_bytes_util::sha256_hex;

type PaperArtifactMap = HashMap<(i64, String, String), (Value, Vec<String>)>;

#[derive(Default)]
struct Wave6MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    attempts: Mutex<HashMap<(i64, String), Value>>,
    active_workers: Mutex<Vec<Value>>,
    paper_artifacts: Mutex<PaperArtifactMap>,
    paper_documents: Mutex<HashMap<(i64, String), Value>>,
    paper_builds: Mutex<HashMap<(i64, String, String), Value>>,
    model_routing: Mutex<HashMap<i64, Value>>,
    model_routing_secrets: Mutex<HashMap<(i64, String, String), Value>>,
    scheduler_tasks: Mutex<HashMap<(i64, String), Value>>,
    task_results: Mutex<HashMap<(i64, String), Value>>,
    events: Mutex<HashMap<String, Vec<Value>>>,
    orch_runs: Mutex<HashMap<(i64, String), Value>>,
    timers: Mutex<HashMap<(i64, String), String>>,
    tenant_users: Mutex<HashMap<i64, Value>>,
    next_user_id: AtomicUsize,
    unexpected_ops: Mutex<Vec<String>>,
}

impl Drop for Wave6MockStore {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let unexpected = self.unexpected_ops.lock().unwrap().clone();
        assert!(
            unexpected.is_empty(),
            "Wave6MockStore observed unexpected storage operations: {unexpected:?}"
        );
    }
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
        strict_storage::assert_query_operation(operation);
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "timer.get" => {
                let key = (owner, payload["timer_id"].as_str().unwrap().to_owned());
                Ok(self
                    .timers
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map_or(Value::Null, |status| json!({"status": status})))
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
                if payload.contains_key("include_messages") {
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
            "attempt.get" | "turn.attempt.get" => {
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
            "model_routing.secret.get" => {
                let tenant_id = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let reference = payload
                    .get("secret_reference")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .model_routing_secrets
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant_id, reference))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "model_routing.secret.list" => {
                let tenant_id = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let rows: Vec<Value> = self
                    .model_routing_secrets
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((o, t, _), _)| *o == owner && t == tenant_id)
                    .map(|((_, _, reference), row)| {
                        json!({
                            "secret_reference": reference,
                            "key_hint": row.get("key_hint").cloned().unwrap_or_else(|| json!("")),
                            "created_at": row.get("created_at").cloned().unwrap_or_else(|| json!(1_700_000_000.0)),
                            "updated_at": row.get("updated_at").cloned().unwrap_or_else(|| json!(1_700_000_000.0)),
                        })
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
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
            "paper.document.get" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .paper_documents
                    .lock()
                    .unwrap()
                    .get(&(owner, doc_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "paper.build.get" => {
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
                Ok(self
                    .paper_builds
                    .lock()
                    .unwrap()
                    .get(&(owner, doc_id, build_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "paper.report.get" | "paper.podcast.get" | "paper.report.reopen" => Ok(Value::Null),
            "scheduler.task.get" => {
                let task_id = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .scheduler_tasks
                    .lock()
                    .unwrap()
                    .get(&(owner, task_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "scheduler.task.list" => {
                let rows: Vec<Value> = self
                    .scheduler_tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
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
            other => {
                self.unexpected_ops
                    .lock()
                    .unwrap()
                    .push(format!("query:{other}"));
                panic!("unexpected Wave6MockStore query operation: {other} payload={payload:?}")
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
                self.orch_runs.lock().unwrap().insert(
                    (owner, run_id.clone()),
                    json!({
                        "id": run_id, "status": "done", "final": completed["final"],
                        "definition": completed["definition"],
                    }),
                );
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
                let tenant_str = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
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
                let expected = payload
                    .get("expected_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let key = format!(
                    "{owner_id}:{}:mtskills",
                    &sha256_hex(tenant_str.as_bytes())[..32]
                );
                let mut records = self.records.lock().unwrap();
                let current_ver = records
                    .get(&("automation.skillSources.v1".to_owned(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if current_ver != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let next_ver = current_ver + 1;
                let entity = json!({
                    "contract": "tofu.automation-skill-source/v1",
                    "id": "mtskills",
                    "ownerId": owner_id,
                    "tenantId": if tenant_str.is_empty() { Value::Null } else { json!(tenant_str) },
                    "environment": env,
                    "active": active,
                    "credentialRef": cred_ref,
                    "credentialSeal": cred_seal,
                    "createdAt": now_ms,
                    "updatedAt": now_ms,
                    "command": {
                        "id": req_id,
                        "digest": "0".repeat(64),
                        "actorSubjectId": format!("usr_{owner_id}"),
                    }
                });
                records.insert(
                    ("automation.skillSources.v1".to_owned(), key.clone()),
                    (entity.clone(), next_ver),
                );
                Ok(json!({
                    "key": key,
                    "value": entity,
                    "version": next_ver,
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
            "tenant.user.record_login" => {
                let uid_str = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
                let last_login = payload
                    .get("last_login_at")
                    .cloned()
                    .unwrap_or_else(|| json!(1_700_000_000));
                let mut guard = self.tenant_users.lock().unwrap();
                let mut updated = false;
                for row in guard.values_mut() {
                    if row.get("user_id").and_then(Value::as_str) == Some(uid_str)
                        || row.get("id").and_then(Value::as_str) == Some(uid_str)
                    {
                        if let Some(obj) = row.as_object_mut() {
                            obj.insert("last_login_at".to_owned(), last_login.clone());
                            updated = true;
                        }
                    }
                }
                Ok(json!({ "updated": updated }))
            }
            "model_routing.secret.put" => {
                let tenant_id = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let reference = payload
                    .get("secret_reference")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let key_hint = payload
                    .get("key_hint")
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                let updated_at = payload
                    .get("updated_at")
                    .cloned()
                    .unwrap_or_else(|| json!(1_700_000_000.0));
                let mut row = payload.clone();
                row.entry("created_at".to_owned())
                    .or_insert_with(|| updated_at.clone());
                self.model_routing_secrets
                    .lock()
                    .unwrap()
                    .insert((owner, tenant_id, reference.clone()), Value::Object(row));
                Ok(json!({
                    "secret_reference": reference,
                    "key_hint": key_hint,
                    "updated_at": updated_at,
                }))
            }
            "model_routing.secret.delete" => {
                let tenant_id = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let reference = payload
                    .get("secret_reference")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let deleted = self
                    .model_routing_secrets
                    .lock()
                    .unwrap()
                    .remove(&(owner, tenant_id, reference.clone()))
                    .is_some();
                Ok(json!({
                    "deleted": deleted,
                    "secret_reference": reference,
                }))
            }
            "paper.artifact.lease" => {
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
                let op = payload
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("retain");
                let found = self
                    .paper_builds
                    .lock()
                    .unwrap()
                    .get(&(owner, doc_id, build_id))
                    .cloned();
                match found {
                    Some(receipt) => Ok(json!({
                        "retained": op == "retain",
                        "receipt": receipt,
                    })),
                    None => Ok(Value::Null),
                }
            }
            "device_policy.commit" => Ok(json!({"version": 1})),
            other => {
                self.unexpected_ops
                    .lock()
                    .unwrap()
                    .push(format!("command:{other}"));
                panic!("unexpected Wave6MockStore command operation: {other} payload={payload:?}")
            }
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
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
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
    m.insert(
        "tofu_admin_2".to_owned(),
        auth_ctx(
            2,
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
    m.insert("tofu_chat_only".to_owned(), auth_ctx(1, &["chat"]));
    m
}

fn assert_rfc7807_problem(resp: &HttpResp, expected_status: u16, expected_code: &str) -> Value {
    assert_eq!(resp.status, expected_status, "body={}", resp.text());
    assert_eq!(
        resp.headers.get("content-type").map(String::as_str),
        Some("application/problem+json"),
        "expected RFC 7807 content-type, body={}",
        resp.text()
    );
    let body = resp.json();
    assert_eq!(body["status"], expected_status, "body={body}");
    assert_eq!(body["code"], expected_code, "body={body}");
    assert!(
        body["detail"].as_str().is_some_and(|s| !s.is_empty()),
        "expected non-empty problem detail, body={body}"
    );
    assert!(
        body["requestId"].as_str().is_some_and(|s| !s.is_empty()),
        "expected non-empty problem requestId, body={body}"
    );
    body
}

#[tokio::test]
async fn orchestration_run_retains_owned_ephemeral_cursor_replay() {
    let store = Wave6MockStore::new();
    let host = spawn_host(
        Arc::clone(&store),
        AuthMode::Private,
        default_tokens(),
        unique_scratch_dir("orchestration-ephemeral"),
    )
    .await;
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
    let response = send_body(
        host.addr,
        "POST",
        path,
        &owner,
        input.to_string().as_bytes(),
    )
    .await;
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
    let tail = send(host.addr, "GET", &format!("{poll}?cursor=2"), &owner)
        .await
        .json();
    assert_eq!(tail["data"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(tail["data"]["events"][0]["seq"], 2);
    let future = send(host.addr, "GET", &format!("{poll}?cursor=9"), &owner)
        .await
        .json();
    assert_eq!(
        future["data"]["cursor"],
        json!({"requested":9,"next":3,"reset":true})
    );
    let abort = format!("{path}/abort/{id}");
    assert_eq!(
        send_body(host.addr, "POST", &abort, &owner, b"{}")
            .await
            .status,
        409
    );
    let other = [("Authorization", "Bearer tofu_user_2")];
    assert_eq!(send(host.addr, "GET", &poll, &other).await.status, 404);
    assert_eq!(
        send_body(host.addr, "POST", &abort, &other, b"{}")
            .await
            .status,
        404
    );
    assert!(store.orch_runs.lock().unwrap().is_empty());
    let effectful = json!({"definition": tofu_orchestration::specs::build_autopilot_definition(
        "Autopilot", 2, "worker", "standard", "standard",
    )});
    let response = send_body(
        host.addr,
        "POST",
        path,
        &owner,
        effectful.to_string().as_bytes(),
    )
    .await;
    assert_eq!(response.status, 501);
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
    let response = send_body(
        host.addr,
        "POST",
        path,
        &headers,
        input.to_string().as_bytes(),
    )
    .await;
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
    let response = send_body(
        host.addr,
        "POST",
        path,
        &headers,
        effectful.to_string().as_bytes(),
    )
    .await;
    assert_eq!(response.status, 501);
    assert_eq!(response.json()["code"], "execution_operation_unsupported");
    assert_eq!(store.orch_runs.lock().unwrap().len(), 1);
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
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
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
    let srv = spawn_host(
        Wave6MockStore::new(),
        AuthMode::Private,
        default_tokens(),
        dir,
    )
    .await;
    let auth = [("Authorization", "Bearer tofu_admin_1")];
    let path = "/api/v4/local-serve/deployments";
    let response = send(srv.addr, "GET", path, &auth).await;
    assert_eq!(response.status, 200, "{}", response.json());
    let body = response.json();
    let rows = body["data"]["instances"]
        .as_array()
        .expect("native ledger rows");
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["ls_owned", "ls_legacy", "ls_interrupted", "ls_ready"]
    );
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
}

#[tokio::test]
async fn wave6_credentials_vault_crud_redaction_reveal_and_rfc7807() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("vault_crud");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // Unauthenticated POST -> exact RFC 7807 401
    let unauth = send_body(
        srv.addr,
        "POST",
        "/api/v4/credentials",
        &[("Content-Type", "application/json")],
        br#"{"name":"my_token","value":"secret-1234567890"}"#,
    )
    .await;
    assert_rfc7807_problem(&unauth, 401, "permission");

    // Create credential -> exact 200 and plaintext secret never echoed
    let c_post = send_body(
        srv.addr,
        "POST",
        "/api/v4/credentials",
        &h_admin,
        br#"{"name":"my_token","value":"secret-1234567890","note":"wave6"}"#,
    )
    .await;
    assert_eq!(c_post.status, 200, "POST credentials: {}", c_post.text());
    assert!(!c_post.text().contains("secret-1234567890"));

    // Read-back GET /api/v4/credentials confirms entry persisted with secret redacted
    let c_list = send(srv.addr, "GET", "/api/v4/credentials", &h_admin).await;
    assert_eq!(c_list.status, 200);
    assert!(!c_list.text().contains("secret-1234567890"));
    assert!(
        c_list.json()["data"]["credentials"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "my_token"),
        "my_token must persist on GET /api/v4/credentials"
    );

    // Fernet reveal decrypts exact secret value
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

    // Delete -> 200; subsequent reveal -> RFC 7807 404
    let c_del = send(srv.addr, "DELETE", "/api/v4/credentials/my_token", &h_admin).await;
    assert_eq!(c_del.status, 200);
    let c_rev_gone = send_body(
        srv.addr,
        "POST",
        "/api/v4/credentials/my_token/reveal",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&c_rev_gone, 404, "not_found");
}

#[tokio::test]
async fn wave6_users_admin_create_readback_login_skills_and_provider_secrets() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("users_skills_providers");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];

    // Non-admin cannot create users -> exact RFC 7807 403
    let u_denied = send_body(
        srv.addr,
        "POST",
        "/api/v4/users",
        &h_user,
        br#"{"email":"new@example.com","password":"password1234"}"#,
    )
    .await;
    assert_rfc7807_problem(&u_denied, 403, "permission_denied");

    // Admin creates user -> exact 201 Created + password_hash never leaked + GET read-back confirms persistence
    let u_create = send_body(
        srv.addr,
        "POST",
        "/api/v4/users",
        &h_admin,
        br#"{"email":"alice@example.com","password":"strongpassword123","display_name":"Alice"}"#,
    )
    .await;
    assert_eq!(u_create.status, 201, "POST /users: {}", u_create.text());
    assert!(!u_create.text().contains("strongpassword123"));
    assert_eq!(
        u_create.json()["data"]["user"]["email"],
        "alice@example.com"
    );

    let u_list = send(srv.addr, "GET", "/api/v4/users", &h_admin).await;
    assert_eq!(u_list.status, 200);
    assert!(
        u_list.json()["data"]["users"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["email"] == "alice@example.com"),
        "created user must persist on GET /api/v4/users"
    );

    // Login succeeds with cookie and records last_login_at; wrong password returns RFC 7807 401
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
    assert!(
        store
            .tenant_users
            .lock()
            .unwrap()
            .values()
            .any(|u| u["email"] == "alice@example.com" && u["last_login_at"].is_number()),
        "tenant.user.record_login must persist last_login_at"
    );

    let u_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/users/login",
        &[("Content-Type", "application/json")],
        br#"{"email":"alice@example.com","password":"wrongpassword"}"#,
    )
    .await;
    assert_rfc7807_problem(&u_bad, 401, "unauthorized");

    // Skills: PUT /api/v4/skills/{id}/env for missing skill -> exact RFC 7807 404
    let sk_miss = send_body(
        srv.addr,
        "PUT",
        "/api/v4/skills/demo-skill/env",
        &h_admin,
        br#"{"name":"bad-name!","value":"x"}"#,
    )
    .await;
    assert_rfc7807_problem(&sk_miss, 404, "not_found");

    // Providers: GET /providers/catpaw/local-import + model-routing credential secret missing -> RFC 7807 404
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
    assert_rfc7807_problem(&sec_miss, 404, "not_found");
    let sec_put_miss = send_body(
        srv.addr,
        "PUT",
        "/api/v4/model-routing/credentials/missing-cred/secret",
        &h_admin,
        br#"{"expected_revision":0,"secret":"sk-test-1234567890"}"#,
    )
    .await;
    assert_rfc7807_problem(&sec_put_miss, 404, "not_found");
}

#[tokio::test]
async fn standalone_push_authenticates_subscribes_and_delivers_native_events() {
    #[derive(Default)]
    struct AbortRecorder(Mutex<Vec<(i64, String)>>, tokio::sync::Notify);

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
            self.1.notify_one();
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
        (
            socket,
            String::from_utf8(response).unwrap().to_ascii_lowercase(),
        )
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
            static_root: PathBuf::new(),
            index_file: PathBuf::new(),
        })
        .unwrap()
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
        // The socket can pong before the blocking execution callback runs.
        // Await the callback within the existing socket journey deadline.
        aborts.1.notified().await;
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
async fn push_websocket_enforces_scope_and_gates_abort_task() {
    #[derive(Default)]
    struct AbortRecorder(Mutex<Vec<(i64, String)>>);

    impl tofu_front_host::routes::execution::TaskExecutionPort for AbortRecorder {
        fn start_task(
            &self,
            _owner: i64,
            _payload: &Value,
        ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
            Ok(json!({}))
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

    async fn handshake(addr: SocketAddr, token: &str) -> (TcpStream, String) {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /api/push HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Protocol: tofu.push.v1\r\n\
             Authorization: Bearer {token}\r\n\r\n"
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            response.push(socket.read_u8().await.unwrap());
        }
        (
            socket,
            String::from_utf8(response).unwrap().to_ascii_lowercase(),
        )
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
            length => panic!("unexpected frame length {length}"),
        };
        let mut data = vec![0; length];
        socket.read_exact(&mut data).await.unwrap();
        (kind, data)
    }

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tokens = HashMap::new();
        tokens.insert("tok_empty".to_owned(), auth_ctx(1, &[]));
        tokens.insert("tok_apk".to_owned(), auth_ctx(1, &["mobile:apk"]));
        tokens.insert("tok_usage".to_owned(), auth_ctx(1, &["usage"]));
        tokens.insert("tok_conv".to_owned(), auth_ctx(1, &["conversations"]));
        tokens.insert(
            "tok_conv_chat".to_owned(),
            auth_ctx(1, &["conversations", "chat"]),
        );
        tokens.insert(
            "tok_conv_tasks".to_owned(),
            auth_ctx(1, &["conversations", "tasks"]),
        );
        tokens.insert("tok_admin".to_owned(), auth_ctx(1, &["admin"]));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hub = Arc::new(tofu_front_host::push::hub::PushHub::new());
        let aborts = Arc::new(AbortRecorder::default());
        let host = FrontHost::new(Config {
            listen: addr,
            static_root: PathBuf::new(),
            index_file: PathBuf::new(),
        })
        .unwrap()
        .with_auth(Arc::new(AuthGate::with_policy(
            Arc::new(MockValidator { tokens }),
            AuthMode::Private,
            false,
        )))
        .with_native_routes(
            NativeRoutes::with_store(Wave6MockStore::new()).with_task_execution(aborts.clone()),
        )
        .with_native_push(hub);
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(serve(listener, host, stopped));

        for denied in ["tok_empty", "tok_apk", "tok_usage"] {
            let (_, resp) = handshake(addr, denied).await;
            assert!(
                resp.starts_with("http/1.1 403"),
                "{denied} expected 403, got: {resp}"
            );
        }

        // `conversations`-only connects, but `abort_task` is NOT attached.
        let (mut conv_sock, resp) = handshake(addr, "tok_conv").await;
        assert!(resp.starts_with("http/1.1 101"), "{resp}");
        send_frame(
            &mut conv_sock,
            r#"{"action":"abort","channel":"chat","taskId":"blocked-task"}"#,
        )
        .await;
        send_frame(&mut conv_sock, r#"{"action":"ping","t":1}"#).await;
        let _ = read_frame(&mut conv_sock).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            aborts.0.lock().unwrap().is_empty(),
            "conversations-only socket must not invoke abort_task"
        );
        drop(conv_sock);

        // `chat`, `tasks`, and `admin` sockets attach `abort_task`.
        for (tok, task_id) in [
            ("tok_conv_chat", "chat-task"),
            ("tok_conv_tasks", "tasks-task"),
            ("tok_admin", "admin-task"),
        ] {
            let (mut sock, resp) = handshake(addr, tok).await;
            assert!(resp.starts_with("http/1.1 101"), "{tok}: {resp}");
            let msg = format!(r#"{{"action":"abort","channel":"chat","taskId":"{task_id}"}}"#);
            send_frame(&mut sock, &msg).await;
            send_frame(&mut sock, r#"{"action":"ping","t":2}"#).await;
            let _ = read_frame(&mut sock).await;
            drop(sock);
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let recorded = aborts.0.lock().unwrap().clone();
            if recorded.len() >= 3 || tokio::time::Instant::now() >= deadline {
                assert_eq!(recorded.len(), 3, "recorded aborts: {recorded:?}");
                assert!(recorded.contains(&(1, "chat-task".to_owned())));
                assert!(recorded.contains(&(1, "tasks-task".to_owned())));
                assert!(recorded.contains(&(1, "admin-task".to_owned())));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        shutdown.send(()).unwrap();
        serving.await.unwrap().unwrap();
    })
    .await
    .expect("push scope test completed");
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
        assert_eq!(
            response.status,
            expected,
            "cancel {id}: {:?}",
            response.json()
        );
        if expected == 200 {
            assert_eq!(response.json()["data"], json!({}));
        }
    }
    let timers = store.timers.lock().unwrap();
    assert_eq!(timers[&(1, "owned".to_owned())], "cancelled");
    assert_eq!(timers[&(2, "foreign".to_owned())], "active");
}

#[tokio::test]
async fn desktop_status_discovers_and_serves_only_attested_windows_setup() {
    let dir = unique_scratch_dir("desktop_setup");
    let dist = dir.join("desktop_dist");
    std::fs::create_dir(&dist).unwrap();
    let name = "Tofu-0.20.0-windows-x86_64.exe";
    let mut bytes = [0u8; 128];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[0x3c] = 0x40;
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    bytes[0x40 + 20] = 2;
    bytes[0x40 + 22] = 2;
    bytes[0x40 + 24..0x40 + 26].copy_from_slice(&0x10bu16.to_le_bytes());
    let artifact = dist.join(name);
    std::fs::write(&artifact, bytes).unwrap();
    let attestation = json!({
        "filename": name, "os": "windows", "arch": "x86_64", "version": "0.20.0",
        "kind": "full", "source": "built", "runtime_kind": "rust-native", "format": "exe",
        "size": bytes.len(), "sha256": sha256_hex(&bytes), "server_commit": "abcdef123456",
        "build_fingerprint": "rust-native:0.20.0:abcdef123456:123456abcdef"
    });
    let sidecar = dist.join(format!("{name}.attestation.json"));
    std::fs::write(&sidecar, attestation.to_string()).unwrap();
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
    let status = send(srv.addr, "GET", "/api/v4/desktop/status?os=all", &headers).await;
    assert_eq!(status.status, 200);
    let body = status.json();
    assert_eq!(body["data"]["visitor_os"], "windows");
    assert_eq!(body["data"]["downloads"][0]["filename"], name, "{body}");
    assert_eq!(body["data"]["downloads"][0]["format"], "exe");

    let path = format!("/api/v4/desktop/download/{name}");
    let download = send(srv.addr, "GET", &path, &headers).await;
    assert_eq!(download.status, 200);
    assert_eq!(download.body, bytes);

    // Even an explicit manifest cannot waive build provenance or PE validation.
    let manifest = dist.join("manifest.json");
    let mut incomplete = attestation.clone();
    incomplete
        .as_object_mut()
        .unwrap()
        .remove("build_fingerprint");
    std::fs::write(
        &manifest,
        json!({"artifacts": {name: incomplete}}).to_string(),
    )
    .unwrap();
    assert_eq!(send(srv.addr, "GET", &path, &headers).await.status, 410);
    std::fs::remove_file(manifest).unwrap();
    bytes[0x40] = 0;
    std::fs::write(&artifact, bytes).unwrap();
    let mut corrupt = attestation;
    corrupt["sha256"] = json!(sha256_hex(&bytes));
    std::fs::write(&sidecar, corrupt.to_string()).unwrap();
    assert_eq!(send(srv.addr, "GET", &path, &headers).await.status, 409);
    let status = send(srv.addr, "GET", "/api/v4/desktop/status?os=all", &headers).await;
    assert_eq!(status.json()["data"]["downloads"], json!([]));
}

#[tokio::test]
async fn desktop_status_offers_only_attested_rust_native_windows_zip_and_quarantines_legacy_exe() {
    let dir = unique_scratch_dir("desktop_download");
    let dist = dir.join("desktop_dist");
    std::fs::create_dir(&dist).unwrap();
    let server_version = include_str!("../../../../VERSION").trim();
    let built_zip_owned = format!("Tofu-{server_version}-windows-x86_64.zip");
    let built_zip = built_zip_owned.as_str();
    let mirrored_zip = "Tofu-0.19.9-windows-x86_64.zip";
    let missing_zip = "Tofu-0.19.11-windows-x86_64.zip";
    let legacy_exe = "Tofu-Setup-0.19.4-win64.exe";
    let node_exe = "tofu-node-0.19.12.exe";

    let built_bytes_owned = format!("PK\x03\x04rust-native-zip-{server_version}").into_bytes();
    let built_bytes = built_bytes_owned.as_slice();
    let mirrored_bytes = b"PK\x03\x04rust-native-zip-0.19.9";
    let legacy_bytes = b"MZ\x90\x00NullsoftInst-legacy-0.19.4";
    std::fs::write(dist.join(built_zip), built_bytes).unwrap();
    std::fs::write(dist.join(mirrored_zip), mirrored_bytes).unwrap();
    std::fs::write(dist.join(legacy_exe), legacy_bytes).unwrap();
    std::fs::write(dist.join(node_exe), b"node-bin").unwrap();

    let manifest = dist.join("manifest.json");
    // Phase 1: ONLY legacy pre-Rust 0.19.4 .exe exists -> must be quarantined, never advertised!
    std::fs::write(
        &manifest,
        json!({"artifacts": {
            legacy_exe: {
                "filename": legacy_exe,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows installer",
                "size": legacy_bytes.len(),
                "sha256": sha256_hex(legacy_bytes),
                "version": "0.19.4",
                "source": "built",
                "kind": "full",
                "git_sha": "1880948ba7768a67495ce621f5603ff2573113dc"
            }
        }})
        .to_string(),
    )
    .unwrap();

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
    let quarantined = send(srv.addr, "GET", "/api/v4/desktop/status", &headers).await;
    assert_eq!(quarantined.status, 200);
    let qbody = quarantined.json();
    assert_eq!(qbody["data"]["downloads"], json!([]), "{qbody}");
    assert_eq!(qbody["data"]["distribution_status"], "legacy_quarantined");
    assert_eq!(qbody["data"]["server_version"], server_version);
    let rejected = qbody["data"]["rejected_downloads"].as_array().unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["filename"], legacy_exe);
    assert_eq!(rejected[0]["reason"], "legacy_pre_rust_installer");
    assert_eq!(rejected[0]["legacy"], true);

    // Direct download of quarantined legacy .exe fails closed with 410 Gone.
    let blocked_dl = send(
        srv.addr,
        "GET",
        &format!("/api/v4/desktop/download/{legacy_exe}"),
        &headers,
    )
    .await;
    assert_eq!(blocked_dl.status, 410);
    assert_eq!(blocked_dl.json()["code"], "legacy_artifact_quarantined");

    // Phase 2: Attested rust-native ZIPs added alongside legacy .exe -> ONLY attested ZIP served.
    let built_fingerprint = format!("rust-native:{server_version}:deadbeef1234");
    std::fs::write(
        &manifest,
        json!({"artifacts": {
            built_zip: {
                "filename": built_zip,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows (x64) portable ZIP",
                "size": built_bytes.len(),
                "sha256": sha256_hex(built_bytes),
                "version": server_version,
                "source": "built",
                "kind": "full",
                "runtime_kind": "rust-native",
                "format": "zip",
                "server_commit": "deadbeef1234",
                "build_fingerprint": built_fingerprint
            },
            mirrored_zip: {
                "filename": mirrored_zip,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows (x64) portable ZIP",
                "size": mirrored_bytes.len(),
                "sha256": sha256_hex(mirrored_bytes),
                "version": "0.19.9",
                "source": "mirrored",
                "kind": "full",
                "runtime_kind": "rust-native",
                "format": "zip"
            },
            missing_zip: {
                "filename": missing_zip,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows (x64) portable ZIP",
                "size": 12,
                "sha256": "a".repeat(64),
                "version": "0.19.11",
                "source": "mirrored",
                "kind": "full",
                "runtime_kind": "rust-native",
                "format": "zip"
            },
            legacy_exe: {
                "filename": legacy_exe,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows installer",
                "size": legacy_bytes.len(),
                "sha256": sha256_hex(legacy_bytes),
                "version": "0.19.4",
                "source": "built",
                "kind": "full"
            },
            node_exe: {
                "filename": node_exe,
                "os": "windows",
                "arch": "x86_64",
                "label": "Tofu Node",
                "size": 8,
                "version": "0.19.12",
                "source": "built",
                "kind": "node"
            }
        }})
        .to_string(),
    )
    .unwrap();

    let status = send(srv.addr, "GET", "/api/v4/desktop/status", &headers).await;
    assert_eq!(status.status, 200);
    let body = status.json();
    let downloads = body["data"]["downloads"].as_array().unwrap();
    assert_eq!(downloads.len(), 1, "{body}");
    let path = format!("/api/v4/desktop/download/{built_zip}");
    assert_eq!(downloads[0]["filename"], built_zip);
    assert!(downloads[0]["url"].as_str().unwrap().ends_with(&path));
    assert_eq!(downloads[0]["source"], "built");
    assert_eq!(downloads[0]["hosted"], "server");
    assert_eq!(downloads[0]["runtime_kind"], "rust-native");
    assert_eq!(downloads[0]["format"], "zip");
    assert_eq!(downloads[0]["sha256"], sha256_hex(built_bytes));
    assert_eq!(downloads[0]["server_commit"], "deadbeef1234");
    assert_eq!(body["data"]["distribution_status"], "ready");

    // A phone can fetch for another machine without changing the detected browser or bypassing validation.
    let phone = [headers[0], ("User-Agent", "Android arm64")];
    let selected = send(srv.addr, "GET", "/api/v4/desktop/status?os=windows", &phone).await;
    assert_eq!(selected.status, 200);
    let selected = selected.json();
    assert_eq!(selected["data"]["visitor_os"], "");
    assert_eq!(selected["data"]["downloads"], body["data"]["downloads"]);
    assert_eq!(
        selected["data"]["rejected_downloads"],
        body["data"]["rejected_downloads"]
    );
    let mac = send(srv.addr, "GET", "/api/v4/desktop/status?os=macos", &headers).await;
    assert_eq!(mac.json()["data"]["downloads"], json!([]));
    assert_eq!(mac.json()["data"]["rejected_downloads"], json!([]));
    let all = send(srv.addr, "GET", "/api/v4/desktop/status?os=all", &phone).await;
    assert_eq!(all.status, 200);
    assert_eq!(all.json()["data"]["downloads"], body["data"]["downloads"]);
    assert_eq!(all.json()["data"]["visitor_os"], "");
    let bad = send(
        srv.addr,
        "GET",
        "/api/v4/desktop/status?os=unknown",
        &headers,
    )
    .await;
    assert_eq!(bad.status, 400);

    let download = send(srv.addr, "GET", &path, &headers).await;
    assert_eq!(download.status, 200);
    assert_eq!(download.body, built_bytes);

    // POST /api/v4/desktop/build refuses truthfully with 501 when no builder exists
    // and never writes a phantom `queued` entry into manifest.json.
    let manifest_before = std::fs::read_to_string(&manifest).unwrap();
    let build_start = send_body(
        srv.addr,
        "POST",
        "/api/v4/desktop/build",
        &[
            ("Authorization", "Bearer tofu_admin_1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"os":"windows"}"#,
    )
    .await;
    assert_eq!(build_start.status, 501);
    let bs = build_start.json();
    assert_eq!(bs["code"], "desktop_builder_unavailable");
    assert_eq!(bs["state"], "unavailable");
    assert_eq!(bs["execution_mode"], "external_workflow");
    assert_eq!(bs["in_process_builder"], false);
    assert_eq!(bs["expected_format"], "exe");
    assert_eq!(bs["runtime_kind"], "rust-native");
    assert!(bs["detail"].as_str().unwrap().contains("desktop.yml"));
    assert_eq!(std::fs::read_to_string(&manifest).unwrap(), manifest_before);

    std::fs::remove_file(manifest).unwrap();
    let fallback = send(srv.addr, "GET", "/api/v4/desktop/status", &headers).await;
    assert_eq!(fallback.status, 200);
    let body = fallback.json();
    assert_eq!(body["data"]["downloads"], json!([]));
    assert_eq!(body["data"]["distribution_status"], "unavailable");
    assert!(body["data"]["download_url"]
        .as_str()
        .unwrap()
        .ends_with("/releases/latest"));
}

#[tokio::test]
async fn desktop_status_and_download_support_windows_zip_and_aarch64_normalization() {
    let dir = unique_scratch_dir("desktop_download_win_zip");
    let dist = dir.join("desktop_dist");
    std::fs::create_dir(&dist).unwrap();
    let x64_zip = "Tofu-0.20.0-windows-x86_64.zip";
    let arm_zip = "Tofu-0.20.0-windows-aarch64.zip";
    let legacy_exe = "Tofu-Setup-0.19.10-win64.exe";
    let x64_bytes = b"PK\x03\x04x64";
    let arm_bytes = b"PK\x03\x04arm64";
    let legacy_bytes = b"MZlegacy";
    std::fs::write(dist.join(x64_zip), x64_bytes).unwrap();
    std::fs::write(dist.join(arm_zip), arm_bytes).unwrap();
    std::fs::write(dist.join(legacy_exe), legacy_bytes).unwrap();
    std::fs::write(
        dist.join("manifest.json"),
        json!({"artifacts": {
            x64_zip: {
                "filename": x64_zip,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows (x64) portable ZIP",
                "version": "0.20.0",
                "source": "built",
                "kind": "full",
                "runtime_kind": "rust-native",
                "format": "zip",
                "size": x64_bytes.len(),
                "sha256": sha256_hex(x64_bytes)
            },
            arm_zip: {
                "filename": arm_zip,
                "os": "windows",
                "arch": "aarch64",
                "label": "Windows (ARM64) portable ZIP",
                "version": "0.20.0",
                "source": "built",
                "kind": "full",
                "runtime_kind": "rust-native",
                "format": "zip",
                "size": arm_bytes.len(),
                "sha256": sha256_hex(arm_bytes)
            },
            legacy_exe: {
                "filename": legacy_exe,
                "os": "windows",
                "arch": "x86_64",
                "label": "Windows installer",
                "version": "0.19.10",
                "source": "mirrored",
                "kind": "full",
                "size": legacy_bytes.len(),
                "sha256": sha256_hex(legacy_bytes)
            }
        }})
        .to_string(),
    )
    .unwrap();

    let srv = spawn_host(
        Wave6MockStore::new(),
        AuthMode::Private,
        default_tokens(),
        dir,
    )
    .await;

    let arm_headers = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
        ("Sec-CH-UA-Arch", "\"arm\""),
    ];
    let arm_status = send(srv.addr, "GET", "/api/v4/desktop/status", &arm_headers).await;
    assert_eq!(arm_status.status, 200);
    let arm_body = arm_status.json();
    let arm_downloads = arm_body["data"]["downloads"].as_array().unwrap();
    assert_eq!(arm_downloads.len(), 1, "{arm_body}");
    assert_eq!(arm_downloads[0]["arch"], "arm64");
    assert_eq!(arm_downloads[0]["filename"], arm_zip);
    assert_eq!(arm_downloads[0]["runtime_kind"], "rust-native");
    assert_eq!(arm_downloads[0]["format"], "zip");

    let zip_resp = send(
        srv.addr,
        "GET",
        &format!("/api/v4/desktop/download/{arm_zip}"),
        &arm_headers,
    )
    .await;
    assert_eq!(zip_resp.status, 200);
    assert_eq!(
        zip_resp.headers.get("content-type").map(String::as_str),
        Some("application/zip")
    );
    assert_eq!(zip_resp.body, arm_bytes);

    let x64_headers = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
    ];
    let x64_status = send(srv.addr, "GET", "/api/v4/desktop/status", &x64_headers).await;
    assert_eq!(x64_status.status, 200);
    let x64_body = x64_status.json();
    let x64_downloads = x64_body["data"]["downloads"].as_array().unwrap();
    // Legacy .exe is quarantined; ONLY the attested rust-native portable ZIP is advertised.
    assert_eq!(x64_downloads.len(), 1, "{x64_body}");
    assert_eq!(x64_downloads[0]["filename"], x64_zip);
    assert_eq!(
        x64_body["data"]["rejected_downloads"][0]["filename"],
        legacy_exe
    );
}

#[tokio::test]
async fn wave6_automations_skill_source_roundtrip_redaction_and_isolation() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("auto_skill_source");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin1 = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_admin2 = [
        ("Authorization", "Bearer tofu_admin_2"),
        ("Content-Type", "application/json"),
    ];
    let h_chat = [
        ("Authorization", "Bearer tofu_chat_only"),
        ("Content-Type", "application/json"),
    ];

    // Initial GET shows unconfigured default state
    let init = send(
        srv.addr,
        "GET",
        "/api/v4/automations/skill-source",
        &h_admin1,
    )
    .await;
    assert_eq!(init.status, 200);
    assert_eq!(init.json()["data"]["revision"], 0);
    assert_eq!(init.json()["data"]["active"], false);
    assert_eq!(init.json()["data"]["credentialConfigured"], false);

    // Missing required scope -> exact RFC 7807 403
    let denied = send_body(
        srv.addr,
        "PUT",
        "/api/v4/automations/skill-source",
        &h_chat,
        br#"{"expectedRevision":0,"requestId":"req-denied","environment":"prod","active":true,"credential":"tok-skill-123"}"#,
    )
    .await;
    assert_rfc7807_problem(&denied, 403, "permission_denied");

    // Admin 1 PUT -> exact 200, secret redacted from response
    let auto_put = send_body(
        srv.addr,
        "PUT",
        "/api/v4/automations/skill-source",
        &h_admin1,
        br#"{"expectedRevision":0,"requestId":"req-skill-src-1","environment":"prod","active":true,"credential":"tok-skill-123"}"#,
    )
    .await;
    assert_eq!(
        auto_put.status,
        200,
        "PUT skill-source: {}",
        auto_put.text()
    );
    assert!(!auto_put.text().contains("tok-skill-123"));
    assert_eq!(auto_put.json()["data"]["revision"], 1);
    assert_eq!(auto_put.json()["data"]["environment"], "prod");
    assert_eq!(auto_put.json()["data"]["active"], true);
    assert_eq!(auto_put.json()["data"]["credentialConfigured"], true);

    // GET read-back confirms persisted configuration and secret redaction
    let auto_get = send(
        srv.addr,
        "GET",
        "/api/v4/automations/skill-source",
        &h_admin1,
    )
    .await;
    assert_eq!(
        auto_get.status,
        200,
        "GET skill-source: {}",
        auto_get.text()
    );
    assert!(!auto_get.text().contains("tok-skill-123"));
    assert_eq!(auto_get.json()["data"]["revision"], 1);
    assert_eq!(auto_get.json()["data"]["environment"], "prod");
    assert_eq!(auto_get.json()["data"]["active"], true);
    assert_eq!(auto_get.json()["data"]["credentialConfigured"], true);

    // Owner 2 isolation: Admin 2 does NOT see Owner 1's skill-source binding
    let other_get = send(
        srv.addr,
        "GET",
        "/api/v4/automations/skill-source",
        &h_admin2,
    )
    .await;
    assert_eq!(other_get.status, 200);
    assert_eq!(other_get.json()["data"]["revision"], 0);
    assert_eq!(other_get.json()["data"]["active"], false);
    assert_eq!(other_get.json()["data"]["credentialConfigured"], false);
}

#[tokio::test]
async fn wave6_config_surface_feishu_and_database_migration_cancel() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("config_surface");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];

    let feishu = send(srv.addr, "GET", "/api/v4/feishu/status", &h_admin).await;
    assert_eq!(feishu.status, 200);
    assert_eq!(feishu.json()["data"]["enabled"], false);
    assert_eq!(feishu.json()["data"]["status"]["state"], "disabled");

    let mig_get = send(srv.addr, "GET", "/api/v4/database/migration", &h_admin).await;
    assert_eq!(mig_get.status, 200);
    assert_eq!(mig_get.json()["data"]["job"], Value::Null);

    // Non-admin cancel -> exact RFC 7807 403
    let mig_denied = send_body(
        srv.addr,
        "POST",
        "/api/v4/database/migration/cancel",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mig_denied, 403, "permission_denied");

    // Idle cancel (no checkpoint file) -> deterministic RFC 7807 409 no_migration
    let mig_idle = send_body(
        srv.addr,
        "POST",
        "/api/v4/database/migration/cancel",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mig_idle, 409, "no_migration");

    // With a resumable checkpoint file present -> deterministic 200 cancelled=true + file deleted
    let checkpoint = srv.data_dir.join("tofudb-import-checkpoint.json");
    std::fs::write(&checkpoint, br#"{"state":"paused","phase":"copy"}"#).unwrap();
    let mig_ok = send_body(
        srv.addr,
        "POST",
        "/api/v4/database/migration/cancel",
        &h_admin,
        b"{}",
    )
    .await;
    assert_eq!(
        mig_ok.status,
        200,
        "cancel with checkpoint: {}",
        mig_ok.text()
    );
    assert_eq!(mig_ok.json()["data"]["cancelled"], true);
    assert!(
        !checkpoint.exists(),
        "checkpoint file must be removed on cancel"
    );

    let mig_after = send_body(
        srv.addr,
        "POST",
        "/api/v4/database/migration/cancel",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mig_after, 409, "no_migration");
}

#[tokio::test]
async fn wave6_browser_adapters_status_and_disconnected_test_503() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("browser_test");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    let adapters = send(srv.addr, "GET", "/api/v4/browser/adapters", &h_admin).await;
    assert_eq!(adapters.status, 200);
    assert!(adapters.json()["data"]["adapters"].is_array());

    let status = send(srv.addr, "GET", "/api/v4/browser/status", &h_admin).await;
    assert_eq!(status.status, 200);
    assert_eq!(status.json()["data"]["connected"], false);

    // Without a connected extension bridge, /api/v4/browser/test deterministically returns 503.
    let br_test = send(srv.addr, "GET", "/api/v4/browser/test", &h_admin).await;
    assert_eq!(
        br_test.status,
        503,
        "GET /api/v4/browser/test: {}",
        br_test.text()
    );
    let br_body = br_test.json();
    assert_eq!(br_body["ok"], false);
    assert_eq!(br_body["error"], "Extension not connected");
    assert_eq!(br_body["status"]["connected"], false);
    assert_eq!(br_body["status"]["clients"], json!([]));

    // Explicitly requesting a disconnected clientId -> exact RFC 7807 400
    let br_bad_client = send(
        srv.addr,
        "GET",
        "/api/v4/browser/test?clientId=missing-client",
        &h_admin,
    )
    .await;
    assert_rfc7807_problem(&br_bad_client, 400, "bad_request");
}

#[tokio::test]
async fn wave6_devices_adapter_and_scheduler_behavioral_checks() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("devices_adapter_sched");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // devices & desktop nodes
    let ds = send(srv.addr, "GET", "/api/v4/desktop/status", &h_admin).await;
    assert_eq!(ds.status, 200);
    assert!(ds.json()["data"].is_object());

    for (method, path, payload) in [
        ("GET", "/api/v4/desktop/streams/cmd-none", b"".as_slice()),
        (
            "PATCH",
            "/api/v4/desktop/nodes/n1",
            br#"{"name":"Desk"}"#.as_slice(),
        ),
        ("DELETE", "/api/v4/desktop/nodes/n1", b"".as_slice()),
        ("POST", "/api/v4/desktop/nodes/n1/confirm", b"{}".as_slice()),
        ("POST", "/api/v4/desktop/nodes/n1/reject", b"{}".as_slice()),
        (
            "PUT",
            "/api/v4/devices/n1/ceiling",
            br#"{"expected_revision":0,"tiers":{"read":true}}"#.as_slice(),
        ),
    ] {
        let r = send_body(srv.addr, method, path, &h_admin, payload).await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }

    let put_defaults = send_body(
        srv.addr,
        "PUT",
        "/api/v4/devices/defaults",
        &h_admin,
        br#"{"computer":null}"#,
    )
    .await;
    assert_eq!(
        put_defaults.status,
        200,
        "PUT devices/defaults: {}",
        put_defaults.text()
    );
    assert_eq!(put_defaults.json()["data"]["computer"], Value::Null);
    let get_defaults = send(srv.addr, "GET", "/api/v4/devices/defaults", &h_admin).await;
    assert_eq!(get_defaults.status, 200);
    assert_eq!(get_defaults.json()["data"]["computer"], Value::Null);

    // adapter 7/7 -> exact RFC 7807 400 envelopes
    let r = send(srv.addr, "GET", "/api/v4/adapter/oauth/status", &h_admin).await;
    assert_rfc7807_problem(&r, 400, "bad_request");

    for (method, path, payload) in [
        (
            "GET",
            "/api/v4/adapter/oauth/status?agent_id=missing&state=abc123456789",
            b"".as_slice(),
        ),
        (
            "POST",
            "/api/v4/adapter/stop",
            br#"{"agent_id":"missing"}"#.as_slice(),
        ),
        (
            "POST",
            "/api/v4/adapter/ensure",
            br#"{"agent_id":"missing"}"#.as_slice(),
        ),
        (
            "POST",
            "/api/v4/adapter/oauth/start",
            br#"{"agent_id":"missing","provider":"codex"}"#.as_slice(),
        ),
        (
            "POST",
            "/api/v4/adapter/oauth/callback",
            br#"{"agent_id":"missing","provider":"codex","state":"abc123","code":"xyz"}"#
                .as_slice(),
        ),
        (
            "DELETE",
            "/api/v4/adapter/accounts",
            br#"{"agent_id":"missing","name":"acct1"}"#.as_slice(),
        ),
    ] {
        let r = send_body(srv.addr, method, path, &h_admin, payload).await;
        let body = assert_rfc7807_problem(&r, 400, "bad_request");
        assert_eq!(body["detail"], "unknown agent_id", "{method} {path}");
    }

    // scheduler & timer controls -> exact status + RFC 7807 404
    let r = send(
        srv.addr,
        "GET",
        "/api/v4/scheduler/tasks/t1/history",
        &h_admin,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["history"], json!([]));

    let trig = send_body(
        srv.addr,
        "POST",
        "/api/v4/scheduler/tasks/t1/trigger",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&trig, 404, "not_found");

    for act in ["cancel", "check", "trigger"] {
        let r = send_body(
            srv.addr,
            "POST",
            &format!("/api/v4/timer/tm-missing/{act}"),
            &h_admin,
            b"{}",
        )
        .await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }
}

#[tokio::test]
async fn wave6_uploads_pdf_vlm_and_channels_mutations_readback() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("uploads_channels");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // uploads: pdf vlm tasks (missing filename -> RFC 7807 400; with filename -> 200)
    let vlm_bad = send(srv.addr, "GET", "/api/v4/pdf/vlm-tasks", &h_admin).await;
    assert_rfc7807_problem(&vlm_bad, 400, "bad_request");

    let vlm_ok = send(
        srv.addr,
        "GET",
        "/api/v4/pdf/vlm-tasks?filename=paper.pdf",
        &h_admin,
    )
    .await;
    assert_eq!(vlm_ok.status, 200);
    assert!(vlm_ok.json()["data"]["tasks"].is_array());

    for method in ["GET", "DELETE"] {
        let r = send(
            srv.addr,
            method,
            "/api/v4/pdf/vlm-parse/t-missing",
            &h_admin,
        )
        .await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }

    // channels: PUT wecom/qq/wechat/github + GET read-back confirms persisted state + outbox approve 404
    for ch in ["wecom", "qq", "wechat", "github"] {
        let put = send_body(
            srv.addr,
            "PUT",
            &format!("/api/v4/channels/{ch}"),
            &h_admin,
            br#"{"enabled":false}"#,
        )
        .await;
        assert_eq!(put.status, 200, "PUT /api/v4/channels/{ch}: {}", put.text());
        let get = send(srv.addr, "GET", &format!("/api/v4/channels/{ch}"), &h_admin).await;
        assert_eq!(get.status, 200, "GET /api/v4/channels/{ch}: {}", get.text());
        assert_eq!(get.json()["data"]["enabled"], false);
    }

    let outbox_miss = send_body(
        srv.addr,
        "POST",
        "/api/v4/channels/outbox/item-missing/approve",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&outbox_miss, 404, "not_found");
}

#[tokio::test]
async fn wave6_paper_lookup_poll_abort_and_builds_location_layout_rfc7807_and_isolation() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("paper_synctex");
    let doc_hex = "a".repeat(64);
    let build_hex = "b".repeat(32);
    // Seed an owned paper document for Owner 1 to verify cross-owner 404 isolation
    store.paper_documents.lock().unwrap().insert(
        (1, doc_hex.clone()),
        json!({
            "document_id": doc_hex,
            "user_id": 1,
            "title": "Owner 1 Paper",
        }),
    );

    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user2 = [
        ("Authorization", "Bearer tofu_user_2"),
        ("Content-Type", "application/json"),
    ];

    // paper read/lookup routes -> 200 + explicit JSON envelope
    let pdf_st = send(
        srv.addr,
        "GET",
        "/api/v4/paper/translate/pdf/status",
        &h_admin,
    )
    .await;
    assert_eq!(pdf_st.status, 200);
    assert!(pdf_st.json()["data"].is_object());

    let vid_lu = send(
        srv.addr,
        "GET",
        "/api/v4/paper/video/lookup?paper_hash=abc123",
        &h_admin,
    )
    .await;
    assert_eq!(vid_lu.status, 200);
    assert_eq!(vid_lu.json()["data"]["found"], false);

    for (ep, body_bytes, miss_key) in [
        (
            "/api/v4/paper/translate/lookup",
            br#"{"paper_hash":"0123456789abcdef","lang":"zh"}"#.as_slice(),
            "ok",
        ),
        (
            "/api/v4/paper/report/lookup",
            br#"{"paper_hash":"0123456789abcdef"}"#.as_slice(),
            "ok",
        ),
        (
            "/api/v4/paper/podcast/lookup",
            br#"{"paper_hash":"0123456789abcdef"}"#.as_slice(),
            "found",
        ),
    ] {
        let r = send_body(srv.addr, "POST", ep, &h_admin, body_bytes).await;
        assert_eq!(r.status, 200, "POST {ep}: {}", r.text());
        assert_eq!(r.json()["data"][miss_key], false, "POST {ep}: {}", r.text());
    }

    // Missing poll & abort tasks -> exact RFC 7807 404
    for ep in [
        "/api/v4/paper/translate/poll?task_id=t1",
        "/api/v4/paper/report/poll?task_id=t1",
        "/api/v4/paper/podcast/poll?task_id=t1",
        "/api/v4/paper/qa/poll?task_id=t1",
        "/api/v4/paper/recommend/poll?task_id=t1",
        "/api/v4/paper/deepen/poll/t1",
    ] {
        let r = send(srv.addr, "GET", ep, &h_admin).await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }
    for ep in [
        "/api/v4/paper/translate/abort/t1",
        "/api/v4/paper/report/abort/t1",
        "/api/v4/paper/podcast/abort/t1",
        "/api/v4/paper/qa/abort/t1",
        "/api/v4/paper/deepen/abort/t1",
    ] {
        let r = send_body(srv.addr, "POST", ep, &h_admin, b"{}").await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }
    let rec_ab = send_body(
        srv.addr,
        "POST",
        "/api/v4/paper/recommend/abort",
        &h_admin,
        br#"{"task_id":"t1"}"#,
    )
    .await;
    assert_rfc7807_problem(&rec_ab, 404, "not_found");

    // Paper builds location / inverse / layout:
    // 1. Unknown/invalid fields -> exact RFC 7807 400 bad_request
    let loc_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/paper/builds/doc1/b1/location",
        &h_admin,
        br#"{"file":"main.tex","line":1,"extra":true}"#,
    )
    .await;
    assert_rfc7807_problem(&loc_bad, 400, "bad_request");

    let inv_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/paper/builds/doc1/b1/location/inverse",
        &h_admin,
        br#"{"page":1,"x":10,"y":10}"#,
    )
    .await;
    assert_rfc7807_problem(&inv_bad, 400, "bad_request");

    // 2. Malformed document id -> exact RFC 7807 400 invalid_document_id
    let layout_bad_id = send_body(
        srv.addr,
        "POST",
        "/api/v4/paper/builds/doc1/b1/layout",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&layout_bad_id, 400, "invalid_document_id");

    // 3. Valid 64-hex doc_id + valid bodies with missing build -> exact RFC 7807 404 build_not_found
    let loc_miss = send_body(
        srv.addr,
        "POST",
        &format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/location"),
        &h_admin,
        br#"{"file":"main.tex","line":1}"#,
    )
    .await;
    assert_rfc7807_problem(&loc_miss, 404, "build_not_found");

    let inv_miss = send_body(
        srv.addr,
        "POST",
        &format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/location/inverse"),
        &h_admin,
        br#"{"page":1,"h":10.0,"v":10.0}"#,
    )
    .await;
    assert_rfc7807_problem(&inv_miss, 404, "build_not_found");

    let layout_miss_build = send_body(
        srv.addr,
        "POST",
        &format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/layout"),
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&layout_miss_build, 404, "build_not_found");

    // 4. Cross-owner isolation: Owner 2 cannot access Owner 1's paper document -> exact 404 document_not_found
    let foreign_layout = send_body(
        srv.addr,
        "POST",
        &format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/layout"),
        &h_user2,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&foreign_layout, 404, "document_not_found");
}

#[tokio::test]
async fn wave6_daily_report_calendar_and_backfill_behavioral() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("daily_report_w6");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    let cal = send(
        srv.addr,
        "GET",
        "/api/v4/daily-report/calendar/2099/12",
        &h_admin,
    )
    .await;
    assert_eq!(cal.status, 200);
    assert_eq!(cal.json()["data"]["year"], 2099);
    assert_eq!(cal.json()["data"]["month"], 12);

    // Valid future date with 0 conversations -> exact 200 with empty stats
    let bf_ok = send_body(
        srv.addr,
        "POST",
        "/api/v4/daily-report/backfill/2099-12-01",
        &h_admin,
        b"{}",
    )
    .await;
    assert_eq!(bf_ok.status, 200, "backfill ok: {}", bf_ok.text());
    assert_eq!(bf_ok.json()["data"]["tasks"], json!([]));
    assert_eq!(bf_ok.json()["data"]["stats"]["totalConversations"], 0);

    // Invalid date -> exact RFC 7807 400
    let bf_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/daily-report/backfill/not-a-date",
        &h_admin,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&bf_bad, 400, "bad_request");
}

#[tokio::test]
async fn wave6_mcp_research_oauth_router_site_packs_and_client_logs() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("mcp_research_logs");
    let proj_dir = std::fs::canonicalize(&dir).unwrap();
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

    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // mcp: install status (400 missing id, 404 unknown id), updates, uninstall
    let inst_bad = send(
        srv.addr,
        "GET",
        "/api/v4/mcp/catalog/install/status",
        &h_admin,
    )
    .await;
    assert_rfc7807_problem(&inst_bad, 400, "bad_request");

    let inst_miss = send(
        srv.addr,
        "GET",
        "/api/v4/mcp/catalog/install/status?id=srv-miss",
        &h_admin,
    )
    .await;
    assert_rfc7807_problem(&inst_miss, 404, "not_found");

    let updates = send(srv.addr, "GET", "/api/v4/mcp/updates", &h_admin).await;
    assert_eq!(updates.status, 200);
    assert!(updates.json()["data"].is_object());

    let uninst = send_body(
        srv.addr,
        "POST",
        "/api/v4/mcp/catalog/uninstall",
        &h_admin,
        br#"{"id":"missing-srv","purge":true}"#,
    )
    .await;
    assert_eq!(uninst.status, 200);
    assert_eq!(uninst.json()["data"]["purged"], true);

    // research/capabilities
    let cap = send(srv.addr, "GET", "/api/v4/research/capabilities", &h_admin).await;
    assert_eq!(cap.status, 200);
    assert!(cap.json()["data"].is_object());

    // oauth: flows/{id} (404 RFC 7807), usage/quotas (200)
    let flow = send(
        srv.addr,
        "GET",
        "/api/v4/oauth/accounts/flows/0123456789abcdef0123456789abcdef",
        &h_admin,
    )
    .await;
    assert_rfc7807_problem(&flow, 404, "not_found");

    let quotas = send(srv.addr, "GET", "/api/v4/oauth/usage/quotas", &h_admin).await;
    assert_eq!(quotas.status, 200);
    assert!(quotas.json()["data"].is_object());

    // router: owner-delegation (revoke false + GET read-back confirms persisted)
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
    assert_eq!(deleg.status, 200, "POST owner-delegation: {}", deleg.text());
    assert_eq!(deleg.json()["data"]["active"], false);

    let deleg_get = send(srv.addr, "GET", "/api/v4/router/owner-delegation", &h_admin).await;
    assert_eq!(deleg_get.status, 200);
    assert_eq!(deleg_get.json()["data"]["active"], false);

    // site-packs POST invalid -> exact RFC 7807 400
    let sp_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/site-packs",
        &h_admin,
        br#"{"manifest":{}}"#,
    )
    .await;
    assert_rfc7807_problem(&sp_bad, 400, "bad_request");

    // project/status must read the conversation metadata-only (uses derive_messages)
    let project_status = send(
        srv.addr,
        "GET",
        "/api/v4/project/status?conv_id=conv-auth-1",
        &h_admin,
    )
    .await;
    assert_eq!(project_status.status, 200);

    // logs/client empty + non-empty relay writes natively to frontend.log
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
    assert!(
        log.contains("[WARNING] frontend [tofu-front-host]"),
        "{log}"
    );
    assert!(
        log.contains("[client:wave6-native] durable browser relay fixture"),
        "{log}"
    );
}

#[tokio::test]
async fn wave6_turn_attempt_autotranslate_bypasses_501_and_reaches_execution_scope_503() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("attempt_autotranslate");
    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];

    // Carrying autoTranslate must NOT trigger the 501 unsupported-operation refusal:
    // execution passes config validation and reaches execution-scope check (exact RFC 7807 503).
    let attempt = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-missing/turns/turn-missing/attempts",
        &h_admin,
        br#"{"commandId":"cmd-auto-translate","operation":"regenerate","expectedProjectionRevision":1,"config":{"autoTranslate":true}}"#,
    )
    .await;
    let body = assert_rfc7807_problem(&attempt, 503, "execution_host_unavailable");
    assert_eq!(
        body["detail"],
        "Conversation execution scope is unavailable"
    );

    // Contrast: an unsupported externalRuntime config MUST return exact RFC 7807 501.
    let unsupported = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-missing/turns/turn-missing/attempts",
        &h_admin,
        br#"{"commandId":"cmd-ext-rt","operation":"regenerate","expectedProjectionRevision":1,"config":{"externalRuntime":{"provider":"custom"}}}"#,
    )
    .await;
    assert_eq!(unsupported.status, 501, "body={}", unsupported.text());
    assert_eq!(
        unsupported.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(unsupported.json()["status"], 501);
}

#[tokio::test]
async fn wave6_project_coordination_responsibilities_and_shared_files_roundtrip() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("project_coord_sf");
    let proj_dir = std::fs::canonicalize(&dir).unwrap();
    let shared_file = proj_dir.join("notes.txt");
    std::fs::write(&shared_file, "hello shared world\n").unwrap();

    store.seed_conversation(
        1,
        "conv-auth-1",
        json!({
            "id": "conv-auth-1",
            "title": "Auth",
            "metadata": {"settings": {"projectPath": proj_dir.to_string_lossy()}},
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
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {"content": "share notes.txt"}
        }),
    );

    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_admin = [
        ("Authorization", "Bearer tofu_admin_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user2 = [
        ("Authorization", "Bearer tofu_user_2"),
        ("Content-Type", "application/json"),
    ];

    // 1. Responsibilities pause/cancel/reconcile:
    //    - Missing expectedRevision / Idempotency-Key -> exact RFC 7807 400
    //    - Valid command envelope with missing responsibility -> exact RFC 7807 404
    for act in ["pause", "cancel", "reconcile"] {
        let bad = send_body(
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
        assert_rfc7807_problem(&bad, 400, "bad_request");

        let miss = send_body(
            srv.addr,
            "POST",
            &format!("/api/v4/project/coordination/responsibilities/{act}"),
            &[
                ("Authorization", "Bearer tofu_admin_1"),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &format!("idem-resp-{act}-1")),
            ],
            &serde_json::to_vec(&json!({
                "projectPath": proj_dir.to_string_lossy(),
                "responsibilityId": "resp-missing",
                "expectedRevision": 1,
            }))
            .unwrap(),
        )
        .await;
        assert_rfc7807_problem(&miss, 404, "not_found");
    }

    // 2. Shared-files register: missing expectedRevision & Idempotency-Key -> exact RFC 7807 400
    let sf_bad = send_body(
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
    assert_rfc7807_problem(&sf_bad, 400, "bad_request");

    // 3. Shared-files register with valid contract -> exact 200 + persisted + read-back + Owner 2 isolation
    let sf_reg = send_body(
        srv.addr,
        "POST",
        "/api/v4/project/coordination/shared-files/register",
        &[
            ("Authorization", "Bearer tofu_admin_1"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "idem-sf-reg-1"),
        ],
        &serde_json::to_vec(&json!({
            "projectPath": proj_dir.to_string_lossy(),
            "path": "notes.txt",
            "purpose": "Notes",
            "expectedRevision": 0,
            "authorizationSource": {
                "conversationId": "conv-auth-1",
                "turnId": "turn-auth-1",
                "projectionRevision": 1,
            }
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(
        sf_reg.status,
        200,
        "shared-files/register: {}",
        sf_reg.text()
    );
    let reg_data = sf_reg.json()["data"].clone();
    assert_eq!(reg_data["path"], "notes.txt");
    assert_eq!(reg_data["purpose"], "Notes");
    assert_eq!(reg_data["revision"], 1);
    assert_eq!(reg_data["status"], "current");
    let sf_id = reg_data["id"]
        .as_str()
        .expect("registered shared file id")
        .to_owned();
    let sf_digest = reg_data["digest"]
        .as_str()
        .expect("registered shared file digest")
        .to_owned();

    // Read-back via shared-files/read verifies exact persisted file content
    let sf_read = send_body(
        srv.addr,
        "POST",
        "/api/v4/project/coordination/shared-files/read",
        &h_admin,
        &serde_json::to_vec(&json!({
            "projectPath": proj_dir.to_string_lossy(),
            "reference": {
                "id": sf_id,
                "revision": 1,
                "digest": sf_digest,
            }
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(sf_read.status, 200, "shared-files/read: {}", sf_read.text());
    assert_eq!(sf_read.json()["data"]["content"], "hello shared world\n");

    // Owner 2 cannot read Owner 1's registered shared file -> isolated RFC 7807 400
    let sf_foreign = send_body(
        srv.addr,
        "POST",
        "/api/v4/project/coordination/shared-files/read",
        &h_user2,
        &serde_json::to_vec(&json!({
            "projectPath": proj_dir.to_string_lossy(),
            "reference": {
                "id": sf_id,
                "revision": 1,
                "digest": sf_digest,
            }
        }))
        .unwrap(),
    )
    .await;
    let sf_foreign_body = assert_rfc7807_problem(&sf_foreign, 400, "bad_request");
    assert_eq!(
        sf_foreign_body["detail"],
        "Shared-file reference not found in owned project"
    );
}

#[tokio::test]
async fn wave6_swarm_agents_and_tasks_stream_isolation_and_rfc7807() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("swarm_agents_tasks");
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

    // 1. Swarm + Agents -> exact RFC 7807 404 envelopes
    let sw_ab = send_body(srv.addr, "POST", "/api/v4/swarm/abort/t1", &h_user, b"{}").await;
    let sw_ab_body = assert_rfc7807_problem(&sw_ab, 404, "not_found");
    assert_eq!(sw_ab_body["detail"], "Swarm not found");

    let sw_stop = send_body(
        srv.addr,
        "POST",
        "/api/v4/swarm/runs/r1/agents/a1/stop",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&sw_stop, 404, "swarm_agent_not_found");

    for ep in [
        "/api/v4/agents/paper/report/poll?task_id=t1",
        "/api/v4/agents/paper/translate/poll?task_id=t1",
    ] {
        let r = send(srv.addr, "GET", ep, &h_user).await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }
    let ag_sw_ab = send_body(
        srv.addr,
        "POST",
        "/api/v4/agents/swarm/abort/t1",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&ag_sw_ab, 404, "not_found");

    // 2. Tasks: list, terminal SSE stream + Owner 2 isolation + abort/tool_result/DELETE RFC 7807
    let tl = send(srv.addr, "GET", "/api/v4/tasks", &h_user).await;
    assert_eq!(tl.status, 200);
    assert_eq!(tl.json()["data"], json!({"tasks": [], "total": 0}));

    let ts = send(srv.addr, "GET", "/api/v4/tasks/task-done-1/stream", &h_user).await;
    assert_eq!(ts.status, 200);
    assert!(ts.headers["content-type"].starts_with("text/event-stream"));
    let sse_txt = ts.text();
    assert!(sse_txt.contains("id: 1\n"));
    assert!(sse_txt.contains("\"type\":\"done\""));

    let ts_foreign = send(
        srv.addr,
        "GET",
        "/api/v4/tasks/task-done-1/stream",
        &h_user2,
    )
    .await;
    assert_rfc7807_problem(&ts_foreign, 404, "not_found");

    let t_abort = send_body(
        srv.addr,
        "POST",
        "/api/v4/tasks/task-done-1/abort",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&t_abort, 404, "not_found");

    let t_tool = send_body(
        srv.addr,
        "POST",
        "/api/v4/tasks/t-miss/tool_result",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&t_tool, 404, "not_found");

    let t_del_denied = send(srv.addr, "DELETE", "/api/v4/tasks/t-miss", &h_user).await;
    assert_rfc7807_problem(&t_del_denied, 403, "permission_denied");

    let t_del_miss = send(srv.addr, "DELETE", "/api/v4/tasks/t-miss", &h_admin).await;
    assert_rfc7807_problem(&t_del_miss, 404, "not_found");
}

#[tokio::test]
async fn wave6_conversations_usage_recovery_compact_and_chat_controls_rfc7807() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("conv_chat_controls");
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

    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_user = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user2 = [
        ("Authorization", "Bearer tofu_user_2"),
        ("Content-Type", "application/json"),
    ];

    // 1. Usage-recovery GET/POST + cross-owner 404 isolation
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

    let ur_foreign = send(
        srv.addr,
        "GET",
        "/api/v4/conversations/conv-ordinary/turns/turn-ok-1/usage-recovery",
        &h_user2,
    )
    .await;
    assert_eq!(
        ur_foreign.status,
        404,
        "foreign usage-recovery: {}",
        ur_foreign.text()
    );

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

    // 2. Compact: missing 404, foreign 404, empty 422, coordinator idempotent 200, ordinary 409
    let cmp_miss = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-miss/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&cmp_miss, 404, "not_found");

    let cmp_foreign = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-ordinary/compact",
        &h_user2,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&cmp_foreign, 404, "not_found");

    let cmp_empty = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-empty/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&cmp_empty, 422, "nothing_to_compact");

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

    let cmp_ord = send_body(
        srv.addr,
        "POST",
        "/api/v4/conversations/conv-ordinary/compact",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&cmp_ord, 409, "compaction_requires_execution_host");
    assert_eq!(cmp_ord.headers.get("x-proxied-by"), None);

    // 3. Chat human I/O & control -> exact RFC 7807 envelopes
    for (path, body) in [
        (
            "/api/v4/chat/stdin-response",
            br#"{"stdinId":"s1","input":"ok"}"#.as_slice(),
        ),
        (
            "/api/v4/chat/human-response",
            br#"{"guidanceId":"g1","response":"yes"}"#.as_slice(),
        ),
        ("/api/v4/chat/abort/task-done-1", b"{}".as_slice()),
        ("/api/v4/chat/interrupt-command/t1", b"{}".as_slice()),
        (
            "/api/v4/chat/background-command/t1",
            br#"{"roundNum":1,"toolCallId":"tc-1"}"#.as_slice(),
        ),
    ] {
        let r = send_body(srv.addr, "POST", path, &h_user, body).await;
        assert_rfc7807_problem(&r, 404, "not_found");
    }

    let kick_empty = send_body(
        srv.addr,
        "POST",
        "/api/v4/chat/autopilot/kick",
        &h_user,
        br#"{"convId":"conv-empty"}"#,
    )
    .await;
    let kick_body = assert_rfc7807_problem(&kick_empty, 409, "conflict");
    assert_eq!(kick_body["detail"], "conversation_empty");
}

#[tokio::test]
async fn wave6_orchestrations_and_motion_controls_rfc7807_and_owner_isolation() {
    let store = Wave6MockStore::new();
    let dir = unique_scratch_dir("orch_motion");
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

    let srv = spawn_host(Arc::clone(&store), AuthMode::Private, default_tokens(), dir).await;
    let h_user = [
        ("Authorization", "Bearer tofu_user_1"),
        ("Content-Type", "application/json"),
    ];
    let h_user2 = [
        ("Authorization", "Bearer tofu_user_2"),
        ("Content-Type", "application/json"),
    ];

    // 1. Orchestrations: poll/abort/human-approve/human-input + terminal 409 + cross-owner 404
    let o_poll = send(
        srv.addr,
        "GET",
        "/api/v4/orchestrations/run/poll/t1",
        &h_user,
    )
    .await;
    assert_rfc7807_problem(&o_poll, 404, "not_found");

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

    // RunAbort delegates to handle_abort_task: owner 1 sees 409 terminal on run-done-1,
    // while foreign owner 2 still sees 404 not_found (owner isolation preserved).
    let o_ra_term = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/run/abort/run-done-1",
        &h_user,
        b"{}",
    )
    .await;
    assert_eq!(o_ra_term.status, 409);
    assert_eq!(o_ra_term.json()["mutation"]["reason"], "terminal");

    let o_ra_foreign = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/run/abort/run-done-1",
        &h_user2,
        b"{}",
    )
    .await;
    assert_eq!(o_ra_foreign.status, 404);
    assert_eq!(o_ra_foreign.json()["mutation"]["action"], "abort_run");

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

    let o_ta_foreign = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/tasks/run-done-1/abort",
        &h_user2,
        b"{}",
    )
    .await;
    assert_eq!(o_ta_foreign.status, 404);
    assert_eq!(o_ta_foreign.json()["mutation"]["action"], "abort_run");

    let o_tr = send_body(
        srv.addr,
        "POST",
        "/api/v4/orchestrations/tasks/run-done-1/resume",
        &h_user,
        b"{}",
    )
    .await;
    let o_tr_body = assert_rfc7807_problem(&o_tr, 409, "conflict");
    assert!(
        o_tr_body["detail"]
            .as_str()
            .unwrap_or("")
            .contains("interrupted"),
        "expected interrupted-run refusal detail, got {o_tr_body}"
    );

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

    // 2. Motion: poll, abort, scene regen/edit/revert, subtitle-style + cross-owner 404 isolation
    let mv_poll_miss = send(
        srv.addr,
        "GET",
        "/api/v4/motion/videos/poll/mv-miss",
        &h_user,
    )
    .await;
    assert_rfc7807_problem(&mv_poll_miss, 404, "not_found");

    let mv_ab_miss = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/abort/mv-miss",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mv_ab_miss, 404, "not_found");

    let mv_regen_run = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-run-1/scenes/scene-001/regen",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mv_regen_run, 400, "bad_request");

    let mv_edit_miss = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-miss/scenes/scene-001/edit",
        &h_user,
        br#"{"instruction":"brighter","op":"rewrite"}"#,
    )
    .await;
    assert_rfc7807_problem(&mv_edit_miss, 404, "not_found");

    let mv_rev_miss = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-miss/scenes/scene-001/revert",
        &h_user,
        br#"{"version":1}"#,
    )
    .await;
    assert_rfc7807_problem(&mv_rev_miss, 404, "not_found");

    let mv_sub_bad = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-done-1/subtitle-style",
        &h_user,
        br#"{"style":{"bad_key":1}}"#,
    )
    .await;
    assert_rfc7807_problem(&mv_sub_bad, 400, "bad_request");

    let mv_regen_done = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-done-1/scenes/scene-001/regen",
        &h_user,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mv_regen_done, 503, "motion_worker_unavailable");
    assert_eq!(mv_regen_done.headers.get("x-proxied-by"), None);

    // Cross-owner isolation: Owner 2 cannot poll, abort, edit, or style Owner 1's motion video jobs
    let mv_foreign_poll = send(
        srv.addr,
        "GET",
        "/api/v4/motion/videos/poll/mv-done-1",
        &h_user2,
    )
    .await;
    assert_rfc7807_problem(&mv_foreign_poll, 404, "not_found");

    let mv_foreign_regen = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-done-1/scenes/scene-001/regen",
        &h_user2,
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&mv_foreign_regen, 404, "not_found");

    let mv_foreign_sub = send_body(
        srv.addr,
        "POST",
        "/api/v4/motion/videos/mv-done-1/subtitle-style",
        &h_user2,
        br#"{"style":{"font_px":24}}"#,
    )
    .await;
    assert_rfc7807_problem(&mv_foreign_sub, 404, "not_found");
}
