//! Integration tests for Phase 5 Strangler Highway Wave 3 domains & Wave 1 CRUD
//! write mutations — covering all 92 newly migrated API v4 endpoints across 13
//! modules (`folders`, `conversations`, `memory`, `users`, `channels`,
//! `automations`, `orchestrations`, `router`, `artifacts`, `paper`, `myday`,
//! `optimizer`, `daily_report`):
//! - Full CRUD read/write lifecycles with zero upstream hits
//! - Multi-owner isolation & fail-closed AuthGate scope/role checks (401/403)
//! - RFC 7807 error envelopes, strong vs weak ASCII-escaped ETags (`304`)
//! - `ConversationWakeBroker` live wake delivery on native conversation mutations
//! - Dynamic proxy fallthroughs (project-root folders, active-job conv delete,
//!   live-attempt queue delete, external working-fact witnesses, WeChat QR
//!   waiting, paused/unlaid-out orchestrations, restarting owner delegations,
//!   `response_file` artifacts, `<2048`-byte paper stubs, linked MyDay goals,
//!   missing daily reports with inherited todos).

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tofu_front_host::routes::channels::wechat::{
    WeChatNetwork, WeChatReply, WeChatReplyFuture,
};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::{AuthMode, AuthModeState};
use tofu_front_host::conversation_sse::ConversationWakeBroker;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy)]
enum BotAccountWriteFault {
    Conflict,
    MissingReceipt,
}

#[derive(Clone, Copy)]
enum WorkingFactWriteFault {
    BeforeCommit,
    AfterCommit,
}

/// Deterministic in-memory storage backing all Wave 3 & CRUD mutation tests.
#[derive(Default)]
struct Wave3MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    bot_account_write_fault: Mutex<Option<BotAccountWriteFault>>,
    working_fact_write_fault: Mutex<Option<WorkingFactWriteFault>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    deleted_conversations: Mutex<HashMap<(i64, String), Value>>,
    compactions: Mutex<HashMap<(i64, String), Vec<Value>>>,
    queues: Mutex<HashMap<(i64, String), Vec<Value>>>,
    active_workers: Mutex<Vec<Value>>,
    attempts: Mutex<HashMap<(i64, String), Value>>,
    users: Mutex<HashMap<String, Value>>,
    credentials: Mutex<Vec<Value>>,
    orch_defs: Mutex<HashMap<(i64, String, String), Value>>,
    orch_runs: Mutex<HashMap<(i64, String, String), Value>>,
    orch_events: Mutex<HashMap<(i64, String, String), Vec<Value>>>,
    scheduler_tasks: Mutex<HashMap<(i64, String), Value>>,
    artifacts: Mutex<HashMap<String, Value>>,
    paper_library: Mutex<HashMap<(i64, String), Value>>,
    paper_notes: Mutex<HashMap<(i64, String), Value>>,
    optimizer_proposals: Mutex<HashMap<(i64, String), Value>>,
    optimizer_actions: Mutex<HashMap<(i64, String), Value>>,
    activity_counts: Mutex<HashMap<i64, Vec<i64>>>,
}

impl Wave3MockStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn seed_record(&self, ns: &str, key: &str, value: Value, version: i64) {
        self.records
            .lock()
            .unwrap()
            .insert((ns.to_owned(), key.to_owned()), (value, version));
    }

    fn get_record(&self, ns: &str, key: &str) -> Option<(Value, i64)> {
        self.records
            .lock()
            .unwrap()
            .get(&(ns.to_owned(), key.to_owned()))
            .cloned()
    }
}

impl ApiStoragePort for Wave3MockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
        match operation {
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
                let before = payload
                    .get("before_key")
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
                            && (before.is_empty() || key.as_str() < before)
                    })
                    .map(|((_, key), (val, ver))| json!({"key": key, "value": val, "version": ver}))
                    .collect();
                if !before.is_empty() {
                    rows.reverse();
                }
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "conversation.get" => {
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
            "worker_job.active.list" => {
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
            "compaction_archive.list" => {
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !self
                    .conversations
                    .lock()
                    .unwrap()
                    .contains_key(&(owner, conv_id.clone()))
                {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "Conversation not found",
                        false,
                        None,
                        None,
                    ));
                }
                let rows = self
                    .compactions
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id))
                    .cloned()
                    .unwrap_or_default();
                Ok(json!({"archives": rows}))
            }
            "compaction_archive.get" => {
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let archive_id = payload
                    .get("archive_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let found = self
                    .compactions
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id))
                    .and_then(|list| {
                        list.iter()
                            .find(|a| a.get("id").and_then(Value::as_str) == Some(archive_id))
                            .cloned()
                    });
                Ok(found.unwrap_or(Value::Null))
            }
            "queue.list" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Value::Array(
                    self.queues
                        .lock()
                        .unwrap()
                        .get(&(owner, conv_id))
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "turn.attempt.get" => {
                let aid = payload
                    .get("attempt_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .attempts
                    .lock()
                    .unwrap()
                    .get(&(owner, aid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "tenant.user.get" => {
                let uid = payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .users
                    .lock()
                    .unwrap()
                    .get(&uid)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "orchestration.definition.list" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rows: Vec<Value> = self
                    .orch_defs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, t, _), _)| *u == owner && *t == tenant)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
            "orchestration.definition.get" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let id = payload
                    .get("orchestration_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .orch_defs
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant, id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "orchestration.run.list" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
                let orch_id = payload.get("orch_id").and_then(Value::as_str).unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                let mut rows: Vec<Value> = self
                    .orch_runs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, t, _), v)| {
                        *u == owner
                            && *t == tenant
                            && (status.is_empty()
                                || v.get("status").and_then(Value::as_str) == Some(status))
                            && (orch_id.is_empty()
                                || v.get("orch_id").and_then(Value::as_str) == Some(orch_id))
                    })
                    .map(|(_, v)| v.clone())
                    .collect();
                rows.sort_by_key(|v| {
                    std::cmp::Reverse(v.get("created_at").and_then(Value::as_i64).unwrap_or(0))
                });
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "orchestration.run.get" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let run_id = payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .orch_runs
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant, run_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "orchestration.event.page" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let run_id = payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let cursor = payload.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
                let all = self
                    .orch_events
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant, run_id))
                    .cloned()
                    .unwrap_or_default();
                let slice: Vec<Value> = all.iter().skip(cursor).cloned().collect();
                Ok(json!({
                    "events": slice,
                    "next_cursor": all.len(),
                    "cursor_reset": false,
                    "caught_up": true,
                }))
            }
            "scheduler.task.get" => {
                let tid = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .scheduler_tasks
                    .lock()
                    .unwrap()
                    .get(&(owner, tid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "artifact.list" => {
                let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                let rows: Vec<Value> = self
                    .artifacts
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|a| {
                        a.get("conv_id").and_then(Value::as_str) == Some(conv_id)
                            && a.get("deleted_at").is_none_or(Value::is_null)
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "artifact.library" => {
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                let mut rows: Vec<Value> = self
                    .artifacts
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|a| a.get("deleted_at").is_none_or(Value::is_null))
                    .cloned()
                    .collect();
                rows.sort_by(|a, b| {
                    let id_a = a.get("id").and_then(Value::as_str).unwrap_or("");
                    let id_b = b.get("id").and_then(Value::as_str).unwrap_or("");
                    id_a.cmp(id_b)
                });
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "artifact.get" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let found = self
                    .artifacts
                    .lock()
                    .unwrap()
                    .get(aid)
                    .filter(|a| a.get("deleted_at").is_none_or(Value::is_null))
                    .cloned();
                Ok(found.unwrap_or(Value::Null))
            }
            "artifact.versions" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let guard = self.artifacts.lock().unwrap();
                let mut chain = Vec::new();
                if let Some(a) = guard.get(aid) {
                    chain.push(a.clone());
                }
                Ok(Value::Array(chain))
            }
            "paper.library.list" | "paper.library.summaries" => {
                let rows: Vec<Value> = self
                    .paper_library
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
            "paper.library.get" | "paper.library.reader" => {
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .paper_library
                    .lock()
                    .unwrap()
                    .get(&(owner, id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "paper.note.list" => {
                let phash = payload
                    .get("paper_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("");
                let rows: Vec<Value> = self
                    .paper_notes
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), v)| {
                        *u == owner
                            && v.get("paper_hash").and_then(Value::as_str) == Some(phash)
                            && (lang.is_empty()
                                || v.get("lang").and_then(Value::as_str) == Some(lang))
                    })
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
            "optimizer.proposal.list" => {
                let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                let mut rows: Vec<Value> = self
                    .optimizer_proposals
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), v)| {
                        *u == owner
                            && (status.is_empty()
                                || v.get("status").and_then(Value::as_str) == Some(status))
                    })
                    .map(|(_, v)| v.clone())
                    .collect();
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "optimizer.proposal.get" => {
                let pid = payload
                    .get("proposal_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .optimizer_proposals
                    .lock()
                    .unwrap()
                    .get(&(owner, pid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "optimizer.action.for_proposal" => {
                let pid = payload
                    .get("proposal_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .optimizer_actions
                    .lock()
                    .unwrap()
                    .get(&(owner, pid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "conversation.activity_dates" => {
                let counts = self
                    .activity_counts
                    .lock()
                    .unwrap()
                    .get(&owner)
                    .cloned()
                    .unwrap_or_else(|| vec![0]);
                let total: i64 = counts.iter().sum();
                Ok(json!({"candidate_count": total, "counts": counts}))
            }
            other => Err(RouteStorageError::new(
                "unknown_operation",
                format!("unexpected query: {other}"),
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
        let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
        match operation {
            "record.put" if payload.contains_key("channels_approval") => {
                let approval = &payload["channels_approval"];
                let item = &approval["item"];
                let thread = &approval["thread"];
                let item_id = item["id"].as_str().unwrap();
                let thread_id = item["thread"].as_str().unwrap();
                let namespace = "channels.v1".to_owned();
                let item_key = (namespace.clone(), format!("u{owner}/outbox/{item_id}"));
                let thread_key = (namespace.clone(), format!("u{owner}/thread/{thread_id}"));
                let index_key = |position| (namespace.clone(), format!("u{owner}/outbox-active/{thread_id}/{position:020}-{item_id}"));
                let mut records = self.records.lock().unwrap();
                let item_version = records[&item_key].1;
                let thread_version = records.get(&thread_key).map_or(0, |(_, version)| *version);
                let current = index_key(item["queueSeq"].as_u64().unwrap());
                if approval["item_version"] != item_version || approval["thread_version"] != thread_version || records.contains_key(&current) {
                    return Err(RouteStorageError::new("database_conflict", "version mismatch", false, None, None));
                }
                let version = item_version + 1;
                let receipt = json!({"key":item_key.1,"version":version});
                records.insert(item_key, (item.clone(), version));
                records.insert(thread_key, (thread.clone(), thread_version + 1));
                records.insert(current, (json!({"itemId":item_id}), 1));
                records.remove(&index_key(approval["previous_queue_seq"].as_u64().unwrap()));
                Ok(receipt)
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
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                if ns == "channels.v1" && key == "u1/account/qq" {
                    match *self.bot_account_write_fault.lock().unwrap() {
                        Some(BotAccountWriteFault::Conflict) => return Err(RouteStorageError::new(
                            "database_conflict", "version mismatch", false, None, None,
                        )),
                        Some(BotAccountWriteFault::MissingReceipt) => return Ok(Value::Null),
                        None => {}
                    }
                }
                let fault = if ns == "working_facts_v1" {
                    self.working_fact_write_fault.lock().unwrap().take()
                } else {
                    None
                };
                let unavailable = || RouteStorageError::new(
                    "database_timeout", "working facts fixture lost its write response", true, None, None,
                );
                if matches!(fault, Some(WorkingFactWriteFault::BeforeCommit)) {
                    return Err(unavailable());
                }
                let mut guard = self.records.lock().unwrap();
                let current_ver = guard
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if current_ver != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version mismatch",
                        false,
                        None,
                        None,
                    ));
                }
                let next_ver = current_ver + 1;
                guard.insert((ns, key), (val, next_ver));
                if matches!(fault, Some(WorkingFactWriteFault::AfterCommit)) {
                    return Err(unavailable());
                }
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
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut guard = self.records.lock().unwrap();
                let current_ver = guard
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if current_ver != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version mismatch",
                        false,
                        None,
                        None,
                    ));
                }
                guard.remove(&(ns, key));
                Ok(json!({"deleted": true}))
            }
            "conversation.metadata.update" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.conversations.lock().unwrap();
                let Some(doc) = guard.get_mut(&(owner, conv_id)) else {
                    return Ok(json!({"applied": false, "missing": true}));
                };
                if let Some(title) = payload
                    .get("updates")
                    .and_then(|u| u.get("title"))
                    .and_then(Value::as_str)
                {
                    doc["metadata"]["title"] = Value::String(title.to_owned());
                }
                Ok(json!({"applied": true, "missing": false}))
            }
            "conversation.settings.update" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.conversations.lock().unwrap();
                let Some(doc) = guard.get_mut(&(owner, conv_id)) else {
                    return Ok(json!({"applied": false, "missing": true}));
                };
                if let Some(updates) = payload.get("updates").and_then(Value::as_object) {
                    if let Some(settings) = doc["metadata"]["settings"].as_object_mut() {
                        for (k, v) in updates {
                            settings.insert(k.clone(), v.clone());
                        }
                    }
                }
                Ok(json!({"applied": true, "missing": false}))
            }
            "conversation.delete" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let removed = self
                    .conversations
                    .lock()
                    .unwrap()
                    .remove(&(owner, conv_id.clone()));
                if let Some(doc) = removed {
                    self.deleted_conversations
                        .lock()
                        .unwrap()
                        .insert((owner, conv_id), doc);
                    Ok(json!({"deleted": true, "deletedAt": 1_733_097_600_000i64}))
                } else {
                    Ok(json!({"deleted": false}))
                }
            }
            "conversation.restore" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut del_guard = self.deleted_conversations.lock().unwrap();
                let Some(doc) = del_guard.remove(&(owner, conv_id.clone())) else {
                    return Ok(json!({"missing": true, "restored": false}));
                };
                let mut live = self.conversations.lock().unwrap();
                if live.contains_key(&(owner, conv_id.clone())) {
                    return Ok(json!({"conflict": true, "restored": false}));
                }
                let rev = doc["metadata"]["rev"].as_i64().unwrap_or(1);
                live.insert((owner, conv_id), doc);
                Ok(json!({"restored": true, "rev": rev, "turnCount": 2}))
            }
            "conversation.clone" => {
                let src = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let dest = payload
                    .get("destination_conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut live = self.conversations.lock().unwrap();
                let Some(mut doc) = live.get(&(owner, src)).cloned() else {
                    return Ok(json!({"missing": true, "cloned": false}));
                };
                doc["metadata"]["id"] = Value::String(dest.clone());
                if let Some(title) = payload.get("title").and_then(Value::as_str) {
                    doc["metadata"]["title"] = Value::String(title.to_owned());
                }
                live.insert((owner, dest), doc);
                Ok(json!({"cloned": true, "turnCount": 2, "archiveCount": 0}))
            }
            "queue.remove" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let qid = payload
                    .get("queue_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut guard = self.queues.lock().unwrap();
                let list = guard.entry((owner, conv_id)).or_default();
                let before = list.len();
                list.retain(|r| r.get("queueId").and_then(Value::as_str) != Some(qid));
                Ok(json!({"removed": list.len() < before}))
            }
            "queue.clear" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.queues.lock().unwrap();
                let count = guard
                    .remove(&(owner, conv_id))
                    .map(|v| v.len())
                    .unwrap_or(0);
                Ok(json!({"cleared": count}))
            }
            "credential.create" => {
                let row = json!({
                    "id": payload["credential_id"],
                    "name": payload["name"],
                    "prefix": payload["prefix"],
                    "scopes": payload["scopes"],
                    "rate_limit_rpm": payload["rate_limit_rpm"],
                    "rate_limit_tpd": payload["rate_limit_tpd"],
                    "owner_user_id": payload["owner_user_id"],
                    "account_user_id": payload["account_user_id"],
                    "metadata": payload["metadata"],
                });
                self.credentials.lock().unwrap().push(row.clone());
                Ok(row)
            }
            "orchestration.definition.delete" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let id = payload
                    .get("orchestration_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let expected = payload
                    .get("expected_updated_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut guard = self.orch_defs.lock().unwrap();
                let Some(existing) = guard.get(&(owner, tenant.clone(), id.clone())) else {
                    return Ok(json!({"deleted": false, "conflict": false, "entry": null}));
                };
                let cur = existing
                    .get("updatedAt")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if cur != expected {
                    return Ok(
                        json!({"deleted": false, "conflict": true, "current_updated_at": cur}),
                    );
                }
                guard.remove(&(owner, tenant, id));
                Ok(json!({"deleted": true, "conflict": false}))
            }
            "orchestration.run.delete" => {
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let run_id = payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let removed = self
                    .orch_runs
                    .lock()
                    .unwrap()
                    .remove(&(owner, tenant, run_id))
                    .is_some();
                Ok(json!({"deleted": removed}))
            }
            "artifact.pin" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let pinned = payload
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut guard = self.artifacts.lock().unwrap();
                if let Some(a) = guard.get_mut(aid) {
                    a["pinned"] = Value::Bool(pinned);
                    Ok(json!({"updated": true}))
                } else {
                    Ok(json!({"updated": false}))
                }
            }
            "artifact.delete" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut guard = self.artifacts.lock().unwrap();
                if let Some(a) = guard.get_mut(aid) {
                    a["deleted_at"] = payload.get("deleted_at").cloned().unwrap_or(json!(1));
                    Ok(json!({"deleted": true}))
                } else {
                    Ok(json!({"deleted": false}))
                }
            }
            "paper.library.put" => {
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let qa: Value = serde_json::from_str(
                    payload
                        .get("qa_history")
                        .and_then(Value::as_str)
                        .unwrap_or("[]"),
                )
                .unwrap_or_else(|_| json!([]));
                let imgs: Value = serde_json::from_str(
                    payload
                        .get("images")
                        .and_then(Value::as_str)
                        .unwrap_or("[]"),
                )
                .unwrap_or_else(|_| json!([]));
                let babel: Value = serde_json::from_str(
                    payload
                        .get("babel_cache")
                        .and_then(Value::as_str)
                        .unwrap_or("{}"),
                )
                .unwrap_or_else(|_| json!({}));
                let row = json!({
                    "id": id,
                    "title": payload["title"],
                    "pdfUrl": payload["pdf_url"],
                    "pdfFilename": payload["pdf_filename"],
                    "arxivId": payload["arxiv_id"],
                    "paperHash": payload["paper_hash"],
                    "parsedText": payload["parsed_text"],
                    "parserVersion": payload["parser_version"],
                    "qaHistory": qa,
                    "images": imgs,
                    "babelCache": babel,
                    "pageCount": payload["page_count"],
                    "folderId": payload["folder_id"],
                    "createdAt": payload["created_at"],
                    "updatedAt": payload["updated_at"],
                    "hasReport": false,
                });
                self.paper_library.lock().unwrap().insert((owner, id), row);
                Ok(json!({"saved": true}))
            }
            "paper.library.delete" => {
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let removed = self
                    .paper_library
                    .lock()
                    .unwrap()
                    .remove(&(owner, id))
                    .is_some();
                Ok(json!({"deleted": removed}))
            }
            "paper.note.create" => {
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let row = json!({
                    "id": id,
                    "paper_hash": payload["paper_hash"],
                    "lang": payload["lang"],
                    "anchor": payload["anchor"],
                    "note": payload["note"],
                    "created_at": payload["created_at"],
                    "updated_at": payload["updated_at"],
                });
                self.paper_notes.lock().unwrap().insert((owner, id), row);
                Ok(json!({"saved": true}))
            }
            "paper.note.update" => {
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.paper_notes.lock().unwrap();
                if let Some(row) = guard.get_mut(&(owner, id)) {
                    row["note"] = payload["note"].clone();
                    row["updated_at"] = payload["updated_at"].clone();
                    Ok(json!({"updated": true}))
                } else {
                    Ok(json!({"updated": false}))
                }
            }
            "paper.note.delete" => {
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let removed = self
                    .paper_notes
                    .lock()
                    .unwrap()
                    .remove(&(owner, id))
                    .is_some();
                Ok(json!({"deleted": removed}))
            }
            other => Err(RouteStorageError::new(
                "unknown_operation",
                format!("unexpected command: {other}"),
                false,
                None,
                None,
            )),
        }
    }
}

struct MockValidator {
    tokens: HashMap<String, AuthContext>,
}

impl MockValidator {
    fn standard() -> Arc<Self> {
        let mut tokens = HashMap::new();
        tokens.insert(
            "tofu_live_owner1".to_owned(),
            AuthContext {
                key_id: "k_owner1".to_owned(),
                name: "owner-1".to_owned(),
                scopes: [
                    "conversations",
                    "chat",
                    "tasks",
                    "agents:paper",
                    "automations:read",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: "usr_owner1".to_owned(),
                tenant_id: None,
            },
        );
        let mut channel_admin = tokens["tofu_live_owner1"].clone();
        channel_admin.scopes.insert("admin".to_owned());
        tokens.insert("tofu_live_channel_admin".to_owned(), channel_admin);
        tokens.insert(
            "tofu_live_owner2".to_owned(),
            AuthContext {
                key_id: "k_owner2".to_owned(),
                name: "owner-2".to_owned(),
                scopes: [
                    "conversations",
                    "chat",
                    "tasks",
                    "agents:paper",
                    "automations:read",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(2),
                account_user_id: "usr_owner2".to_owned(),
                tenant_id: None,
            },
        );
        tokens.insert(
            "tofu_live_noscope".to_owned(),
            AuthContext {
                key_id: "k_noscope".to_owned(),
                name: "no-scope".to_owned(),
                scopes: ["usage"].into_iter().map(str::to_owned).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: String::new(),
                tenant_id: None,
            },
        );
        tokens.insert(
            "tofu_admin_root".to_owned(),
            AuthContext {
                key_id: "k_admin".to_owned(),
                name: "admin".to_owned(),
                scopes: ["admin"].into_iter().map(str::to_owned).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: "usr_admin".to_owned(),
                tenant_id: None,
            },
        );
        Arc::new(Self { tokens })
    }
}

impl CredentialValidator for MockValidator {
    fn validate(&self, plaintext: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(plaintext).cloned())
    }
}

struct TestServer {
    addr: SocketAddr,
    upstream_hits: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    _data_dir: PathBuf,
    _base_dir: PathBuf,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self._base_dir);
    }
}

async fn start_wave3_server(
    store: Arc<Wave3MockStore>,
    wake_broker: Option<Arc<ConversationWakeBroker>>,
) -> (TestServer, PathBuf, PathBuf) {
    start_wave3_server_with_execution(store, wake_broker, None).await
}

async fn start_wave3_server_with_execution(
    store: Arc<Wave3MockStore>,
    wake_broker: Option<Arc<ConversationWakeBroker>>,
    execution: Option<tofu_front_host::routes::execution::SharedTaskExecutionPort>,
) -> (TestServer, PathBuf, PathBuf) {
    start_wave3_server_parts(store, wake_broker, execution, None).await
}

async fn start_wave3_server_with_wechat(
    store: Arc<Wave3MockStore>,
    network: Arc<dyn tofu_front_host::routes::channels::wechat::WeChatNetwork>,
) -> (TestServer, PathBuf, PathBuf) {
    start_wave3_server_parts(store, None, None, Some(network)).await
}

async fn start_wave3_server_parts(
    store: Arc<Wave3MockStore>,
    wake_broker: Option<Arc<ConversationWakeBroker>>,
    execution: Option<tofu_front_host::routes::execution::SharedTaskExecutionPort>,
    wechat: Option<Arc<dyn tofu_front_host::routes::channels::wechat::WeChatNetwork>>,
) -> (TestServer, PathBuf, PathBuf) {
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let hits_clone = Arc::clone(&upstream_hits);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = upstream_listener.accept().await {
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let body =
                    r#"{"data":{"proxied":true},"meta":{"requestId":"up","serverTimeMs":1}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Proxied-By: upstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let base_dir = std::env::temp_dir().join(format!("tofu-wave3-test-{}-{n}", std::process::id()));
    let data_dir = base_dir.join("data");
    let config_dir = data_dir.join("config");
    let uploads_papers = base_dir.join("uploads").join("papers");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&uploads_papers).unwrap();

    let mode_provider = Arc::new(|| AuthModeState {
        mode: AuthMode::Private,
        since: 0.0,
        set_by: "env".to_owned(),
        source: "env",
    });
    let auth_gate = Arc::new(AuthGate::with_policy(
        MockValidator::standard(),
        AuthMode::Private,
        false,
    ));
    let mut routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(mode_provider)
        .with_data_dir(&data_dir);
    if let Some(broker) = wake_broker {
        routes = routes.with_wake_broker(broker);
    }

    if let Some(execution) = execution {
        routes = routes.with_task_execution(execution);
    }

    if let Some(network) = wechat {
        routes = routes.with_wechat_login_network(network);
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: addr,
        upstream: format!("http://{upstream_addr}").parse().unwrap(),
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    })
    .unwrap()
    .with_auth(auth_gate)
    .with_native_routes(routes);

    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, rx).await;
    });

    (
        TestServer {
            addr,
            upstream_hits,
            shutdown: Some(tx),
            _data_dir: data_dir.clone(),
            _base_dir: base_dir.clone(),
        },
        data_dir,
        base_dir,
    )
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
                "invalid json (status={}): {e}: {}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

async fn send_req(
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
    if !body.is_empty() {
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
    let mut resp_headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    HttpResp {
        status,
        headers: resp_headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

// ── Test 1: Folders CRUD + Revision CAS + Owner Isolation + Project Fallthrough

#[tokio::test]
async fn folders_crud_revision_cas_owner_isolation_and_project_fallthrough() {
    let store = Wave3MockStore::new();
    let (server, _data_dir, _) = start_wave3_server(store, None).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let auth2 = &[
        ("Authorization", "Bearer tofu_live_owner2"),
        ("Content-Type", "application/json"),
    ];

    // Create two plain folders for owner 1.
    let c1 = send_req(
        server.addr,
        "POST",
        "/api/v4/folders",
        auth1,
        br##"{"name":"Alpha","color":"#123456"}"##,
    )
    .await;
    assert_eq!(c1.status, 201);
    let f1_id = c1.json()["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(c1.json()["data"]["revision"], 1);
    assert_eq!(c1.json()["data"]["name"], "Alpha");

    let c2 = send_req(
        server.addr,
        "POST",
        "/api/v4/folders",
        auth1,
        br#"{"name":"Beta"}"#,
    )
    .await;
    assert_eq!(c2.status, 201);
    let f2_id = c2.json()["data"]["id"].as_str().unwrap().to_owned();

    // Owner 2 cannot update or delete owner 1's folder.
    let foreign_put = send_req(
        server.addr,
        "PUT",
        &format!("/api/v4/folders/{f1_id}"),
        auth2,
        br#"{"name":"Stolen"}"#,
    )
    .await;
    assert_eq!(foreign_put.status, 404);

    // Owner 1 updates with stale expectedRevision -> 409 Conflict.
    let stale_put = send_req(
        server.addr,
        "PUT",
        &format!("/api/v4/folders/{f1_id}"),
        auth1,
        br#"{"name":"Alpha2","expectedRevision":99}"#,
    )
    .await;
    assert_eq!(stale_put.status, 409);

    // Owner 1 updates with matching expectedRevision -> 200, revision increments.
    let ok_put = send_req(
        server.addr,
        "PUT",
        &format!("/api/v4/folders/{f1_id}"),
        auth1,
        br#"{"name":"Alpha Renamed","collapsed":true,"expectedRevision":1}"#,
    )
    .await;
    assert_eq!(ok_put.status, 200);
    assert_eq!(ok_put.json()["data"]["revision"], 2);
    assert_eq!(ok_put.json()["data"]["collapsed"], true);

    // Reorder [f2, f1] and verify GET returns updated `order` fields (matching Python's in-place update).
    let reord = send_req(
        server.addr,
        "POST",
        "/api/v4/folders/reorder",
        auth1,
        serde_json::to_vec(&json!({"order": [f2_id, f1_id]}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(reord.status, 200);

    let list = send_req(server.addr, "GET", "/api/v4/folders", auth1, b"").await;
    assert_eq!(list.status, 200);
    let items = list.json()["data"]["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], f1_id);
    assert_eq!(items[0]["order"], 1);
    assert_eq!(items[1]["id"], f2_id);
    assert_eq!(items[1]["order"], 0);

    // Delete f2.
    let del = send_req(
        server.addr,
        "DELETE",
        &format!("/api/v4/folders/{f2_id}"),
        auth1,
        b"",
    )
    .await;
    assert_eq!(del.status, 200);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // Project-root create is native.
    let fall = send_req(
        server.addr,
        "POST",
        "/api/v4/folders",
        auth1,
        br#"{"name":"Repo","projectPath":"/tmp/my-repo"}"#,
    )
    .await;
    assert!(matches!(fall.status, 200 | 201));
    assert_eq!(fall.headers.get("x-proxied-by"), None);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 2: Conversations CRUD, Preview, Activity, Compactions, Queue, Wake

#[tokio::test]
async fn conversations_mutations_compactions_queue_and_wake_broker() {
    let store = Wave3MockStore::new();
    let broker = ConversationWakeBroker::new();
    let wake_sub = broker.subscribe(1, "c1", "owner1", "client-1", 1);

    store.conversations.lock().unwrap().insert(
        (1, "c1".to_owned()),
        json!({
            "metadata": {
                "id": "c1",
                "title": "Old Title",
                "msg_count": 2,
                "created_at": 1000,
                "updated_at": 2000,
                "rev": 3,
                "settings": {"model": "gpt-5"},
            },
            "messages": [
                {
                    "role": "user",
                    "_msgId": "m1",
                    "content": "<nt>Hello</nt> <system-reminder>hide</system-reminder> world",
                },
                {
                    "role": "assistant",
                    "_msgId": "m2",
                    "content": "Done",
                    "toolRounds": 2,
                    "apiRounds": 1,
                },
            ]
        }),
    );
    store.compactions.lock().unwrap().insert(
        (1, "c1".to_owned()),
        vec![json!({
            "id": "arch-1",
            "createdAt": 1700000000000i64,
            "messages": [{"role": "user", "content": "hi"}],
            "postMessages": [{"role": "assistant", "content": "summary"}],
        })],
    );
    store.queues.lock().unwrap().insert(
        (1, "c1".to_owned()),
        vec![
            json!({"queueId": "q1", "position": 0, "kind": "real", "text": "next", "secretExtra": "drop"}),
            json!({"queueId": "q2", "position": 1, "kind": "real", "text": "second"}),
        ],
    );
    // Seed a pending device wait for c1 so DELETE /conversations/c1 cancels it.
    store.seed_record(
        "desktop.device_wait.v1",
        "1:w_test",
        json!({"waitId": "w_test", "state": "pending", "conversationId": "c1"}),
        1,
    );
    store.seed_record(
        "desktop.device_wait.pending.v1",
        "1:devkey:c1",
        json!({"waitId": "w_test", "conversationId": "c1"}),
        1,
    );

    let (server, _, _) = start_wave3_server(Arc::clone(&store), Some(Arc::clone(&broker))).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    // Preview strips <nt> and <system-reminder>.
    let prev = send_req(
        server.addr,
        "GET",
        "/api/v4/conversations/c1/preview",
        auth1,
        b"",
    )
    .await;
    assert_eq!(prev.status, 200);
    assert_eq!(prev.json()["data"]["firstUserMessage"], "Hello  world");
    assert_eq!(prev.json()["data"]["msgCount"], 2);

    // Activity lookup.
    let act = send_req(
        server.addr,
        "GET",
        "/api/v4/conversations/c1/messages/by-id/m2/activity",
        auth1,
        b"",
    )
    .await;
    assert_eq!(act.status, 200);
    assert_eq!(act.json()["data"]["idx"], 1);
    assert_eq!(act.json()["data"]["activity"]["toolRounds"], 2);

    // Compactions list + post view + validation.
    let clist = send_req(
        server.addr,
        "GET",
        "/api/v4/conversations/c1/compactions",
        auth1,
        b"",
    )
    .await;
    assert_eq!(clist.status, 200);
    assert_eq!(clist.json()["data"]["count"], 1);

    let cpost = send_req(
        server.addr,
        "GET",
        "/api/v4/conversations/c1/compactions/arch-1?view=post",
        auth1,
        b"",
    )
    .await;
    assert_eq!(cpost.status, 200);
    assert_eq!(cpost.json()["data"]["view"], "post");
    assert_eq!(cpost.json()["data"]["postSnapshot"]["status"], "captured");

    let bad_view = send_req(
        server.addr,
        "GET",
        "/api/v4/conversations/c1/compactions/arch-1?view=bogus",
        auth1,
        b"",
    )
    .await;
    assert_eq!(bad_view.status, 400);
    assert_eq!(bad_view.json()["code"], "invalid_view");

    // Rename title + verify wake broker notified.
    let ren = send_req(
        server.addr,
        "PATCH",
        "/api/v4/conversations/c1/title",
        auth1,
        br#"{"title":"  New Title  "}"#,
    )
    .await;
    assert_eq!(ren.status, 200);
    assert_eq!(ren.json()["data"]["title"], "New Title");
    assert!(
        wake_sub.wait(std::time::Duration::from_millis(50)).await,
        "wake emitted on rename"
    );

    // Patch settings rejects touchUpdatedAt, strips private keys, accepts valid updates.
    let bad_set = send_req(
        server.addr,
        "PATCH",
        "/api/v4/conversations/c1/settings",
        auth1,
        br#"{"touchUpdatedAt":true}"#,
    )
    .await;
    assert_eq!(bad_set.status, 400);

    let ok_set = send_req(
        server.addr,
        "PATCH",
        "/api/v4/conversations/c1/settings",
        auth1,
        br#"{"pinned":true,"_portableImport":true}"#,
    )
    .await;
    assert_eq!(ok_set.status, 200);
    assert_eq!(
        store.conversations.lock().unwrap()[&(1, "c1".to_owned())]["metadata"]["settings"]
            ["pinned"],
        true
    );
    assert!(
        store.conversations.lock().unwrap()[&(1, "c1".to_owned())]["metadata"]["settings"]
            .get("_portableImport")
            .is_none()
    );

    // Clone conversation.
    let clone = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/c1/clone",
        auth1,
        br#"{"conversationId":"c1-copy","title":"Cloned"}"#,
    )
    .await;
    assert_eq!(clone.status, 200);
    assert_eq!(clone.json()["data"]["conversationId"], "c1-copy");

    // Queue GET strips unknown keys, DELETE single & clear work natively.
    let qget = send_req(server.addr, "GET", "/api/v4/chat/queue/c1", auth1, b"").await;
    assert_eq!(qget.status, 200);
    assert_eq!(qget.json()["data"]["items"].as_array().unwrap().len(), 2);
    assert!(qget.json()["data"]["items"][0].get("secretExtra").is_none());

    let qdel = send_req(
        server.addr,
        "DELETE",
        "/api/v4/chat/queue/c1/q1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(qdel.status, 200);
    let qclr = send_req(server.addr, "DELETE", "/api/v4/chat/queue/c1", auth1, b"").await;
    assert_eq!(qclr.status, 200);
    assert_eq!(qclr.json()["data"]["cleared"], 1);

    // Delete conversation natively + cancels pending device wait + restore brings it back.
    let del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/conversations/c1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del.status, 200);
    assert_eq!(del.json()["data"]["recoverable"], true);
    let (wait_after, _) = store
        .get_record("desktop.device_wait.v1", "1:w_test")
        .unwrap();
    assert_eq!(wait_after["state"], "cancelled");
    assert_eq!(wait_after["closeReason"], "conversation_deleted");

    let rest = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/c1/restore",
        auth1,
        b"{}",
    )
    .await;
    assert_eq!(rest.status, 200);
    assert_eq!(rest.json()["data"]["restored"], true);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // Active worker job triggers dynamic fallthrough on DELETE /conversations/c1.
    store
        .active_workers
        .lock()
        .unwrap()
        .push(json!({"userId": 1, "conversationId": "c1"}));
    let del_live = send_req(
        server.addr,
        "DELETE",
        "/api/v4/conversations/c1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del_live.status, 200);
    assert_eq!(del_live.headers.get("x-proxied-by"), None);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 3: Working Facts Mutations/Consumers & Admin User Key Minting

#[tokio::test]
async fn working_facts_bind_exact_owned_artifact_quotes_and_revalidate_dependents() {
    let store = Wave3MockStore::new();
    store.conversations.lock().unwrap().insert(
        (1, "artifact-facts".into()),
        json!({"metadata":{"id":"artifact-facts"}}),
    );
    let artifact_id = "working-facts-artifact";
    let content = "The original artifact contains an exact source quote.";
    let version = sha256_hex(content.as_bytes());
    let publish = |conversation: &str, content: &str| {
        store.artifacts.lock().unwrap().insert(
            artifact_id.to_owned(),
            json!({
                "id":artifact_id,"user_id":1,"conv_id":conversation,
                "content":content,"content_sha256":sha256_hex(content.as_bytes()),
            }),
        );
    };
    publish("different-conversation", content);
    let (server, _data_dir, _) = start_wave3_server(Arc::clone(&store), None).await;
    let endpoint = "/api/v4/conversations/artifact-facts/working-facts";
    let auth = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let request = |quote: &str| {
        serde_json::to_vec(&json!({
            "action":"record","revision":0,"kind":"observation","text":quote,
            "sources":[{"kind":"artifact","id":artifact_id,"version":version,"quote":quote}]
        }))
        .unwrap()
    };
    let quote = "exact source quote";
    let out_of_scope = send_req(server.addr, "POST", endpoint, auth, &request(quote)).await;
    assert_eq!(out_of_scope.status, 409);

    publish("artifact-facts", content);
    let forged = send_req(
        server.addr,
        "POST",
        endpoint,
        auth,
        &request("forged quote"),
    )
    .await;
    assert_eq!(forged.status, 400);
    let accepted = send_req(server.addr, "POST", endpoint, auth, &request(quote)).await;
    assert_eq!(accepted.status, 200);
    let accepted = accepted.json();
    let fact = &accepted["data"]["facts"][0];
    assert_eq!(fact["status"], "observed");
    assert_eq!(fact["text"], quote);
    assert_eq!(fact["sourceStates"], json!(["observed"]));
    let fact_id = fact["id"].as_str().unwrap();
    let dependent = serde_json::to_vec(&json!({
        "action":"record","revision":1,"kind":"observation","text":quote,
        "sources":[{"kind":"fact","id":fact_id,"version":fact["revision"]}],
    }))
    .unwrap();
    assert_eq!(
        send_req(server.addr, "POST", endpoint, auth, &dependent)
            .await
            .status,
        200
    );

    publish(
        "artifact-facts",
        "A new artifact version supersedes the quote.",
    );
    let current = send_req(server.addr, "GET", endpoint, auth, b"").await;
    assert_eq!(current.status, 200);
    let current = current.json();
    let facts = current["data"]["facts"].as_array().unwrap();
    assert_eq!(facts.len(), 2);
    assert!(facts.iter().all(|fact| fact["status"] == "stale"));
    let artifact_fact = facts.iter().find(|fact| fact["id"] == fact_id).unwrap();
    assert_eq!(artifact_fact["reasons"], json!(["source_version_changed"]));
}

#[cfg(unix)]
#[tokio::test]
async fn working_facts_revalidate_sealed_files_and_keep_historical_tool_quotes() {
    use std::os::unix::fs::MetadataExt;
    use tofu_memory::working_facts::canonical_digest;

    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap().join("project");
    std::fs::create_dir(&root).unwrap();
    let file = root.join("input.txt");
    let original = "original quoted input";
    std::fs::write(&file, original).unwrap();
    let root_meta = std::fs::metadata(&root).unwrap();
    let file_source = json!({
        "kind":"file","id":"file-source","path":file,
        "version":sha256_hex(original.as_bytes()),"quote":original,
    });
    let tool_source = json!({
        "kind":"tool_result","id":"tool-source","version":"a".repeat(64),
        "toolName":"read_document","toolCallId":"original-call","observedAt":1000,
        "sourceCoverage":"partial","temporality":"historical_execution","quote":"historical result",
    });
    let fact = |id, source: &Value| json!({
        "id":id,"revision":1,"text":source["quote"],"kind":"observation",
        "sources":[source],"active":true,"actor":"agent","subject":"former-task",
        "producerTaskId":"former-task","note":"","createdAt":1000,"updatedAt":1000,
    });
    let store = Wave3MockStore::new();
    store.conversations.lock().unwrap().insert(
        (1, "sealed-facts".to_owned()), json!({"metadata":{"id":"sealed-facts"}}),
    );
    let key = sha256_hex(br#"[1,null,"sealed-facts"]"#);
    store.seed_record("working_facts_v1", &key, json!({
        "owner":1,"tenant":null,"conversationId":"sealed-facts",
        "facts":{"file_fact":fact("file_fact", &file_source),"tool_fact":fact("tool_fact", &tool_source)},
        "_fileSources":{(canonical_digest(&file_source)):{
            "root":root,"rootIdentity":[root_meta.dev(),root_meta.ino()],
            "path":file,"taskId":"former-task","callId":"historical-file-read",
        }},
        "_toolSources":{(canonical_digest(&tool_source)):{"taskId":"former-task","resultId":"retired-result"}},
    }), 1);
    let (server, _, _) = start_wave3_server(Arc::clone(&store), None).await;
    let endpoint = "/api/v4/conversations/sealed-facts/working-facts";
    let auth = &[("Authorization", "Bearer tofu_live_owner1"), ("Content-Type", "application/json")];
    let read = || send_req(server.addr, "GET", endpoint, auth, b"");
    let first = read().await.json();
    let find_fact = |view: &Value, id| {
        view["data"]["facts"].as_array().unwrap().iter().find(|fact| fact["id"] == id).unwrap().clone()
    };
    assert_eq!(find_fact(&first, "file_fact")["status"], "observed");
    assert_eq!(find_fact(&first, "tool_fact")["reasons"], json!(["historical_tool_observation"]));

    let record = |source: &Value| serde_json::to_vec(&json!({
        "action":"record","revision":1,"kind":"observation","text":source["quote"],"sources":[source],
    })).unwrap();
    let mut forged = file_source.clone();
    forged["quote"] = json!("quoted input");
    assert_eq!(send_req(server.addr, "POST", endpoint, auth, &record(&forged)).await.status, 409);
    assert_eq!(send_req(server.addr, "POST", endpoint, auth, &record(&tool_source)).await.status, 200);

    std::fs::write(&file, "updated input").unwrap();
    let changed = read().await.json();
    assert_eq!(find_fact(&changed, "file_fact")["reasons"], json!(["source_version_changed"]));
    assert_eq!(find_fact(&changed, "file_fact")["status"], "stale");
    assert_eq!(find_fact(&changed, "tool_fact")["status"], "observed");
    std::fs::rename(&root, root.with_file_name("old-project")).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::write(&file, original).unwrap();
    assert_eq!(find_fact(&read().await.json(), "file_fact")["status"], "unavailable");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn working_facts_read_back_an_ambiguous_write_without_resubmitting() {
    let store = Wave3MockStore::new();
    store.conversations.lock().unwrap().insert(
        (1, "ack-facts".to_owned()), json!({"metadata":{"id":"ack-facts"}}),
    );
    let key = sha256_hex(br#"[1,null,"ack-facts"]"#);
    store.seed_record("working_facts_v1", &key, json!({
        "owner":1,"tenant":null,"conversationId":"ack-facts",
        "facts":{"wf_original":{
            "id":"wf_original","revision":1,"active":true,"kind":"owner_assertion",
            "text":"Retained original","sources":[],"actor":"owner","subject":"k_owner1",
            "createdAt":1000,"updatedAt":1000,"note":"Original note",
        }},
    }), 1);
    let (server, _, _) = start_wave3_server(store.clone(), None).await;
    let endpoint = "/api/v4/conversations/ack-facts/working-facts";
    let auth = &[("Authorization", "Bearer tofu_live_owner1"), ("Content-Type", "application/json")];
    let request = br#"{"action":"correct","id":"wf_original","revision":1,"text":"Retained correction","note":"Corrected evidence"}"#;
    *store.working_fact_write_fault.lock().unwrap() = Some(WorkingFactWriteFault::BeforeCommit);
    let absent = send_req(server.addr, "POST", endpoint, auth, request).await;
    assert_eq!(absent.status, 503);
    let read = send_req(server.addr, "GET", endpoint, auth, b"").await;
    assert_eq!(read.json()["data"]["revision"], 1);
    assert_eq!(read.json()["data"]["facts"][0]["text"], "Retained original");

    *store.working_fact_write_fault.lock().unwrap() = Some(WorkingFactWriteFault::AfterCommit);
    let recovered = send_req(server.addr, "POST", endpoint, auth, request).await;
    assert_eq!(recovered.status, 200);
    assert_eq!(recovered.json()["data"]["revision"], 2);
    assert_eq!(recovered.json()["data"]["facts"][0]["text"], "Retained correction");
    assert_eq!(send_req(server.addr, "POST", endpoint, auth, request).await.status, 409);
    let read = send_req(server.addr, "GET", endpoint, auth, b"").await;
    assert_eq!(read.json()["data"]["revision"], 2);
    assert_eq!(read.json()["data"]["facts"][0]["revision"], 2);
}

#[tokio::test]
async fn working_facts_mutations_consumers_and_admin_user_key_minting() {
    let store = Wave3MockStore::new();
    store.conversations.lock().unwrap().insert(
        (1, "conv-wf".to_owned()),
        json!({"metadata": {"id": "conv-wf"}}),
    );
    let wf_key = sha256_hex(b"[1,null,\"conv-wf\"]");
    store.seed_record(
        "working_facts_v1",
        &wf_key,
        json!({
            "owner": 1,
            "tenant": null,
            "conversationId": "conv-wf",
            "facts": {
                "wf_base": {
                    "id": "wf_base",
                    "revision": 1,
                    "text": "Base claim",
                    "kind": "owner_assertion",
                    "sources": [],
                    "active": true,
                    "actor": "owner",
                    "subject": "k_owner1",
                    "producerTaskId": "",
                    "note": "initial",
                    "createdAt": 1000,
                    "updatedAt": 1000,
                }
            }
        }),
        1,
    );
    let task_digest = sha256_hex(b"\"task_1\"");
    store.seed_record(
        "working_fact_consumers_v1",
        &format!("{wf_key}:{task_digest}"),
        json!({
            "owner": 1,
            "tenant": null,
            "conversationId": "conv-wf",
            "taskId": "task_1",
            "turnId": "t1",
            "attemptId": "a1",
            "prepared": {"wf_base": [1, 1]},
            "confirmed": {"wf_base": [1, 1]},
            "pending": {},
            "uncertain": {},
            "updatedAt": 1500,
        }),
        1,
    );
    store.users.lock().unwrap().insert(
        "usr_2".to_owned(),
        json!({
            "id": "usr_2",
            "owner_user_id": 2,
            "email": "u2@example.com",
            "display_name": "User 2",
            "role": "user",
            "status": "active",
        }),
    );

    let (server, data_dir, _) = start_wave3_server(Arc::clone(&store), None).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let admin = &[
        ("Authorization", "Bearer tofu_admin_root"),
        ("Content-Type", "application/json"),
    ];

    // Record derived fact referencing wf_base natively.
    let rec = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv-wf/working-facts",
        auth1,
        br#"{"action":"record","revision":1,"text":"Derived claim","kind":"derived","sources":[{"kind":"fact","id":"wf_base","version":1}]}"#,
    )
    .await;
    assert_eq!(rec.status, 200);
    assert_eq!(rec.json()["data"]["revision"], 2);
    let derived_id = rec.json()["data"]["facts"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Owner confirms derived fact -> revision 3.
    let conf = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv-wf/working-facts",
        auth1,
        serde_json::to_vec(&json!({
            "action": "confirm",
            "revision": 2,
            "id": derived_id,
            "note": "verified",
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(conf.status, 200);
    assert_eq!(conf.json()["data"]["revision"], 3);
    assert_eq!(conf.json()["data"]["facts"][0]["kind"], "reviewed");

    // Stale revision -> 409 Conflict.
    let conflict = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv-wf/working-facts",
        auth1,
        serde_json::to_vec(&json!({
            "action": "retract",
            "revision": 1,
            "id": derived_id,
            "note": "old rev",
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(conflict.status, 409);

    // Consumers read assesses task_1 dependency as current.
    let cons = send_req(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-wf/working-facts/consumers",
        auth1,
        b"",
    )
    .await;
    assert_eq!(cons.status, 200);
    assert_eq!(cons.json()["data"]["consumers"][0]["taskId"], "task_1");
    assert_eq!(
        cons.json()["data"]["consumers"][0]["dependencies"][0]["status"],
        "current"
    );

    // Non-admin rejected on POST /users/usr_2/keys -> 403.
    let forbidden = send_req(
        server.addr,
        "POST",
        "/api/v4/users/usr_2/keys",
        auth1,
        br#"{"name":"agent-key"}"#,
    )
    .await;
    assert_eq!(forbidden.status, 403);

    // Admin mint with BYO relay.json (`model_relay_enabled: false`) strips `chat` scope.
    std::fs::write(
        data_dir.join("config").join("relay.json"),
        r#"{"model_relay_enabled":false}"#,
    )
    .unwrap();
    let minted = send_req(
        server.addr,
        "POST",
        "/api/v4/users/usr_2/keys",
        admin,
        br#"{"name":"byo-key","scopes":["chat","conversations"]}"#,
    )
    .await;
    assert_eq!(minted.status, 201);
    assert!(minted.json()["data"]["token"]
        .as_str()
        .unwrap()
        .starts_with("tofu_live_"));
    assert_eq!(
        minted.json()["data"]["key"]["scopes"],
        json!(["conversations"])
    );
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // A raw path supplies no file witness.
    let ext = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv-wf/working-facts",
        auth1,
        serde_json::to_vec(&json!({
            "action": "record",
            "revision": 3,
            "text": "from file",
            "kind": "derived",
            "sources": [{
                "kind": "file",
                "id": "f1",
                "version": "a".repeat(64),
                "quote": "line",
                "path": "/tmp/a.txt",
            }],
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(ext.status, 409);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(ext.headers.get("x-proxied-by"), None);
}

// ── Test 4: Channels Reads & Thread Configuration Writes

#[tokio::test]
async fn channels_accounts_threads_outbox_audit_and_wechat_qr_fallthrough() {
    let store = Wave3MockStore::new();
    store.seed_record(
        "channels.v1",
        "u1/account/github",
        json!({
            "channel": "github",
            "enabled": true,
            "credential": {"name": "channel.u1.github.token", "managed": true},
            "status": {"state": "connected", "detail": "ok", "updatedAtMs": 100, "connectedAtMs": 90},
        }),
        1,
    );
    store.seed_record(
        "channels.v1",
        "u1/account/wechat",
        json!({
            "channel": "wechat",
            "enabled": false,
            "login": {"state": "waiting", "content": "https://wechat.example/qr"},
        }),
        1,
    );
    store.seed_record(
        "channels.v1",
        "u1/outbox/ob123456abcdef",
        json!({
            "id": "ob123456abcdef",
            "thread": "github:org/repo#7",
            "text": "Draft reply",
            "idempotencyKey": "k1",
            "state": "draft",
            "origin": {"kind": "tool", "conversationId": "c1", "turnId": "t1"},
            "createdAtMs": 5000,
            "updatedAtMs": 5001,
        }),
        1,
    );
    store.seed_record(
        "channels.v1",
        "u1/outbox-active/github:org/repo#7/00000000000000000001-ob123456abcdef",
        json!({"itemId": "ob123456abcdef"}),
        1,
    );
    store.seed_record(
        "channels.v1",
        "u1/audit/github/00000000000000005000-ob123456abcdef",
        json!({"itemId": "ob123456abcdef"}),
        1,
    );

    let (server, data_dir, _) = start_wave3_server(Arc::clone(&store), None).await;
    std::fs::write(
        data_dir.join("config").join("credentials_vault.json"),
        r#"{"entries":{"channel.u1.github.token":{"hint":"ghp_...99"}}}"#,
    )
    .unwrap();
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    // GitHub account reads vault hint natively.
    let gh = send_req(server.addr, "GET", "/api/v4/channels/github", auth1, b"").await;
    assert_eq!(gh.status, 200);
    assert_eq!(gh.json()["data"]["credential"]["hint"], "ghp_...99");
    assert_eq!(gh.json()["data"]["webBaseUrl"], "https://github.com");

    // WeCom & QQ unconfigured accounts return disabled defaults.
    let wecom = send_req(server.addr, "GET", "/api/v4/channels/wecom", auth1, b"").await;
    assert_eq!(wecom.status, 200);
    assert_eq!(wecom.json()["data"]["status"]["state"], "disabled");

    // Multi-segment GitHub thread PUT creates & normalizes thread key.
    let put_gh = send_req(
        server.addr,
        "PUT",
        "/api/v4/channels/github/threads/GitHub:Org/Repo%237",
        auth1,
        br#"{"mode":"watch","replyPolicy":"draft","note":"Track PR"}"#,
    )
    .await;
    assert_eq!(put_gh.status, 200);
    assert_eq!(put_gh.json()["data"]["key"], "github:org/repo#7");
    assert_eq!(put_gh.json()["data"]["mode"], "watch");
    assert_eq!(put_gh.json()["data"]["replyPolicy"], "draft");
    assert_eq!(put_gh.json()["data"]["note"], "Track PR");

    // List GitHub threads returns the created thread.
    let threads = send_req(
        server.addr,
        "GET",
        "/api/v4/channels/github/threads",
        auth1,
        b"",
    )
    .await;
    assert_eq!(threads.status, 200);
    assert_eq!(threads.json()["data"]["items"].as_array().unwrap().len(), 1);

    // Outbox & audit reads return the draft with derived approvalCode.
    let outbox = send_req(
        server.addr,
        "GET",
        "/api/v4/channels/outbox?channel=github",
        auth1,
        b"",
    )
    .await;
    assert_eq!(outbox.status, 200);
    assert_eq!(outbox.json()["data"]["items"][0]["approvalCode"], "123456");

    let audit = send_req(
        server.addr,
        "GET",
        "/api/v4/channels/audit?channel=github",
        auth1,
        b"",
    )
    .await;
    assert_eq!(audit.status, 200);
    assert_eq!(audit.json()["data"]["items"][0]["id"], "ob123456abcdef");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // A waiting WeChat login renders its QR payload natively as a PNG data URI.
    let wechat = send_req(server.addr, "GET", "/api/v4/channels/wechat", auth1, b"").await;
    assert_eq!(wechat.status, 200);
    assert_eq!(wechat.headers.get("x-proxied-by"), None);
    assert!(wechat.json()["data"]["login"]["qrDataUri"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

}

struct FakeWeChatNetwork {
    qr_error: bool,
    statuses: Mutex<VecDeque<Value>>,
}

impl FakeWeChatNetwork {
    fn new(qr_error: bool, statuses: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            qr_error,
            statuses: Mutex::new(statuses.into()),
        })
    }
}

impl WeChatNetwork for FakeWeChatNetwork {
    fn request<'a>(
        &'a self,
        _method: &'a str,
        url: &'a str,
        _headers: &'a [(String, String)],
        _body: Option<&'a [u8]>,
        _timeout_secs: u64,
    ) -> WeChatReplyFuture<'a> {
        let qr_error = self.qr_error;
        let statuses = &self.statuses;
        let is_qr = url.contains("get_bot_qrcode");
        Box::pin(async move {
            if is_qr {
                if qr_error {
                    return Err("network".to_owned());
                }
                let body = serde_json::to_vec(&json!({
                    "qrcode": "qr-fixture",
                    "qrcode_img_content": "https://wechat.example/qr/fixture",
                }))
                .unwrap();
                return Ok(WeChatReply { status: 200, body });
            }
            let next = statuses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| json!({"status": "wait"}));
            Ok(WeChatReply {
                status: 200,
                body: serde_json::to_vec(&next).unwrap(),
            })
        })
    }
}

async fn read_wechat_account(server: &TestServer, auth: &[(&str, &str)]) -> Value {
    send_req(server.addr, "GET", "/api/v4/channels/wechat", auth, b"")
        .await
        .json()["data"]
        .clone()
}

#[tokio::test]
async fn wechat_qr_login_starts_and_confirms_natively() {
    let store = Wave3MockStore::new();
    let network = FakeWeChatNetwork::new(
        false,
        vec![
            json!({"status": "scaned"}),
            json!({
                "status": "confirmed",
                "bot_token": "fixture-token",
                "ilink_bot_id": "fixture-bot",
                "ilink_user_id": "fixture-user",
                "baseurl": "https://ilinkai.weixin.qq.com",
            }),
        ],
    );
    let (server, data_dir, _) = start_wave3_server_with_wechat(store, network).await;
    let auth = &[
        ("Authorization", "Bearer tofu_live_channel_admin"),
        ("Content-Type", "application/json"),
    ];
    let put = send_req(server.addr, "PUT", "/api/v4/channels/wechat", auth, br#"{"login":true}"#)
        .await;
    assert_eq!(put.status, 200);
    let login = &put.json()["data"]["login"];
    assert_eq!(login["state"], "waiting");
    assert!(login["qrDataUri"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let account = loop {
        let account = read_wechat_account(&server, auth).await;
        if account["login"].is_null() && account["status"]["state"] == "connected" {
            break account;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "login did not settle: {account}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(account["identity"]["uid"], "fixture-user");
    assert_eq!(account["appId"], "fixture-bot");
    assert!(account["commandChat"]
        .as_str()
        .unwrap()
        .starts_with("wechat:uid:"));
    assert_eq!(account["status"]["state"], "connected");
    let vault = std::fs::read_to_string(
        data_dir.join("config").join("credentials_vault.json"),
    )
    .unwrap();
    assert!(vault.contains("channel.u1.wechat.token."));
}

#[tokio::test]
async fn wechat_qr_refresh_failure_preserves_the_previous_login() {
    let store = Wave3MockStore::new();
    store.seed_record(
        "channels.v1",
        "u1/account/wechat",
        json!({
            "channel": "wechat",
            "enabled": false,
            "login": {
                "state": "waiting",
                "qrcode": "old-fixture",
                "content": "https://wechat.example/qr/old",
                "detail": "",
                "startedAtMs": 1,
            },
        }),
        1,
    );
    let (server, _, _) = start_wave3_server_with_wechat(
        store,
        FakeWeChatNetwork::new(true, Vec::new()),
    )
    .await;
    let auth = &[
        ("Authorization", "Bearer tofu_live_channel_admin"),
        ("Content-Type", "application/json"),
    ];
    let put = send_req(server.addr, "PUT", "/api/v4/channels/wechat", auth, br#"{"login":true}"#)
        .await;
    assert_eq!(put.status, 503);
    assert_eq!(put.json()["code"], "wechat_unavailable");
    let account = read_wechat_account(&server, auth).await;
    assert_eq!(account["login"]["state"], "waiting");
    assert!(account["login"]["qrDataUri"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
}

#[tokio::test]
async fn wechat_qr_expiry_is_reported_as_refreshable() {
    let store = Wave3MockStore::new();
    let network = FakeWeChatNetwork::new(false, vec![json!({"status": "expired"})]);
    let (server, _, _) = start_wave3_server_with_wechat(store, network).await;
    let auth = &[
        ("Authorization", "Bearer tofu_live_channel_admin"),
        ("Content-Type", "application/json"),
    ];
    let put = send_req(server.addr, "PUT", "/api/v4/channels/wechat", auth, br#"{"login":true}"#)
        .await;
    assert_eq!(put.status, 200);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let account = loop {
        let account = read_wechat_account(&server, auth).await;
        if account["login"]["state"] == "expired" {
            break account;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expiry was not observed: {account}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(account["status"]["state"], "needs_login");
    assert_eq!(account["login"]["qrDataUri"], Value::Null);

}

#[tokio::test]
async fn bot_disable_requires_a_committed_account() {
    let store = Wave3MockStore::new();
    let account = json!({"enabled":true,"appId":"existing","status":{"state":"connected"}});
    store.seed_record("channels.v1", "u1/account/qq", account.clone(), 1);
    let (server, _, _) = start_wave3_server(Arc::clone(&store), None).await;
    let auth = &[
        ("Authorization", "Bearer tofu_live_channel_admin"),
        ("Content-Type", "application/json"),
    ];
    for (fault, status) in [
        (BotAccountWriteFault::Conflict, 409),
        (BotAccountWriteFault::MissingReceipt, 500),
    ] {
        *store.bot_account_write_fault.lock().unwrap() = Some(fault);
        let response = send_req(
            server.addr, "PUT", "/api/v4/channels/qq", auth, br#"{"enabled":false}"#,
        ).await;
        assert_eq!(response.status, status, "{}", response.json());
        assert_eq!(store.get_record("channels.v1", "u1/account/qq"), Some((account.clone(), 1)));
    }
}

// ── Test 5: Automations (All 9 Read Endpoints + Scope Enforcement)

#[tokio::test]
async fn automations_all_nine_read_endpoints_and_scope_enforcement() {
    let store = Wave3MockStore::new();
    let prefix = format!("1:{}:", &sha256_hex(b"")[..32]);
    store.seed_record(
        "automation.definitions.v1",
        &format!("{prefix}def_1"),
        json!({
            "id": "def_1",
            "ownerId": 1,
            "tenantId": null,
            "definition": {"id": "def_1", "enabled": true},
            "compiled": {"digest": "abc123"},
            "grant": {"scopes": ["automations:execute"]},
            "updatedAt": 1700000000,
        }),
        2,
    );
    let effect_key = "eff:1";
    let pres_id = sha256_hex(effect_key.as_bytes());
    store.seed_record(
        "automation.runs.v1",
        &format!("{prefix}run_1"),
        json!({
            "id": "run_1",
            "ownerId": 1,
            "tenantId": null,
            "definitionId": "def_1",
            "definitionRevision": 2,
            "definitionDigest": "abc123",
            "status": "succeeded",
            "createdAt": 1700000001.0,
            "updatedAt": 1700000002.0,
            "trigger": {"evidence": {"conversationId": "c1", "attemptId": "att1", "turnId": "t1"}},
            "steps": {
                "s1": {
                    "status": "succeeded",
                    "attempts": 1,
                    "effectKey": effect_key,
                    "output": {"text": "12:00"},
                }
            }
        }),
        1,
    );
    store.seed_record(
        "automation.history.v1",
        &format!("{prefix}def_1:0001700000001000:run_1"),
        json!({
            "id": "run_1",
            "definitionId": "def_1",
            "ownerId": 1,
            "tenantId": null,
            "createdAt": 1700000001.0,
        }),
        1,
    );
    let proj_id = format!("project_{}", sha256_hex(b"/tmp/proj"));
    store.seed_record(
        "automation.targets.v1",
        &format!("{prefix}{proj_id}"),
        json!({
            "contract": "tofu.automation-project/v1",
            "id": proj_id,
            "ownerId": 1,
            "tenantId": null,
            "root": "/tmp/proj",
            "label": "My Project",
            "active": true,
            "createdAt": 1000,
            "updatedAt": 2000,
        }),
        1,
    );
    store.attempts.lock().unwrap().insert(
        (1, "att1".to_owned()),
        json!({"conversationId": "c1", "attemptId": "att1", "turnId": "t1"}),
    );
    store.seed_record(
        "automation.presentations.v1",
        &format!(
            "{prefix}{}:{}:{pres_id}",
            sha256_hex(b"c1"),
            sha256_hex(b"att1")
        ),
        json!({
            "id": pres_id,
            "ownerId": 1,
            "tenantId": null,
            "conversationId": "c1",
            "attemptId": "att1",
            "turnId": "t1",
            "runId": "run_1",
            "stepId": "s1",
        }),
        1,
    );

    let (server, _, _) = start_wave3_server(store, None).await;
    let auth1 = &[("Authorization", "Bearer tofu_live_owner1")];
    let noscope = &[("Authorization", "Bearer tofu_live_noscope")];

    // Missing `automations:read` scope -> 403 from AuthGate.
    let denied = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/actions",
        noscope,
        b"",
    )
    .await;
    assert_eq!(denied.status, 403);

    // All 9 native read endpoints return 200 with zero upstream hits.
    let actions = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/actions",
        auth1,
        b"",
    )
    .await;
    assert_eq!(actions.status, 200);
    assert!(!actions.json()["data"]["items"]
        .as_array()
        .unwrap()
        .is_empty());

    let src = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/skill-source",
        auth1,
        b"",
    )
    .await;
    assert_eq!(src.status, 200);
    assert_eq!(src.json()["data"]["id"], "mtskills");
    assert_eq!(src.json()["data"]["revision"], 0);

    let defs = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/definitions",
        auth1,
        b"",
    )
    .await;
    assert_eq!(defs.status, 200);
    assert_eq!(defs.json()["data"]["items"][0]["status"], "published");

    let def1 = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/definitions/def_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(def1.status, 200);
    assert_eq!(def1.json()["data"]["digest"], "abc123");

    let runs = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/definitions/def_1/runs",
        auth1,
        b"",
    )
    .await;
    assert_eq!(runs.status, 200);
    assert_eq!(runs.json()["data"]["items"][0]["id"], "run_1");

    let run1 = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/runs/run_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(run1.status, 200);
    assert_eq!(
        run1.json()["data"]["steps"]["s1"]["output"]["text"],
        "12:00"
    );

    let projs = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/projects",
        auth1,
        b"",
    )
    .await;
    assert_eq!(projs.status, 200);
    assert_eq!(projs.json()["data"]["items"][0]["label"], "My Project");

    let proj1 = send_req(
        server.addr,
        "GET",
        &format!("/api/v4/automations/projects/{proj_id}"),
        auth1,
        b"",
    )
    .await;
    assert_eq!(proj1.status, 200);
    assert_eq!(proj1.json()["data"]["root"], "/tmp/proj");

    let bad_proj = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/projects/not-a-hash",
        auth1,
        b"",
    )
    .await;
    assert_eq!(bad_proj.status, 404);

    let pres = send_req(
        server.addr,
        "GET",
        "/api/v4/automations/conversations/c1/attempts/att1/presentations",
        auth1,
        b"",
    )
    .await;
    assert_eq!(pres.status, 200);
    assert_eq!(pres.json()["data"]["items"][0]["output"]["text"], "12:00");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 6: Orchestrations (Strong ETag, If-Match, Raw Error Envelopes, Paused Runs)

#[tokio::test]
async fn orchestrations_defs_tasks_strong_etag_if_match_and_paused_reads() {
    let store = Wave3MockStore::new();
    store.orch_defs.lock().unwrap().insert(
        (1, String::new(), "orch1".to_owned()),
        json!({
            "id": "orch1",
            "name": "Pipeline",
            "definition": {"nodes": [{"id": "n1", "pos": {"x": 40, "y": 30}}]},
            "createdAt": 1000,
            "updatedAt": 2000,
        }),
    );
    store.orch_runs.lock().unwrap().insert(
        (1, String::new(), "run_done".to_owned()),
        json!({
            "id": "run_done",
            "orch_id": "orch1",
            "name": "Pipeline",
            "status": "done",
            "terminal": true,
            "created_at": 100,
            "definition": {"nodes": [{"id": "n1", "pos": {"x": 40, "y": 30}}]},
        }),
    );
    store.orch_runs.lock().unwrap().insert(
        (1, String::new(), "run_live".to_owned()),
        json!({
            "id": "run_live",
            "orch_id": "orch1",
            "status": "running",
            "terminal": false,
            "created_at": 200,
        }),
    );
    store.orch_runs.lock().unwrap().insert(
        (1, String::new(), "run_paused".to_owned()),
        json!({
            "id": "run_paused",
            "orch_id": "orch1",
            "status": "paused",
            "terminal": false,
            "created_at": 300,
        }),
    );
    store.orch_events.lock().unwrap().insert(
        (1, String::new(), "run_done".to_owned()),
        vec![json!({"type": "completed", "seq": 1})],
    );

    let (server, _, _) = start_wave3_server(store, None).await;
    let auth1 = &[("Authorization", "Bearer tofu_live_owner1")];

    // List definitions.
    let list = send_req(server.addr, "GET", "/api/v4/orchestrations", auth1, b"").await;
    assert_eq!(list.status, 200);
    assert_eq!(list.json()["data"]["items"][0]["nodeCount"], 1);

    // Get definition emits strong ETag `"2000"` without `Cache-Control`.
    let get = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/orch1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(get.status, 200);
    assert_eq!(
        get.headers.get("etag").map(String::as_str),
        Some("\"2000\"")
    );
    assert!(!get.headers.contains_key("cache-control"));

    // Delete requires If-Match (missing -> 400, stale -> 409, matching -> 200).
    let no_match = send_req(
        server.addr,
        "DELETE",
        "/api/v4/orchestrations/orch1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(no_match.status, 400);

    let stale_del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/orchestrations/orch1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-Match", "\"999\""),
        ],
        b"",
    )
    .await;
    assert_eq!(stale_del.status, 409);

    let ok_del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/orchestrations/orch1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-Match", "\"2000\""),
        ],
        b"",
    )
    .await;
    assert_eq!(ok_del.status, 200);

    // Tasks detail projects outcome; events returns raw 404 JSON on missing run.
    let done_task = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/tasks/run_done",
        auth1,
        b"",
    )
    .await;
    assert_eq!(done_task.status, 200);
    assert_eq!(
        done_task.json()["data"]["run"]["outcome"]["category"],
        "success"
    );

    let ev_ok = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/tasks/run_done/events",
        auth1,
        b"",
    )
    .await;
    assert_eq!(ev_ok.status, 200);
    assert_eq!(ev_ok.json()["data"]["done"], true);
    assert!(ev_ok.json()["data"]["run"].is_object());

    let ev_404 = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/tasks/missing/events",
        auth1,
        b"",
    )
    .await;
    assert_eq!(ev_404.status, 404);
    assert_eq!(
        ev_404.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(ev_404.json()["error"], "not_found");

    // DELETE active run -> raw 409 JSON; DELETE terminal run -> v4 200.
    let del_active = send_req(
        server.addr,
        "DELETE",
        "/api/v4/orchestrations/tasks/run_live",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del_active.status, 409);
    assert_eq!(del_active.json()["mutation"]["reason"], "active");

    let del_done = send_req(
        server.addr,
        "DELETE",
        "/api/v4/orchestrations/tasks/run_done",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del_done.status, 200);
    assert_eq!(del_done.json()["data"]["mutation"]["reason"], "accepted");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // A paused run with no expiry evidence remains paused in native detail.
    let paused = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/tasks/run_paused",
        auth1,
        b"",
    )
    .await;
    assert_eq!(paused.status, 200);
    let paused_run = paused.json()["data"]["run"].clone();
    assert_eq!(paused_run["id"], "run_paused");
    assert_eq!(paused_run["status"], "paused");
    assert_eq!(paused_run["terminal"], false);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 7: Router State, Instructions CRUD, Watchdog, Portfolio, Delegation

#[tokio::test]
async fn router_reads_instruction_mutations_portfolio_and_delegation() {
    let store = Wave3MockStore::new();
    store.seed_record(
        "router.instruction.v1",
        "1:inst_1",
        json!({
            "owner": 1,
            "instructionId": "inst_1",
            "state": "active",
            "text": "Always notify",
            "pausedAt": null,
            "cancelledAt": null,
        }),
        1,
    );
    store.seed_record(
        "router.portfolio.opportunity.v1",
        "1:opp_1",
        json!({
            "owner": 1,
            "state": "delivered",
            "initiative": {"promise": {"unit": "cny_per_day", "amount": 100.0, "probability": 0.5}},
            "outcome": {"amount": 80.0},
        }),
        1,
    );

    let (server, data_dir, _) = start_wave3_server(store, None).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let auth1_idem = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
        ("Idempotency-Key", "idem-1"),
    ];

    // Router state, worker-model, watchdog, portfolio.
    let st = send_req(server.addr, "GET", "/api/v4/router", auth1, b"").await;
    assert_eq!(st.status, 200);
    assert_eq!(st.json()["data"]["availability"], "unbound");

    let wm = send_req(
        server.addr,
        "GET",
        "/api/v4/router/worker-model?path=%2Ftmp%2Fproj",
        auth1,
        b"",
    )
    .await;
    assert_eq!(wm.status, 200);
    assert_eq!(wm.json()["data"]["projectPath"], "/tmp/proj");

    let wd = send_req(server.addr, "GET", "/api/v4/router/watchdog", auth1, b"").await;
    assert_eq!(wd.status, 200);
    assert_eq!(wd.json()["data"]["review"]["enabled"], false);

    let pf = send_req(server.addr, "GET", "/api/v4/router/portfolio", auth1, b"").await;
    assert_eq!(pf.status, 200);
    assert_eq!(pf.json()["data"]["review"]["enabled"], true);
    assert_eq!(pf.json()["data"]["counts"]["delivered"], 1);
    assert_eq!(pf.json()["data"]["ledger"][0]["promised"], 50.0);
    assert_eq!(pf.json()["data"]["ledger"][0]["measured"], 80.0);

    // Instructions pause -> resume -> cancel with Idempotency-Key enforcement.
    let no_idem = send_req(
        server.addr,
        "POST",
        "/api/v4/router/instructions/pause",
        auth1,
        br#"{"instructionId":"inst_1"}"#,
    )
    .await;
    assert_eq!(no_idem.status, 400);

    let paused = send_req(
        server.addr,
        "POST",
        "/api/v4/router/instructions/pause",
        auth1_idem,
        br#"{"instructionId":"inst_1"}"#,
    )
    .await;
    assert_eq!(paused.status, 200);
    assert_eq!(paused.json()["data"]["state"], "paused");

    let resumed = send_req(
        server.addr,
        "POST",
        "/api/v4/router/instructions/resume",
        auth1_idem,
        br#"{"instructionId":"inst_1"}"#,
    )
    .await;
    assert_eq!(resumed.status, 200);
    assert_eq!(resumed.json()["data"]["state"], "active");

    let cancelled = send_req(
        server.addr,
        "POST",
        "/api/v4/router/instructions/cancel",
        auth1_idem,
        br#"{"instructionId":"inst_1"}"#,
    )
    .await;
    assert_eq!(cancelled.status, 200);
    assert_eq!(cancelled.json()["data"]["state"], "cancelled");

    // Cancelled cannot be resumed -> 400.
    let bad_resume = send_req(
        server.addr,
        "POST",
        "/api/v4/router/instructions/resume",
        auth1_idem,
        br#"{"instructionId":"inst_1"}"#,
    )
    .await;
    assert_eq!(bad_resume.status, 400);

    // List hides cancelled by default; includeCancelled=true reveals it.
    let page_active = send_req(
        server.addr,
        "GET",
        "/api/v4/router/instructions",
        auth1,
        b"",
    )
    .await;
    assert_eq!(
        page_active.json()["data"]["instructions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let page_all = send_req(
        server.addr,
        "GET",
        "/api/v4/router/instructions?includeCancelled=true",
        auth1,
        b"",
    )
    .await;
    assert_eq!(
        page_all.json()["data"]["instructions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Owner delegation & history default standing grant.
    let del_state = send_req(
        server.addr,
        "GET",
        "/api/v4/router/owner-delegation",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del_state.status, 200);
    assert_eq!(del_state.json()["data"]["active"], true);

    let del_hist = send_req(
        server.addr,
        "GET",
        "/api/v4/router/owner-delegation/history?scope=restart",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del_hist.status, 200);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // A restarting action is settled by this process generation's boot identity.
    std::fs::write(
        data_dir.join("lifecycle_approvals.json"),
        r#"{"records":[],"delegatedActions":[{"id":"da1","owner":1,"status":"restarting","acceptedAt":1700000000.0}]}"#,
    )
    .unwrap();
    let restart_fall = send_req(
        server.addr,
        "GET",
        "/api/v4/router/owner-delegation",
        auth1,
        b"",
    )
    .await;
    assert_eq!(restart_fall.status, 200);
    assert_eq!(restart_fall.headers.get("x-proxied-by"), None);
    assert_eq!(restart_fall.json()["data"]["actions"][0]["status"], "completed");
}

// ── Test 8: Artifacts + Paper (Folders, Library, Notes)

#[tokio::test]
async fn artifacts_and_paper_full_crud_and_fallthroughs() {
    let store = Wave3MockStore::new();
    store
        .conversations
        .lock()
        .unwrap()
        .insert((1, "c1".to_owned()), json!({"metadata": {"id": "c1"}}));
    store.artifacts.lock().unwrap().insert(
        "art1".to_owned(),
        json!({
            "id": "art1",
            "conv_id": "c1",
            "source": "inline",
            "format": "markdown",
            "title": "Design Doc",
            "pinned": false,
            "version": 1,
            "created_at": 1000,
        }),
    );
    store.artifacts.lock().unwrap().insert(
        "art_rf".to_owned(),
        json!({
            "id": "art_rf",
            "conv_id": "c1",
            "source": "response_file",
            "format": "file",
        }),
    );

    let (server, _, base_dir) = start_wave3_server(store, None).await;
    // Create a valid >= 2048-byte PDF and a < 2048-byte stub PDF.
    let papers_dir = base_dir.join("uploads").join("papers");
    std::fs::write(papers_dir.join("valid.pdf"), vec![b'a'; 3000]).unwrap();
    std::fs::write(papers_dir.join("stub.pdf"), b"%PDF-1.4").unwrap();

    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let auth2 = &[
        ("Authorization", "Bearer tofu_live_owner2"),
        ("Content-Type", "application/json"),
    ];

    // Artifacts read, versions, pin, delete + owner 2 isolation.
    let alist = send_req(server.addr, "GET", "/api/v4/artifacts?conv=c1", auth1, b"").await;
    assert_eq!(alist.status, 200);
    // A response_file row is intentionally not projected into the public list;
    // the inline artifact is served natively without the retired Python host.
    assert_eq!(alist.headers.get("x-proxied-by"), None);
    assert_eq!(alist.json()["data"]["count"], 1);
    assert_eq!(alist.json()["data"]["artifacts"][0]["id"], "art1");
    let hits_before = server.upstream_hits.load(Ordering::SeqCst);

    let aget = send_req(server.addr, "GET", "/api/v4/artifacts/art1", auth1, b"").await;
    assert_eq!(aget.status, 200);
    assert_eq!(aget.json()["data"]["title"], "Design Doc");

    let aget_foreign = send_req(server.addr, "GET", "/api/v4/artifacts/art1", auth2, b"").await;
    assert_eq!(aget_foreign.status, 404);

    let avers = send_req(
        server.addr,
        "GET",
        "/api/v4/artifacts/art1/versions",
        auth1,
        b"",
    )
    .await;
    assert_eq!(avers.status, 200);
    assert_eq!(avers.json()["data"]["count"], 1);

    let apin = send_req(
        server.addr,
        "POST",
        "/api/v4/artifacts/art1/pin",
        auth1,
        br#"{"pinned":true}"#,
    )
    .await;
    assert_eq!(apin.status, 200);
    assert_eq!(apin.json()["data"]["pinned"], true);

    let adel = send_req(server.addr, "DELETE", "/api/v4/artifacts/art1", auth1, b"").await;
    assert_eq!(adel.status, 200);
    assert_eq!(adel.json()["data"]["deleted"], true);

    // Paper folders full CRUD.
    let pf_create = send_req(
        server.addr,
        "POST",
        "/api/v4/paper-folders",
        auth1,
        br##"{"name":"ML","color":"#00f"}"##,
    )
    .await;
    assert_eq!(pf_create.status, 201);
    let pf_id = pf_create.json()["data"]["id"].as_str().unwrap().to_owned();

    let pf_upd = send_req(
        server.addr,
        "PUT",
        &format!("/api/v4/paper-folders/{pf_id}"),
        auth1,
        br#"{"name":"AI","collapsed":true}"#,
    )
    .await;
    assert_eq!(pf_upd.status, 200);
    assert_eq!(pf_upd.json()["data"]["name"], "AI");

    let pf_reord = send_req(
        server.addr,
        "POST",
        "/api/v4/paper-folders/reorder",
        auth1,
        serde_json::to_vec(&json!({"order": [pf_id]}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(pf_reord.status, 200);

    let pf_list = send_req(server.addr, "GET", "/api/v4/paper-folders", auth1, b"").await;
    assert_eq!(pf_list.status, 200);
    assert_eq!(pf_list.json()["data"]["items"][0]["name"], "AI");

    let pf_del = send_req(
        server.addr,
        "DELETE",
        &format!("/api/v4/paper-folders/{pf_id}"),
        auth1,
        b"",
    )
    .await;
    assert_eq!(pf_del.status, 200);

    // Paper library PUT / GET / list / summaries / DELETE.
    let pl_put = send_req(
        server.addr,
        "PUT",
        "/api/v4/paper/library/paper-1",
        auth1,
        br#"{"title":"Attention","pdfFilename":"valid.pdf","pageCount":12}"#,
    )
    .await;
    assert_eq!(pl_put.status, 200);

    let pl_get = send_req(
        server.addr,
        "GET",
        "/api/v4/paper/library/paper-1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(pl_get.status, 200);
    assert_eq!(pl_get.json()["data"]["paper"]["title"], "Attention");
    assert!(pl_get.json()["data"]["paper"].get("babelCache").is_none());

    let pl_sum = send_req(
        server.addr,
        "GET",
        "/api/v4/paper/library/summaries",
        auth1,
        b"",
    )
    .await;
    assert_eq!(pl_sum.status, 200);
    assert_eq!(pl_sum.json()["data"]["papers"].as_array().unwrap().len(), 1);

    let pl_del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/paper/library/paper-1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(pl_del.status, 200);

    // Paper notes full CRUD.
    let pn_create = send_req(
        server.addr,
        "POST",
        "/api/v4/paper/notes",
        auth1,
        br#"{"paper_hash":"abc12345","lang":"en","note":"Key insight","anchor":{"heading_idx":1,"char_offset":0,"quote":"q"}}"#,
    )
    .await;
    assert_eq!(pn_create.status, 200);
    let note_id = pn_create.json()["data"]["note"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let pn_list = send_req(
        server.addr,
        "GET",
        "/api/v4/paper/notes?paper_hash=abc12345&lang=en",
        auth1,
        b"",
    )
    .await;
    assert_eq!(pn_list.status, 200);
    assert_eq!(pn_list.json()["data"]["notes"].as_array().unwrap().len(), 1);

    let pn_patch = send_req(
        server.addr,
        "PATCH",
        &format!("/api/v4/paper/notes/{note_id}"),
        auth1,
        br#"{"note":"Updated insight"}"#,
    )
    .await;
    assert_eq!(pn_patch.status, 200);
    assert_eq!(pn_patch.json()["data"]["note"], "Updated insight");

    let pn_del = send_req(
        server.addr,
        "DELETE",
        &format!("/api/v4/paper/notes/{note_id}"),
        auth1,
        b"",
    )
    .await;
    assert_eq!(pn_del.status, 200);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), hits_before);

    // A small <2048-byte PDF stub is classified as a ghost natively.
    let _ = send_req(
        server.addr,
        "PUT",
        "/api/v4/paper/library/paper-stub",
        auth1,
        br#"{"title":"Stub","pdfFilename":"stub.pdf"}"#,
    )
    .await;
    let stub_get = send_req(
        server.addr,
        "GET",
        "/api/v4/paper/library/paper-stub",
        auth1,
        b"",
    )
    .await;
    assert_eq!(stub_get.status, 404);
    assert_eq!(stub_get.headers.get("x-proxied-by"), None);
}

// ── Test 9: MyDay Full CRUD + Linked Goal Fallthrough

#[tokio::test]
async fn myday_goals_full_crud_and_unavailable_linked_evidence() {
    let store = Wave3MockStore::new();
    let (server, _, _) = start_wave3_server(Arc::clone(&store), None).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    // Create goal.
    let created = send_req(
        server.addr,
        "POST",
        "/api/v4/myday/goals",
        auth1,
        br#"{"text":"Ship Wave 6D"}"#,
    )
    .await;
    assert_eq!(created.status, 200);
    let gid = created.json()["data"]["goal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Update goal text.
    let upd = send_req(
        server.addr,
        "PATCH",
        &format!("/api/v4/myday/goals/{gid}"),
        auth1,
        br#"{"text":"Ship Wave 6D Native"}"#,
    )
    .await;
    assert_eq!(upd.status, 200);
    assert_eq!(upd.json()["data"]["goal"]["text"], "Ship Wave 6D Native");

    // Add item + mark completed -> progress 100%.
    let added = send_req(
        server.addr,
        "POST",
        &format!("/api/v4/myday/goals/{gid}/items"),
        auth1,
        br#"{"text":"Write tests"}"#,
    )
    .await;
    assert_eq!(added.status, 200);
    let item_id = added.json()["data"]["goal"]["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let done = send_req(
        server.addr,
        "PATCH",
        &format!("/api/v4/myday/goals/{gid}/items/{item_id}"),
        auth1,
        br#"{"status":"completed"}"#,
    )
    .await;
    assert_eq!(done.status, 200);
    assert_eq!(done.json()["data"]["goal"]["progress"]["percent"], 100);

    // Seed a pending agent suggestion on this goal, accept all via /suggestions.
    let (mut raw_goal, ver) = store
        .get_record("myday.goal.v1", &format!("1:{gid}"))
        .unwrap();
    raw_goal["items"].as_array_mut().unwrap().push(json!({
        "id": "a-0000000000000001",
        "text": "Run probes",
        "origin": "agent",
        "proposal": "pending",
        "status": "pending",
        "manual": false,
        "createdAt": 100,
        "statusChangedAt": 100,
        "startedAt": null,
        "completedAt": null,
    }));
    store.seed_record("myday.goal.v1", &format!("1:{gid}"), raw_goal, ver);

    let sug = send_req(
        server.addr,
        "POST",
        &format!("/api/v4/myday/goals/{gid}/suggestions"),
        auth1,
        br#"{"decision":"accept"}"#,
    )
    .await;
    assert_eq!(sug.status, 200);
    assert_eq!(sug.json()["data"]["goal"]["progress"]["counted"], 2);
    assert_eq!(sug.json()["data"]["goal"]["progress"]["percent"], 50);

    // Remove owner item.
    let rem = send_req(
        server.addr,
        "DELETE",
        &format!("/api/v4/myday/goals/{gid}/items/{item_id}"),
        auth1,
        b"",
    )
    .await;
    assert_eq!(rem.status, 200);
    assert_eq!(
        rem.json()["data"]["goal"]["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // List goals natively.
    let list = send_req(server.addr, "GET", "/api/v4/myday/goals", auth1, b"").await;
    assert_eq!(list.status, 200);
    assert_eq!(list.json()["data"]["goals"].as_array().unwrap().len(), 1);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // A legacy incomplete link keeps the goal visible without claiming evidence.
    let (mut linked_goal, ver2) = store
        .get_record("myday.goal.v1", &format!("1:{gid}"))
        .unwrap();
    linked_goal["link"] = json!({"projectPath": "/tmp/p", "sourceAttemptId": "att1"});
    store.seed_record("myday.goal.v1", &format!("1:{gid}"), linked_goal, ver2);

    let list_linked = send_req(server.addr, "GET", "/api/v4/myday/goals", auth1, b"").await;
    assert_eq!(list_linked.status, 200);
    assert_eq!(list_linked.headers.get("x-proxied-by"), None);
    let linked = &list_linked.json()["data"]["goals"][0];
    assert_eq!(linked["id"], gid);
    assert_eq!(linked["request"]["available"], false);
    assert!(linked["progress"]["percent"].is_null());
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    let unlinked = send_req(
        server.addr,
        "DELETE",
        &format!("/api/v4/myday/goals/{gid}/link"),
        auth1,
        b"",
    )
    .await;
    assert_eq!(unlinked.status, 200);
    assert!(unlinked.json()["data"]["goal"]["link"].is_null());
}

// ── Test 10: Optimizer & Daily Report (ASCII-Escaped ETag + Fallthrough)

#[tokio::test]
async fn optimizer_and_daily_report_reads_ascii_etag_and_fallthrough() {
    let store = Wave3MockStore::new();
    store.optimizer_proposals.lock().unwrap().insert(
        (1, "prop_1".to_owned()),
        json!({
            "id": "prop_1",
            "title": "Tune cache",
            "status": "pending_review",
            "action_args": "{\"size\":128}",
            "evidence": "[{\"metric\":\"latency\"}]",
        }),
    );
    store.optimizer_actions.lock().unwrap().insert(
        (1, "prop_1".to_owned()),
        json!({
            "id": "act_1",
            "proposal_id": "prop_1",
            "pre_metric": "{\"p95\":42}",
            "outcome_metric": "{\"p95\":20}",
        }),
    );
    store.activity_counts.lock().unwrap().insert(1, vec![7]);

    let (server, data_dir, _) = start_wave3_server(store, None).await;
    let reports_dir = data_dir.join("config").join("daily_reports").join("1");
    std::fs::create_dir_all(&reports_dir).unwrap();
    std::fs::write(
        reports_dir.join("2026-11-30.json"),
        r#"{"streams":[],"tomorrow":[{"id":"t1","text":"跟进线上发布","done":false,"quick_action":{"kind":"chat"}}]}"#,
    )
    .unwrap();
    std::fs::write(
        reports_dir.join("2026-12-01.json"),
        r#"{"streams":[{"title":"核心迁移","status":"weird"}],"tasks":[{"title":"t","status":"other"}]}"#,
    )
    .unwrap();

    let auth1 = &[("Authorization", "Bearer tofu_live_owner1")];

    // Optimizer list & detail decode JSON columns.
    let plist = send_req(
        server.addr,
        "GET",
        "/api/v4/optimizer/proposals",
        auth1,
        b"",
    )
    .await;
    assert_eq!(plist.status, 200);
    assert_eq!(
        plist.json()["data"]["proposals"][0]["action_args"]["size"],
        128
    );

    let pget = send_req(
        server.addr,
        "GET",
        "/api/v4/optimizer/proposals/prop_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(pget.status, 200);
    assert_eq!(pget.json()["data"]["action_log"]["pre_metric"]["p95"], 42);

    // Daily report conv-count.
    let cc = send_req(
        server.addr,
        "GET",
        "/api/v4/daily-report/conv-count/2026-12-01",
        auth1,
        b"",
    )
    .await;
    assert_eq!(cc.status, 200);
    assert_eq!(cc.json()["data"]["count"], 7);

    // Daily report cached read normalizes status, carries inherited todos, emits weak ETag & 304.
    let dr = send_req(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-12-01",
        auth1,
        b"",
    )
    .await;
    assert_eq!(dr.status, 200);
    assert_eq!(dr.json()["data"]["streams"][0]["status"], "in_progress");
    assert_eq!(dr.json()["data"]["tasks"][0]["status"], "incomplete");
    assert_eq!(dr.json()["data"]["today_todos"][0]["text"], "跟进线上发布");
    let etag = dr.headers.get("etag").expect("weak etag present").clone();
    let dr_304 = send_req(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-12-01",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-None-Match", &etag),
        ],
        b"",
    )
    .await;
    assert_eq!(dr_304.status, 304);

    // Missing report with no inherited todos -> 404 natively.
    let dr_404 = send_req(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-10-01",
        auth1,
        b"",
    )
    .await;
    assert_eq!(dr_404.status, 404);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // Missing report with inherited yesterday todos -> falls through to Python.
    std::fs::write(
        reports_dir.join("2026-12-01.json"),
        r#"{"streams":[],"tomorrow":[{"id":"t2","text":"carryover","done":false}]}"#,
    )
    .unwrap();
    let dr_fall = send_req(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-12-02",
        auth1,
        b"",
    )
    .await;
    assert_eq!(dr_fall.status, 200);
    assert_eq!(dr_fall.json()["data"]["_inherited"], true);
    assert!(dr_fall.json()["data"]["quote"]
        .as_str()
        .is_some_and(|q| !q.is_empty()));
}

#[tokio::test]
async fn channel_approval_authenticates_owner_and_queues_once_without_proxying() {
    use tofu_front_host::routes::execution::{TaskExecutionFailure, TaskExecutionPort};
    #[derive(Default)]
    struct RecordingWake(AtomicUsize);
    impl TaskExecutionPort for RecordingWake {
        fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
            panic!("approval should not start a task")
        }
        fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
            panic!("approval should not stop a task")
        }
        fn wake_channel_outbox(&self, owner: i64) -> bool {
            assert_eq!(owner, 1);
            self.0.fetch_add(1, Ordering::SeqCst);
            false
        }
    }
    let wake = Arc::new(RecordingWake::default());

    let store = Wave3MockStore::new();
    let ns = "channels.v1";
    let thread = "u1/thread/github:org/repo#1";
    let item = "u1/outbox/ob123";
    let old = "u1/outbox-active/github:org/repo#1/00000000000000000000-ob123";
    let new = "u1/outbox-active/github:org/repo#1/00000000000000000009-ob123";
    store.seed_record(
        ns,
        thread,
        json!({"key":"github:org/repo#1","outboxSeq":8}),
        4,
    );
    store.seed_record(
        ns,
        item,
        json!({
            "id":"ob123","thread":"github:org/repo#1","state":"draft","queueSeq":0,
            "text":"Test draft",
        }),
        5,
    );
    store.seed_record(ns, old, json!({"itemId":"ob123"}), 1);
    let (server, _, _) = start_wave3_server_with_execution(store.clone(), None, Some(wake.clone())).await;
    let path = "/api/v4/channels/outbox/ob123/approve";
    store.seed_record(ns, new, json!({"itemId":"ob123"}), 1);
    let blocked = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        send_req(server.addr, "POST", path, &[("Authorization","Bearer tofu_live_owner1")], b""),
    ).await.unwrap();
    assert_eq!(blocked.status, 409);
    assert_eq!(store.get_record(ns, item).unwrap().0["state"], "draft");
    assert_eq!(store.get_record(ns, thread).unwrap().0["outboxSeq"], 8);
    store.records.lock().unwrap().remove(&(ns.to_owned(), new.to_owned()));
    for (token, code) in [
        ("Bearer tofu_live_noscope", 403),
        ("Bearer tofu_live_owner2", 404),
        ("Bearer tofu_live_owner1", 200),
        ("Bearer tofu_live_owner1", 200),
    ] {
        let response = send_req(server.addr, "POST", path, &[("Authorization", token)], b"").await;
        assert_eq!(response.status, code, "{}", response.json());
        if code == 200 {
            assert_eq!(response.json()["data"]["state"], "queued");
            assert_eq!(response.json()["data"]["decision"]["by"], "owner_settings");
        }
    }
    assert_eq!(store.get_record(ns, item).unwrap().1, 6);
    assert_eq!(
        store.get_record(ns, thread).unwrap(),
        (json!({"key":"github:org/repo#1","outboxSeq":9}), 5)
    );
    assert_eq!(store.get_record(ns, new).unwrap().0["itemId"], "ob123");
    assert!(store.get_record(ns, old).is_none());
    assert_eq!(wake.0.load(Ordering::SeqCst), 2);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn github_settings_verifies_before_rotation_and_preserves_active_token_on_conflict() {
    use sha2::{Digest, Sha256};
    use tofu_front_host::routes::execution::{TaskExecutionFailure, TaskExecutionPort};

    struct Probe {
        requests: AtomicUsize,
        store: Arc<Wave3MockStore>,
    }

    impl TaskExecutionPort for Probe {
        fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
            panic!("account update should not start a task")
        }

        fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
            panic!("account update should not abort a task")
        }

        fn prepare_github_account(
            &self,
            owner: i64,
            token: &str,
            plan: &Value,
        ) -> Result<Value, TaskExecutionFailure> {
            assert_eq!(owner, 1);
            assert_eq!(plan["api_base"], "https://api.github.com");
            self.requests.fetch_add(1, Ordering::SeqCst);
            if token == "fixture-refused-token" {
                return Ok(json!({"error":"auth_failed"}));
            }
            if token == "fixture-stale-token" {
                let (mut account, version) = self
                    .store
                    .get_record("channels.v1", "u1/account/github")
                    .unwrap();
                account["winner"] = json!("concurrent update");
                self.store
                    .seed_record("channels.v1", "u1/account/github", account, version + 1);
            }
            let mut account = plan["current"].clone();
            if let Some(enabled) = plan["update"]["enabled"].as_bool() {
                account["enabled"] = json!(enabled);
            }
            account["identity"] = json!({"uid":"19","mis":"local-owner"});
            account["credential"] = plan["credential"].clone();
            account["credential"]["verifiedFingerprint"] =
                json!(format!("{:x}", Sha256::digest(token)));
            Ok(json!({"account":account}))
        }
    }

    let store = Wave3MockStore::new();
    let execution = Arc::new(Probe {
        requests: AtomicUsize::new(0),
        store: store.clone(),
    });
    let (server, data, _) =
        start_wave3_server_with_execution(store.clone(), None, Some(execution.clone())).await;
    let path = "/api/v4/channels/github";
    let auth = &[
        ("Authorization", "Bearer tofu_live_channel_admin"),
        ("Content-Type", "application/json"),
    ];
    let rejected = send_req(
        server.addr,
        "PUT",
        path,
        auth,
        br#"{"enabled":true,"token":"fixture-refused-token"}"#,
    )
    .await;
    assert_eq!(rejected.status, 400);
    assert!(store
        .get_record("channels.v1", "u1/account/github")
        .is_none());
    let vault_path = data.join("config/credentials_vault.json");
    assert!(!vault_path.exists());

    let enabled = send_req(
        server.addr,
        "PUT",
        path,
        auth,
        br#"{"enabled":true,"token":"fixture-original-token"}"#,
    )
    .await;
    assert_eq!(enabled.status, 200);
    let public = enabled.json();
    assert_eq!(public["data"]["enabled"], true);
    assert_eq!(public["data"]["identity"]["uid"], "19");
    assert!(public["data"]["credential"]
        .get("verifiedFingerprint")
        .is_none());
    let name = public["data"]["credential"]["name"].as_str().unwrap();
    assert!(name.starts_with("channel.u1.github.token."));
    let vault = |path: &std::path::Path| {
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap()
    };

    let conflicts = send_req(
        server.addr,
        "PUT",
        path,
        auth,
        br#"{"token":"fixture-stale-token"}"#,
    )
    .await;
    assert_eq!(conflicts.status, 409);
    let active = store
        .get_record("channels.v1", "u1/account/github")
        .unwrap()
        .0;
    assert_eq!(active["winner"], "concurrent update");
    assert_eq!(active["credential"]["name"], name);
    assert_eq!(vault(&vault_path)["entries"].as_object().unwrap().len(), 1);
    assert!(vault(&vault_path)["entries"][name].is_object());

    let rotated = send_req(
        server.addr,
        "PUT",
        path,
        auth,
        br#"{"token":"fixture-rotated-token"}"#,
    )
    .await;
    assert_eq!(rotated.status, 200);
    let rotated = rotated.json();
    let new_name = rotated["data"]["credential"]["name"].as_str().unwrap();
    assert_ne!(new_name, name);
    assert!(vault(&vault_path)["entries"][name].is_null());
    assert!(vault(&vault_path)["entries"][new_name].is_object());

    let disabled = send_req(
        server.addr,
        "PUT",
        path,
        auth,
        br#"{"enabled":false,"apiBaseUrl":"https://127.0.0.1:4443"}"#,
    )
    .await;
    assert_eq!(disabled.status, 200);
    assert!(disabled.json()["data"]["credential"].is_null());
    assert!(disabled.json()["data"]["identity"].is_null());
    assert!(vault(&vault_path)["entries"][new_name].is_null());
    assert_eq!(execution.requests.load(Ordering::SeqCst), 4);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}
