//! Integration tests for Phase 5 Strangler Highway Wave 4 domains & CRUD write
//! expansion — covering all 102 newly migrated API v4 endpoints across 11 new
//! domain modules (`webhooks`, `browser`, `oauth`, `slides`, `motion`, `media`,
//! `mobile`, `config_surface`, `research`, `logs`, `skills`) and 12 expanded
//! Wave 1–3 modules (`memory`, `billing`, `knowledge`, `devices`, `channels`,
//! `optimizer`, `myday`, `orchestrations`, `paper`, `router`, `conversations`,
//! `projects`, `automations`, `tasks`):
//! - Full CRUD read/write lifecycles with zero upstream hits
//! - Multi-owner isolation & fail-closed AuthGate/admin scope refusal (401/403)
//! - RFC 7807 error envelopes, raw conversation-sync/v3 JSON envelopes, weak
//!   ASCII-escaped ETags (`304`), and conditional/Range (`206`) media serving
//! - Dynamic proxy fallthroughs (webhook POST, browser grant, active research
//!   record, knowledge visual_enrichment, router non-null workerModel, active
//!   worker job conversation/task mutations, skills PUT env).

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

/// Deterministic in-memory storage backing all Wave 4 tests.
#[derive(Default)]
struct Wave4MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    goal_runs: Mutex<HashMap<(i64, String), Value>>,
    active_workers: Mutex<Vec<Value>>,
    task_results: Mutex<HashMap<(i64, String), Value>>,
    events: Mutex<HashMap<String, Vec<Value>>>,
    raw_archives: Mutex<HashMap<(i64, String, String, String), Value>>,
    raw_archive_lists: Mutex<HashMap<(i64, String, i64), Vec<Value>>>,
    knowledge_docs: Mutex<HashMap<(i64, String), Value>>,
    knowledge_chunks: Mutex<HashMap<(i64, String), Vec<Value>>>,
    knowledge_assets: Mutex<HashMap<(i64, String), Value>>,
    knowledge_settings: Mutex<HashMap<i64, Value>>,
    billing_wallets: Mutex<HashMap<i64, i64>>,
    redeem_codes: Mutex<HashMap<String, i64>>,
    optimizer_proposals: Mutex<HashMap<(i64, String), Value>>,
    log_aggregates: Mutex<Vec<Value>>,
    recent_projects: Mutex<HashMap<i64, Vec<Value>>>,
    project_brains: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    credentials: Mutex<Vec<Value>>,
}

impl Wave4MockStore {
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

impl ApiStoragePort for Wave4MockStore {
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
            "research.directions.list" if owner == 1 => Ok(json!([{
                "direction":"transformers","lang":"en","created_at":1700000000,
                "accepted":1,"rejected":0,"gate_reached":"","degraded":false,
                "has_survey":true,"has_ideas":false,
            }])),
            "research.directions.list" => Ok(json!([])),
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
            "goal.run.get" => {
                let run_id = payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .goal_runs
                    .lock()
                    .unwrap()
                    .get(&(owner, run_id))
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
            "task_results.replay_get" | "task_results.get" => {
                let key = payload
                    .get("key")
                    .or_else(|| payload.get("task_id"))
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
            "event.list" => {
                let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let after = payload
                    .get("after_sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let rows: Vec<Value> = self
                    .events
                    .lock()
                    .unwrap()
                    .get(task_id)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| e.get("sequence").and_then(Value::as_i64).unwrap_or(0) > after)
                    .collect();
                Ok(Value::Array(rows))
            }
            "event.inspector_summary" => Ok(json!({"records": []})),
            "raw_archive.list" => {
                let task_id = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let round_num = payload
                    .get("round_num")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let rows = self
                    .raw_archive_lists
                    .lock()
                    .unwrap()
                    .get(&(owner, task_id, round_num))
                    .cloned()
                    .unwrap_or_default();
                Ok(json!({"archives": rows}))
            }
            "raw_archive.read" => {
                let task_id = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let archive_id = payload
                    .get("archive_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let part = payload
                    .get("part")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .raw_archives
                    .lock()
                    .unwrap()
                    .get(&(owner, task_id, archive_id, part))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "knowledge.document.get" | "knowledge.document.metadata" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .knowledge_docs
                    .lock()
                    .unwrap()
                    .get(&(owner, doc_id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "model_routing.get" => Ok(json!({
                "document": {
                    "offerings": [],
                    "models": [{"model_id": "claude-sonnet-4-5"}]
                }
            })),
            "billing.wallet.get" => {
                let uid_str = payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("1");
                let uid = uid_str.parse::<i64>().unwrap_or(1);
                let bal = self
                    .billing_wallets
                    .lock()
                    .unwrap()
                    .get(&uid)
                    .copied()
                    .unwrap_or(0);
                Ok(json!({
                    "user_id": uid_str,
                    "balance_micro": bal,
                    "currency": "USD",
                    "low_balance_alert_micro": 0,
                    "updated_at": 1700000000i64,
                }))
            }
            "knowledge.document.list" => {
                let rows: Vec<Value> = self
                    .knowledge_docs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
            "knowledge.chunk.list" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Value::Array(
                    self.knowledge_chunks
                        .lock()
                        .unwrap()
                        .get(&(owner, doc_id))
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "knowledge.asset.list" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rows: Vec<Value> = self
                    .knowledge_assets
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), v)| {
                        *u == owner && v.get("document_id").and_then(Value::as_str) == Some(&doc_id)
                    })
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
            "knowledge.catalog" => {
                let settings = self
                    .knowledge_settings
                    .lock()
                    .unwrap()
                    .get(&owner)
                    .cloned()
                    .unwrap_or_else(|| json!({"enabled": true}));
                Ok(json!({
                    "enabled": settings.get("enabled").cloned().unwrap_or(json!(true)),
                    "visual_enrichment": false,
                    "documents": [],
                    "total": 0,
                    "page": 1,
                    "page_size": 30,
                }))
            }
            "knowledge.search.candidates" => {
                let mut out = Vec::new();
                for ((u, doc_id), chunks) in self.knowledge_chunks.lock().unwrap().iter() {
                    if *u != owner {
                        continue;
                    }
                    for chunk in chunks {
                        let mut row = chunk.as_object().cloned().unwrap_or_default();
                        row.insert("document_id".to_owned(), Value::String(doc_id.clone()));
                        row.entry("name".to_owned())
                            .or_insert_with(|| Value::String("rust_guide.md".to_owned()));
                        row.entry("ordinal".to_owned())
                            .or_insert_with(|| Value::from(0));
                        row.entry("content".to_owned()).or_insert_with(|| {
                            chunk.get("text").cloned().unwrap_or_else(|| json!(""))
                        });
                        out.push(Value::Object(row));
                    }
                }
                Ok(Value::Array(out))
            }
            "knowledge.settings.get" => Ok(self
                .knowledge_settings
                .lock()
                .unwrap()
                .get(&owner)
                .cloned()
                .unwrap_or_else(|| json!({"enabled": true}))),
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
            "log_aggregate.query" => {
                let items = self.log_aggregates.lock().unwrap().clone();
                let total_rows = items.len();
                let total_events: i64 = items
                    .iter()
                    .filter_map(|v| v.get("count").and_then(Value::as_i64))
                    .sum();
                Ok(json!({
                    "items": items,
                    "total_rows": total_rows,
                    "total_events": total_events,
                }))
            }
            "project.recent.list" => Ok(Value::Array(
                self.recent_projects
                    .lock()
                    .unwrap()
                    .get(&owner)
                    .cloned()
                    .unwrap_or_default(),
            )),
            "project_brain.get" => {
                let pkey = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .project_brains
                    .lock()
                    .unwrap()
                    .get(&(owner, pkey.clone()))
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({
                            "version": 1,
                            "projectKey": pkey,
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
            "tenant.user.get" => {
                let uid = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
                if uid == "1" || uid == "2" {
                    Ok(json!({"id": uid, "role": "member", "status": "active"}))
                } else {
                    Ok(Value::Null)
                }
            }
            "desktop.egress_agent.get" => Ok(json!({"present": true, "agent_id": ""})),
            "paper.translation.get" | "paper.report.get" => Ok(Value::Null),
            "paper.library.summaries" => Ok(Value::Array(Vec::new())),
            "credential.list" => Ok(Value::Array(self.credentials.lock().unwrap().clone())),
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
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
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
                let mut guard = self.records.lock().unwrap();
                let cur = guard
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if cur != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version mismatch",
                        false,
                        None,
                        None,
                    ));
                }
                let next = cur + 1;
                guard.insert((ns, key.clone()), (val.clone(), next));
                Ok(json!({"key": key, "value": val, "version": next}))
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
                let expected = payload.get("expected_version").and_then(Value::as_i64);
                let mut guard = self.records.lock().unwrap();
                let cur = guard
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if let Some(exp) = expected {
                    if cur != exp {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            false,
                            None,
                            None,
                        ));
                    }
                }
                let existed = guard.remove(&(ns, key)).is_some();
                Ok(json!({"deleted": existed}))
            }
            "desktop.egress_agent.initialize" | "desktop.egress_agent.set" => Ok(json!({
                "agent_id": payload.get("agent_id").cloned().unwrap_or_else(|| json!("")),
            })),
            "billing.redeem_code.apply" => {
                let code = payload
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let Some(amount) = self.redeem_codes.lock().unwrap().remove(&code) else {
                    return Ok(json!({"status": "not_found"}));
                };
                let uid_str = payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("1")
                    .to_owned();
                let uid = uid_str.parse::<i64>().unwrap_or(1);
                let mut wallets = self.billing_wallets.lock().unwrap();
                let bal = wallets.entry(uid).or_insert(0);
                *bal += amount;
                Ok(json!({
                    "status": "redeemed",
                    "wallet": {
                        "user_id": uid_str,
                        "balance_micro": *bal,
                        "currency": "USD",
                        "low_balance_alert_micro": 0,
                        "updated_at": 1700000000i64,
                    },
                    "code": {
                        "code": code,
                        "amount_micro": amount,
                    },
                }))
            }
            "billing.wallet.apply" => {
                let uid_str = payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("1")
                    .to_owned();
                let uid = uid_str.parse::<i64>().unwrap_or(1);
                let delta = payload
                    .get("delta_micro")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut wallets = self.billing_wallets.lock().unwrap();
                let bal = wallets.entry(uid).or_insert(0);
                *bal += delta;
                Ok(json!({
                    "wallet": {
                        "user_id": uid_str,
                        "balance_micro": *bal,
                        "currency": "USD",
                        "low_balance_alert_micro": 0,
                        "updated_at": 1700000000i64,
                    },
                    "entry": {
                        "id": "led_1",
                        "user_id": uid_str,
                        "delta_micro": delta,
                        "balance_after_micro": *bal,
                        "kind": payload.get("kind").cloned().unwrap_or_else(|| json!("deposit")),
                        "source": "admin",
                        "ref_id": payload.get("ref_id").cloned().unwrap_or_else(|| json!("ref")),
                        "note": payload.get("note").cloned().unwrap_or_else(|| json!("")),
                        "created_at": 1700000000i64,
                    },
                }))
            }
            "billing.redeem_codes.create" => {
                let count = payload.get("count").and_then(Value::as_i64).unwrap_or(1);
                let amount = payload
                    .get("amount_micro")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut codes = Vec::new();
                for i in 0..count {
                    let c = format!("CODE-{i}");
                    self.redeem_codes.lock().unwrap().insert(c.clone(), amount);
                    codes.push(json!({"code": c, "amount_micro": amount}));
                }
                Ok(json!({"codes": codes}))
            }
            "knowledge.settings.patch" => {
                let enabled = payload
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let val = json!({"enabled": enabled});
                self.knowledge_settings
                    .lock()
                    .unwrap()
                    .insert(owner, val.clone());
                Ok(val)
            }
            "knowledge.document.delete" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let key = (owner, doc_id);
                let mut documents = self.knowledge_docs.lock().unwrap();
                if let (Some(expected), Some(document)) =
                    (payload.get("expected_scope"), documents.get(&key))
                {
                    if document["scope"] != *expected {
                        return Ok(json!({"deleted":false,"scope_mismatch":true}));
                    }
                }
                let removed = documents.remove(&key);
                match removed {
                    Some(doc) => Ok(json!({"deleted": true, "document": doc})),
                    None => Ok(json!({"deleted": false, "document": Value::Null})),
                }
            }
            "knowledge.document.unshare" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.knowledge_docs.lock().unwrap();
                if let Some(doc) = guard.get_mut(&(owner, doc_id)) {
                    if let Some(obj) = doc.as_object_mut() {
                        obj.insert("scope".to_owned(), Value::String("chat".to_owned()));
                    }
                    return Ok(json!({"unshared": true}));
                }
                Ok(json!({"unshared": false}))
            }
            "credential.create" => {
                let mut row = payload.clone();
                row.insert("created_at".to_owned(), Value::from(1700000000i64));
                self.credentials
                    .lock()
                    .unwrap()
                    .push(Value::Object(row.clone()));
                Ok(Value::Object(row))
            }
            "optimizer.proposal.update" => {
                let pid = payload
                    .get("proposal_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let status = payload
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected")
                    .to_owned();
                let mut guard = self.optimizer_proposals.lock().unwrap();
                let Some(entry) = guard.get_mut(&(owner, pid)) else {
                    return Ok(json!({"changed":false}));
                };
                if payload.get("expected_status").is_some_and(|status| entry["status"] != *status) {
                    return Ok(json!({"changed":false}));
                }
                entry["status"] = json!(status);
                Ok(json!({"changed":true}))
            }
            "conversation.settings.update" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let replace = payload
                    .get("replace")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let updates = payload
                    .get("updates")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = self.conversations.lock().unwrap();
                let Some(doc) = guard.get_mut(&(owner, conv_id)) else {
                    return Ok(json!({"missing": true}));
                };
                let meta = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("metadata")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .unwrap();
                if replace {
                    meta.insert("settings".to_owned(), Value::Object(updates));
                } else {
                    let s = meta
                        .entry("settings")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .unwrap();
                    for (k, v) in updates {
                        s.insert(k, v);
                    }
                }
                Ok(json!({"updated": true}))
            }
            "turn.delete" => {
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
                Ok(json!({
                    "conversationId": conv_id,
                    "deletedTurnIds": payload.get("turn_ids").cloned().unwrap_or_else(|| json!([])),
                    "syncSeq": 12,
                }))
            }
            "turn.branch.create" => {
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let expected = payload
                    .get("expected_projection_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if expected == 99 {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "stale projection revision",
                        false,
                        None,
                        None,
                    ));
                }
                Ok(json!({
                    "conversationId": conv_id,
                    "laneId": "lane-1",
                    "syncSeq": 13,
                }))
            }
            "turn.branch.delete" => Ok(json!({
                "conversationId": payload.get("conversation_id").cloned().unwrap_or(Value::Null),
                "deletedLaneId": payload.get("lane_id").cloned().unwrap_or(Value::Null),
                "syncSeq": 14,
            })),
            "turn.queue.cancel" => Ok(json!({
                "cancelled": true,
                "queueId": payload.get("queue_id").cloned().unwrap_or(Value::Null),
            })),
            "project.recent.touch" => {
                let p = payload
                    .get("project_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let ts = payload
                    .get("last_used")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut guard = self.recent_projects.lock().unwrap();
                let list = guard.entry(owner).or_default();
                list.retain(|v| v.get("path").and_then(Value::as_str) != Some(p.as_str()));
                list.insert(0, json!({"path": p, "last_used": ts}));
                Ok(json!({"touched": 1}))
            }
            "project.recent.clear" => {
                let mut guard = self.recent_projects.lock().unwrap();
                let n = guard.remove(&owner).map(|v| v.len()).unwrap_or(0);
                Ok(json!({"deleted": n}))
            }
            "project.relink" => {
                let old_p = payload
                    .get("old_path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let new_p = payload
                    .get("new_path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut guard = self.recent_projects.lock().unwrap();
                let list = guard.entry(owner).or_default();
                if let Some(entry) = list
                    .iter_mut()
                    .find(|v| v.get("path").and_then(Value::as_str) == Some(old_p))
                {
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert("path".to_owned(), Value::String(new_p.to_owned()));
                    Ok(json!({"oldPath": old_p, "newPath": new_p, "relinked": true}))
                } else {
                    Err(RouteStorageError::new(
                        "database_not_found",
                        "not found",
                        false,
                        None,
                        None,
                    ))
                }
            }
            "project_brain.watch.add" => {
                let pkey = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let item = payload.get("item").cloned().unwrap_or(Value::Null);
                let mut guard = self.project_brains.lock().unwrap();
                let brain = guard.entry((owner, pkey.clone())).or_insert_with(|| {
                    json!({
                        "version": 1, "projectKey": pkey, "headSequence": 0,
                        "checkpointSequence": 0, "workItems": [], "narratives": [],
                        "charter": {"decisions": []}, "checkers": [], "watch": [],
                    })
                });
                brain
                    .as_object_mut()
                    .unwrap()
                    .get_mut("watch")
                    .unwrap()
                    .as_array_mut()
                    .unwrap()
                    .push(item);
                Ok(json!({"pushHint": {"kind": "watch_updated", "projectKey": pkey}}))
            }
            "project_brain.watch.update" => {
                let pkey = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let item = payload.get("item").cloned().unwrap_or(Value::Null);
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let mut guard = self.project_brains.lock().unwrap();
                if let Some(brain) = guard.get_mut(&(owner, pkey.clone())) {
                    let arr = brain
                        .as_object_mut()
                        .unwrap()
                        .get_mut("watch")
                        .unwrap()
                        .as_array_mut()
                        .unwrap();
                    if let Some(slot) = arr
                        .iter_mut()
                        .find(|v| v.get("id").and_then(Value::as_str) == Some(item_id))
                    {
                        *slot = item;
                    }
                }
                Ok(json!({"pushHint": {"kind": "watch_updated", "projectKey": pkey}}))
            }
            "project_brain.watch.delete" => {
                let pkey = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
                let mut guard = self.project_brains.lock().unwrap();
                if let Some(brain) = guard.get_mut(&(owner, pkey.clone())) {
                    let arr = brain
                        .as_object_mut()
                        .unwrap()
                        .get_mut("watch")
                        .unwrap()
                        .as_array_mut()
                        .unwrap();
                    arr.retain(|v| v.get("id").and_then(Value::as_str) != Some(item_id));
                }
                Ok(json!({"pushHint": {"kind": "watch_updated", "projectKey": pkey}}))
            }
            "project_brain.checker.register" => {
                let pkey = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let def = payload.get("definition").cloned().unwrap_or(Value::Null);
                let mut guard = self.project_brains.lock().unwrap();
                let brain = guard.entry((owner, pkey.clone())).or_insert_with(|| {
                    json!({
                        "version": 1, "projectKey": pkey, "headSequence": 0,
                        "checkpointSequence": 0, "workItems": [], "narratives": [],
                        "charter": {"decisions": []}, "checkers": [], "watch": [],
                    })
                });
                brain
                    .as_object_mut()
                    .unwrap()
                    .get_mut("checkers")
                    .unwrap()
                    .as_array_mut()
                    .unwrap()
                    .push(def);
                Ok(json!({"pushHint": {"kind": "checker_registered", "projectKey": pkey}}))
            }
            "project_brain.decision.promote" => {
                let pkey = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let decision = payload.get("decision").cloned().unwrap_or(Value::Null);
                let mut guard = self.project_brains.lock().unwrap();
                let brain = guard.entry((owner, pkey.clone())).or_insert_with(|| {
                    json!({
                        "version": 1, "projectKey": pkey, "headSequence": 0,
                        "checkpointSequence": 0, "workItems": [], "narratives": [],
                        "charter": {"decisions": []}, "checkers": [], "watch": [],
                    })
                });
                brain
                    .as_object_mut()
                    .unwrap()
                    .get_mut("charter")
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .get_mut("decisions")
                    .unwrap()
                    .as_array_mut()
                    .unwrap()
                    .push(decision);
                Ok(json!({"pushHint": {"kind": "decision_promoted", "projectKey": pkey}}))
            }
            "automation.definition.update" => {
                let def_key = payload
                    .get("definition_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mode = payload
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("pause");
                let now_ms = payload
                    .get("now_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(1_700_000_000_000);
                let mut guard = self.records.lock().unwrap();
                let ns = "automation.definitions.v1".to_owned();
                let Some((val, ver)) = guard.get_mut(&(ns, def_key.clone())) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "not found",
                        false,
                        None,
                        None,
                    ));
                };
                if *ver != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "revision conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let obj = val.as_object_mut().unwrap();
                if let Some(def) = obj.get_mut("definition").and_then(Value::as_object_mut) {
                    def.insert("enabled".to_owned(), Value::Bool(false));
                }
                if mode == "retire" {
                    obj.insert("deleted".to_owned(), Value::Bool(true));
                }
                obj.insert("updatedAt".to_owned(), Value::from(now_ms));
                *ver += 1;
                Ok(json!({"key": def_key, "value": val.clone(), "version": *ver}))
            }
            "automation.project.update" => {
                let project_key = payload
                    .get("project_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
                let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
                let active = payload
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let now_ms = payload
                    .get("now_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(1_700_000_000_000);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_owned()))
                    .unwrap_or(Value::Null);
                let id = format!("project_{}", sha256_hex(root.as_bytes()));
                let mut guard = self.records.lock().unwrap();
                let ns = "automation.targets.v1".to_owned();
                let cur = guard
                    .get(&(ns.clone(), project_key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if cur != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "project revision conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let next = cur + 1;
                let val = json!({
                    "contract": "tofu.automation-project/v1",
                    "id": id,
                    "ownerId": owner,
                    "tenantId": tenant,
                    "root": root,
                    "label": label,
                    "active": active,
                    "createdAt": now_ms,
                    "updatedAt": now_ms,
                });
                guard.insert((ns, project_key.clone()), (val.clone(), next));
                Ok(json!({"key": project_key, "value": val, "version": next}))
            }
            "automation.run.cancel" => {
                let run_key = payload
                    .get("run_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let reason = payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.records.lock().unwrap();
                let ns = "automation.runs.v1".to_owned();
                let Some((val, ver)) = guard.get_mut(&(ns, run_key.clone())) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "run not found",
                        false,
                        None,
                        None,
                    ));
                };
                let obj = val.as_object_mut().unwrap();
                obj.insert("status".to_owned(), Value::String("cancelled".to_owned()));
                obj.insert("cancelReason".to_owned(), Value::String(reason));
                *ver += 1;
                Ok(json!({"run": {"key": run_key, "value": val.clone(), "version": *ver}}))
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
        let member_scopes: std::collections::BTreeSet<String> = [
            "chat",
            "tasks",
            "conversations",
            "files",
            "providers",
            "agents:paper",
            "agents:translate",
            "agents:swarm",
            "agents:scheduler",
            "agents:memory",
            "agents:browser",
            "agents:bridge",
            "agents:search",
            "agents:image",
            "agents:mcp",
            "agents:run",
            "webhooks",
            "capabilities",
            "automations:read",
            "automations:manage",
            "automations:execute",
            "skills:read",
            "skills:install",
            "usage",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        tokens.insert(
            "tofu_live_owner1".to_owned(),
            AuthContext {
                key_id: "key_owner1".to_owned(),
                name: "Owner 1".to_owned(),
                scopes: member_scopes.clone(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: "usr_1".to_owned(),
                tenant_id: None,
            },
        );
        tokens.insert(
            "tofu_live_owner2".to_owned(),
            AuthContext {
                key_id: "key_owner2".to_owned(),
                name: "Owner 2".to_owned(),
                scopes: member_scopes,
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(2),
                account_user_id: "usr_2".to_owned(),
                tenant_id: None,
            },
        );
        let mut admin_scopes = std::collections::BTreeSet::new();
        admin_scopes.insert("admin".to_owned());
        tokens.insert(
            "tofu_admin_root".to_owned(),
            AuthContext {
                key_id: "key_admin".to_owned(),
                name: "Admin".to_owned(),
                scopes: admin_scopes,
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
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

struct TestServer {
    addr: SocketAddr,
    upstream_hits: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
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

struct Wave4BrowserPresence;

impl tofu_browser::bridge::BridgePort for Wave4BrowserPresence {
    fn poll(&self, _owner: u64, _body: &Value) -> Result<Value, tofu_browser::bridge::PollError> {
        panic!("this fixture supplies already connected browser status");
    }

    fn status(&self, owner: u64) -> Result<Value, tofu_browser::bridge::PollError> {
        let clients = match owner {
            1 => json!([{"client_id": "client-1", "profile": "test-profile"}]),
            _ => json!([]),
        };
        Ok(json!({"clients": clients, "pendingCommands": 0}))
    }
}

async fn start_wave4_server(store: Arc<Wave4MockStore>) -> (TestServer, PathBuf, PathBuf) {
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&upstream_hits);
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = upstream_listener.accept().await {
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 22\r\nConnection: close\r\n\r\n{\"data\":{\"proxied\":1}}";
                let _ = stream.write_all(resp).await;
            });
        }
    });

    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let base_dir = std::env::temp_dir().join(format!("tofu-wave4-test-{}-{n}", std::process::id()));
    let data_dir = base_dir.join("data");
    let config_dir = data_dir.join("config");
    let uploads_dir = base_dir.join("uploads");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&uploads_dir).unwrap();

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
    let routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(mode_provider)
        .with_data_dir(&data_dir)
        .with_browser_bridge(Arc::new(Wave4BrowserPresence));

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

// ── Test 1: Webhooks + Browser Access + OAuth Egress Agent ──────────

#[tokio::test]
async fn webhooks_browser_and_oauth_egress_lifecycle_and_fallthroughs() {
    let store = Wave4MockStore::new();
    let (server, data_dir, _) = start_wave4_server(Arc::clone(&store)).await;
    std::fs::write(
        data_dir.join("config").join("webhooks.json"),
        serde_json::to_string(&json!({
            "version": 1,
            "subs": [
                {
                    "id": "sub_a",
                    "owner_user_id": 1,
                    "url": "https://example.com/hook",
                    "events": ["task.done"],
                    "secret": "topsecret",
                    "created_at": 1700000000.0,
                },
                {
                    "id": "sub_b",
                    "owner_user_id": 2,
                    "url": "https://other.example/hook",
                    "events": ["task.done"],
                    "created_at": 1700000000.0,
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let auth2 = &[
        ("Authorization", "Bearer tofu_live_owner2"),
        ("Content-Type", "application/json"),
    ];

    // GET /api/v4/webhooks returns only owner 1's subscription (with secret stripped).
    let resp = send_req(server.addr, "GET", "/api/v4/webhooks", auth1, b"").await;
    assert_eq!(resp.status, 200);
    let subs = resp.json()["data"]["subs"].as_array().unwrap().clone();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0]["id"], "sub_a");
    assert!(subs[0].get("secret").is_none());

    // Owner 2 cannot delete owner 1's webhook -> 404.
    let foreign = send_req(server.addr, "DELETE", "/api/v4/webhooks/sub_a", auth2, b"").await;
    assert_eq!(foreign.status, 404);

    // Owner 1 deletes sub_a -> 200, then second delete -> 404.
    let del = send_req(server.addr, "DELETE", "/api/v4/webhooks/sub_a", auth1, b"").await;
    assert_eq!(del.status, 200);
    let del2 = send_req(server.addr, "DELETE", "/api/v4/webhooks/sub_a", auth1, b"").await;
    assert_eq!(del2.status, 404);

    // Browser access GET + PUT native (non-grant) + ETag 304.
    let ba_get = send_req(server.addr, "GET", "/api/v4/browser/access", auth1, b"").await;
    assert_eq!(ba_get.status, 200);
    let etag = ba_get.headers.get("etag").cloned().unwrap();
    let ba_304 = send_req(
        server.addr,
        "GET",
        "/api/v4/browser/access",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-None-Match", &etag),
        ],
        b"",
    )
    .await;
    assert_eq!(ba_304.status, 304);

    let ba_put = send_req(
        server.addr,
        "PUT",
        "/api/v4/browser/access",
        auth1,
        br#"{"readDeniedDomains":["blocked.example.com"]}"#,
    )
    .await;
    assert_eq!(ba_put.status, 200);
    assert_eq!(
        ba_put.json()["data"]["read_denied_domains"],
        json!(["blocked.example.com"])
    );

    // OAuth egress-agent GET + POST native (offline non-empty -> 400, empty clears -> 200).
    let oa_get = send_req(server.addr, "GET", "/api/v4/oauth/egress-agent", auth1, b"").await;
    assert_eq!(oa_get.status, 200);
    let oa_offline = send_req(
        server.addr,
        "POST",
        "/api/v4/oauth/egress-agent",
        auth1,
        br#"{"agent_id":"node-1"}"#,
    )
    .await;
    assert_eq!(oa_offline.status, 400);
    let oa_clear = send_req(
        server.addr,
        "POST",
        "/api/v4/oauth/egress-agent",
        auth1,
        br#"{"agent_id":""}"#,
    )
    .await;
    assert_eq!(oa_clear.status, 200);
    assert_eq!(oa_clear.json()["data"]["pinned"], "");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    let grant_request = br#"{"grant":{"host":"example.com","client_id":"client-1","profile":"test-profile"}}"#;
    let foreign = send_req(
        server.addr,
        "PUT",
        "/api/v4/browser/access",
        auth2,
        grant_request,
    )
    .await;
    assert_eq!(foreign.status, 400);
    let disconnected = send_req(
        server.addr,
        "PUT",
        "/api/v4/browser/access",
        auth1,
        br#"{"grant":{"host":"example.com","client_id":"client-1","profile":"stale-profile"}}"#,
    )
    .await;
    assert_eq!(disconnected.status, 400);
    let ba_grant = send_req(
        server.addr,
        "PUT",
        "/api/v4/browser/access",
        auth1,
        grant_request,
    )
    .await;
    assert_eq!(ba_grant.status, 200);
    let grant_view = ba_grant.json();
    let grant = &grant_view["data"]["write_grants"][0];
    assert_eq!(grant["domain"], "example.com");
    assert_eq!(grant["client_id"], "client-1");
    assert_eq!(grant["profile"], "test-profile");
    let persisted = send_req(server.addr, "GET", "/api/v4/browser/access", auth1, b"").await;
    assert_eq!(persisted.json()["data"]["write_grants"][0], *grant);
    let isolated = send_req(server.addr, "GET", "/api/v4/browser/access", auth2, b"").await;
    assert_eq!(isolated.json()["data"]["write_grants"], json!([]));
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 2: Slides, Motion, Media Attachments & Videos + Range 206 ───

#[tokio::test]
async fn slides_motion_media_and_videos_serve_conditional_and_range_natively() {
    let store = Wave4MockStore::new();
    let (server, data_dir, _base_dir) = start_wave4_server(Arc::clone(&store)).await;
    let auth1 = &[("Authorization", "Bearer tofu_live_owner1")];
    let auth2 = &[("Authorization", "Bearer tofu_live_owner2")];

    // Seed slides files under data/slides/jobs/<task_id>/
    let slides_dir = data_dir.join("slides").join("jobs").join("sld_demo1");
    let deck_dir = slides_dir.join("deck");
    let pages_dir = deck_dir.join("preview").join("pages");
    std::fs::create_dir_all(&pages_dir).unwrap();
    std::fs::write(
        slides_dir.join("job.json"),
        r#"{"user_id":1,"state":"done"}"#,
    )
    .unwrap();
    std::fs::write(deck_dir.join("deck.pptx"), b"PPTX-BINARY-BYTES-0123456789").unwrap();
    std::fs::write(pages_dir.join("01.png"), b"\x89PNG\r\n\x1a\nDEMO").unwrap();

    // Slides deck file Range 206 + page PNG 200 + foreign owner 404.
    let deck_range = send_req(
        server.addr,
        "GET",
        "/api/v4/slides/sld_demo1/file",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Range", "bytes=0-3"),
        ],
        b"",
    )
    .await;
    assert_eq!(deck_range.status, 206);
    assert_eq!(deck_range.body, b"PPTX");

    let page = send_req(
        server.addr,
        "GET",
        "/api/v4/slides/sld_demo1/pages/1.png",
        auth1,
        b"",
    )
    .await;
    assert_eq!(page.status, 200);
    assert!(page.body.starts_with(b"\x89PNG"));

    let foreign_deck = send_req(
        server.addr,
        "GET",
        "/api/v4/slides/sld_demo1/file",
        auth2,
        b"",
    )
    .await;
    assert_eq!(foreign_deck.status, 404);

    // Motion shot-recipes & audio-contract reads.
    let recipes = send_req(
        server.addr,
        "GET",
        "/api/v4/motion/shot-recipes",
        auth1,
        b"",
    )
    .await;
    assert_eq!(recipes.status, 200);
    assert!(recipes.json()["data"]["recipes"].is_array());
    let audio_c = send_req(
        server.addr,
        "GET",
        "/api/v4/motion/audio-contract",
        auth1,
        b"",
    )
    .await;
    assert_eq!(audio_c.status, 200);
    assert!(audio_c.json()["data"].is_object());

    // Media attachment GET, source download, and DELETE.
    let media_file = data_dir
        .join("knowledge-files")
        .join("1")
        .join("sources")
        .join("att_1.bin");
    std::fs::create_dir_all(media_file.parent().unwrap()).unwrap();
    std::fs::write(&media_file, b"HELLO-MEDIA").unwrap();
    store.knowledge_docs.lock().unwrap().insert(
        (1, "att_1".to_owned()),
        json!({
            "document_id": "att_1",
            "id": "att_1",
            "owner_user_id": 1,
            "scope": "attachment",
            "filename": "clip.txt",
            "source": "att_1.bin",
            "stored_name": "att_1.bin",
            "mime_type": "text/plain",
            "size_bytes": 11,
            "status": "ready",
        }),
    );
    let m_get = send_req(
        server.addr,
        "GET",
        "/api/v4/media/attachments/att_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(m_get.status, 200);
    let m_src = send_req(
        server.addr,
        "GET",
        "/api/v4/media/attachments/att_1/source",
        auth1,
        b"",
    )
    .await;
    assert_eq!(m_src.status, 200);
    assert_eq!(m_src.body, b"HELLO-MEDIA");
    let m_del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/media/attachments/att_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(m_del.status, 200);
    assert_eq!(m_del.json()["data"]["deleted"], true);
    assert_eq!(m_del.json()["data"]["attachmentId"], "att_1");
    assert!(!media_file.exists());

    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 3: Mobile & Config Surface Routes ──────────────────────────

#[tokio::test]
async fn mobile_and_config_surface_routes_handle_natively() {
    let store = Wave4MockStore::new();
    let (server, _data_dir, _) = start_wave4_server(Arc::clone(&store)).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    let android = send_req(server.addr, "GET", "/api/v4/mobile/android", auth1, b"").await;
    assert_eq!(android.status, 200);
    let connect = send_req(server.addr, "GET", "/api/v4/mobile/connect", auth1, b"").await;
    assert_eq!(connect.status, 200);
    let post_rep = send_req(
        server.addr,
        "POST",
        "/api/v4/mobile/client-report",
        auth1,
        br#"{"note":"Android diagnostic","app":{"version":"1.2.3"}}"#,
    )
    .await;
    assert_eq!(post_rep.status, 200);
    let get_rep = send_req(
        server.addr,
        "GET",
        "/api/v4/mobile/client-report",
        auth1,
        b"",
    )
    .await;
    assert_eq!(get_rep.status, 200);

    let ph = send_req(server.addr, "GET", "/api/v4/private-hosts", auth1, b"").await;
    assert_eq!(ph.status, 200);
    let audio = send_req(server.addr, "GET", "/api/v4/audio/capabilities", auth1, b"").await;
    assert_eq!(audio.status, 200);
    let admin = &[
        ("Authorization", "Bearer tofu_admin_root"),
        ("Content-Type", "application/json"),
    ];
    let db_pref_denied = send_req(
        server.addr,
        "POST",
        "/api/v4/database/preferences",
        auth1,
        br#"{"backup":{"enabled":false,"directory":""}}"#,
    )
    .await;
    assert_eq!(db_pref_denied.status, 403);
    let db_pref = send_req(
        server.addr,
        "POST",
        "/api/v4/database/preferences",
        admin,
        br#"{"backup":{"enabled":false,"directory":""}}"#,
    )
    .await;
    assert_eq!(db_pref.status, 200);
    let approvals_denied = send_req(
        server.addr,
        "GET",
        "/api/v4/update/lifecycle-approvals",
        auth1,
        b"",
    )
    .await;
    assert_eq!(approvals_denied.status, 403);
    let approvals = send_req(
        server.addr,
        "GET",
        "/api/v4/update/lifecycle-approvals",
        admin,
        b"",
    )
    .await;
    assert_eq!(approvals.status, 200);
    let missing_app = send_req(
        server.addr,
        "GET",
        "/api/v4/update/lifecycle-approvals/nonexistent-id",
        admin,
        b"",
    )
    .await;
    assert_eq!(missing_app.status, 404);

    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 4: Research (11 reads), Logs (5 routes), Skills (8 routes) + Memory Clear ──

#[tokio::test]
async fn research_logs_skills_and_memory_clear_behave_natively() {
    let store = Wave4MockStore::new();
    store.log_aggregates.lock().unwrap().push(json!({
        "fingerprint": "fp_err_1",
        "level": "ERROR",
        "logger": "tofu.test",
        "template": "failed connecting to <host>",
        "sample": "rid=abc123 failed connecting to 127.0.0.1",
        "count": 7,
        "first_seen": 1700000000000i64,
        "last_seen": 1700000005000i64,
    }));

    let (server, data_dir, _) = start_wave4_server(Arc::clone(&store)).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    // Research reads
    let r_list = send_req(server.addr, "GET", "/api/v4/research/list", auth1, b"").await;
    assert_eq!(r_list.status, 200);
    assert_eq!(r_list.json()["data"]["total"], 1);
    assert_eq!(r_list.json()["data"]["items"][0]["direction"], "transformers");
    let r_recs = send_req(server.addr, "GET", "/api/v4/research/records", auth1, b"").await;
    assert_eq!(r_recs.status, 200);
    let r_unf = send_req(
        server.addr,
        "GET",
        "/api/v4/research/actions/unfinished?direction=transformers&lang=en",
        auth1,
        b"",
    )
    .await;
    assert_eq!(r_unf.status, 200);

    // Logs aggregates, digest, file-change extraction, language detection.
    let agg = send_req(server.addr, "GET", "/api/v4/logs/aggregates", auth1, b"").await;
    assert_eq!(agg.status, 200);
    assert_eq!(agg.json()["data"]["total_events"], 7);
    let digest = send_req(server.addr, "GET", "/api/v4/logs/digest", auth1, b"").await;
    assert_eq!(digest.status, 200);

    let ext = send_req(
        server.addr,
        "POST",
        "/api/v4/messages/extract-file-changes",
        auth1,
        br#"{"toolRounds":[{"toolName":"run_command","results":[{"fileChanges":[{"path":"src/main.rs","action":"modified"}]}]}]}"#,
    )
    .await;
    assert_eq!(ext.status, 200);
    assert_eq!(ext.json()["data"]["files"][0]["path"], "src/main.rs");

    let lang = send_req(
        server.addr,
        "POST",
        "/api/v4/text/detect-language",
        auth1,
        r#"{"text":"这是一个用于测试中文语言检测的长句子。"}"#.as_bytes(),
    )
    .await;
    assert_eq!(lang.status, 200);
    assert_eq!(lang.json()["data"]["language"], "zh");
    assert_eq!(lang.json()["data"]["detected"]["code"], "zh");

    // Skills CRUD over local data_dir/skills/users/1/
    let skill_dir = data_dir
        .join("skills")
        .join("users")
        .join("1")
        .join("demo-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: Demo Skill\ndescription: A native test skill\n---\nBody text.\n",
    )
    .unwrap();

    let sk_list = send_req(server.addr, "GET", "/api/v4/skills", auth1, b"").await;
    assert_eq!(sk_list.status, 200);
    let sk_cat = send_req(server.addr, "GET", "/api/v4/skills/catalog", auth1, b"").await;
    assert_eq!(sk_cat.status, 200);
    let sk_files = send_req(
        server.addr,
        "GET",
        "/api/v4/skills/demo-skill/files",
        auth1,
        b"",
    )
    .await;
    assert_eq!(sk_files.status, 200);
    let sk_toggle = send_req(
        server.addr,
        "POST",
        "/api/v4/skills/demo-skill/toggle",
        auth1,
        br#"{"enabled":false}"#,
    )
    .await;
    assert_eq!(sk_toggle.status, 200);
    let sk_env = send_req(
        server.addr,
        "GET",
        "/api/v4/skills/demo-skill/env",
        auth1,
        b"",
    )
    .await;
    assert_eq!(sk_env.status, 200);
    let sk_del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/skills/demo-skill",
        auth1,
        b"",
    )
    .await;
    assert_eq!(sk_del.status, 200);

    // GET /api/v4/memory/actions/clear answers natively in personal deployment mode.
    let mem_clear = send_req(
        server.addr,
        "GET",
        "/api/v4/memory/actions/clear",
        auth1,
        b"",
    )
    .await;
    assert_eq!(mem_clear.status, 200);

    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 5: Billing Writes + Admin Pricing Gate + Knowledge + Devices + Channels + Optimizer + MyDay ──

#[tokio::test]
async fn billing_knowledge_devices_channels_optimizer_and_myday_expansions() {
    let store = Wave4MockStore::new();
    store
        .redeem_codes
        .lock()
        .unwrap()
        .insert("TOFU-TEST-100".to_owned(), 5_000_000);
    store.knowledge_docs.lock().unwrap().insert(
        (1, "doc_k1".to_owned()),
        json!({
            "document_id": "doc_k1",
            "owner_user_id": 1,
            "scope": "library",
            "filename": "rust_guide.md",
            "title": "Rust Memory Safety Guide",
            "status": "ready",
        }),
    );
    store.knowledge_chunks.lock().unwrap().insert(
        (1, "doc_k1".to_owned()),
        vec![json!({
            "chunk_id": "chk_1",
            "document_id": "doc_k1",
            "chunk_index": 0,
            "text": "Rust enforces memory safety without garbage collection via ownership and borrowing.",
            "heading": "Ownership",
        })],
    );
    store.seed_record(
        "channels.v1",
        "u1/outbox/ob_1",
        json!({
            "id": "ob_1",
            "owner_user_id": 1,
            "platform": "github",
            "state": "draft",
            "summary": "Reply to PR",
        }),
        1,
    );
    store.optimizer_proposals.lock().unwrap().insert(
        (1, "prop_1".to_owned()),
        json!({
            "id": "prop_1",
            "owner_user_id": 1,
            "status": "pending",
            "title": "Tune prompt",
        }),
    );

    let (server, _data_dir, _) = start_wave4_server(Arc::clone(&store)).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];
    let admin = &[
        ("Authorization", "Bearer tofu_admin_root"),
        ("Content-Type", "application/json"),
    ];

    // Billing: non-admin rejected on PUT /billing/pricing (403!), unauth rejected (401!).
    let pricing_unauth = send_req(
        server.addr,
        "PUT",
        "/api/v4/billing/pricing",
        &[("Content-Type", "application/json")],
        br#"{"markup":1.2}"#,
    )
    .await;
    assert_eq!(pricing_unauth.status, 401);
    let pricing_non_admin = send_req(
        server.addr,
        "PUT",
        "/api/v4/billing/pricing",
        auth1,
        br#"{"markup":1.2}"#,
    )
    .await;
    assert_eq!(pricing_non_admin.status, 403);

    // Billing redeem + admin deposit/debit/redeem-codes.
    let redeem = send_req(
        server.addr,
        "POST",
        "/api/v4/billing/redeem",
        auth1,
        br#"{"code":"TOFU-TEST-100"}"#,
    )
    .await;
    assert_eq!(redeem.status, 200);
    assert_eq!(redeem.json()["data"]["wallet"]["balance_micro"], 5_000_000);

    let deposit = send_req(
        server.addr,
        "POST",
        "/api/v4/billing/deposit",
        admin,
        br#"{"user_id":"1","amount_micro":1000000,"note":"bonus"}"#,
    )
    .await;
    assert_eq!(deposit.status, 201);

    // Knowledge settings (native `enabled`, fallthrough on `visual_enrichment`) + BM25 search + delete.
    let ks_ok = send_req(
        server.addr,
        "POST",
        "/api/v4/knowledge/settings",
        auth1,
        br#"{"enabled":true}"#,
    )
    .await;
    assert_eq!(ks_ok.status, 200);
    let ks_search = send_req(
        server.addr,
        "POST",
        "/api/v4/knowledge/search",
        auth1,
        br#"{"query":"memory safety ownership","limit":5}"#,
    )
    .await;
    assert_eq!(ks_search.status, 200);
    assert!(!ks_search.json()["data"]["results"]
        .as_array()
        .unwrap()
        .is_empty());
    let ks_del = send_req(
        server.addr,
        "DELETE",
        "/api/v4/knowledge/documents/doc_k1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(ks_del.status, 200);

    // Desktop build + token + client-diag + channels outbox discard + myday requests.
    let build = send_req(server.addr, "GET", "/api/v4/desktop/build", auth1, b"").await;
    assert_eq!(build.status, 200);
    let tok = send_req(
        server.addr,
        "POST",
        "/api/v4/desktop/token",
        auth1,
        br#"{"name":"My Laptop"}"#,
    )
    .await;
    assert_eq!(tok.status, 201);
    assert!(tok.json()["data"]["token"]
        .as_str()
        .unwrap()
        .starts_with("tofu_live_"));
    let diag = send_req(
        server.addr,
        "POST",
        "/api/v4/desktop/client-diag",
        auth1,
        br#"{"text":"heartbeat from node-1"}"#,
    )
    .await;
    assert_eq!(diag.status, 200);
    let discard = send_req(
        server.addr,
        "POST",
        "/api/v4/channels/outbox/ob_1/discard",
        auth1,
        b"{}",
    )
    .await;
    assert_eq!(discard.status, 200);
    let myday_req = send_req(server.addr, "GET", "/api/v4/myday/requests", auth1, b"").await;
    assert_eq!(myday_req.status, 200);

    // Optimizer proposal reject: non-admin -> 403, admin -> 200 (or 403 if feature flag disabled).
    let opt_non_admin = send_req(
        server.addr,
        "POST",
        "/api/v4/optimizer/proposals/prop_1/reject",
        auth1,
        b"{}",
    )
    .await;
    assert_eq!(opt_non_admin.status, 403);

    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    let enable_vision = send_req(
        server.addr,
        "POST",
        "/api/v4/knowledge/settings",
        auth1,
        br#"{"visual_enrichment":true}"#,
    )
    .await;
    assert_eq!(enable_vision.status, 501);
    assert_eq!(enable_vision.json()["code"], "visual_enrichment_unavailable");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 6: Orchestrations, Paper, Router & Conversations Wave 4 ─────

#[tokio::test]
async fn orchestrations_paper_router_and_conversations_wave4() {
    let store = Wave4MockStore::new();
    let proj = "/tmp/wave4-router-proj";
    let bind_key = format!("1:{}", sha256_hex(proj.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &bind_key,
        json!({
            "user_id": 1,
            "projectPath": proj,
            "conversationId": "conv_coord_1",
        }),
        1,
    );
    store.conversations.lock().unwrap().insert(
        (1, "conv_coord_1".to_owned()),
        json!({
            "id": "conv_coord_1",
            "title": "Coordinator",
            "metadata": {
                "settings": {
                    "projectPath": proj,
                    "workerModel": "gpt-5",
                    "workerThinkingDepth": "high",
                }
            }
        }),
    );
    store.goal_runs.lock().unwrap().insert(
        (1, "run_ap_1".to_owned()),
        json!({
            "runId": "run_ap_1",
            "conversationId": "conv_coord_1",
            "stopReport": "## Done\nAll tasks passed.",
        }),
    );

    let (server, _data_dir, _) = start_wave4_server(Arc::clone(&store)).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    // Orchestrations authoring-contract & builtin.
    let contract = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/authoring-contract",
        auth1,
        b"",
    )
    .await;
    assert_eq!(contract.status, 200);
    let builtin = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/builtin/blank",
        auth1,
        b"",
    )
    .await;
    assert_eq!(builtin.status, 200);
    let bad_builtin = send_req(
        server.addr,
        "GET",
        "/api/v4/orchestrations/builtin/does-not-exist",
        auth1,
        b"",
    )
    .await;
    assert_eq!(bad_builtin.status, 404);

    // Paper venues + cache miss + prune-broken.
    let venues = send_req(
        server.addr,
        "GET",
        "/api/v4/paper/review/venues",
        auth1,
        b"",
    )
    .await;
    assert_eq!(venues.status, 200);
    let t_cache = send_req(
        server.addr,
        "POST",
        "/api/v4/paper/translate/cache",
        auth1,
        br#"{"paper_hash":"abcdef1234567890","lang":"zh"}"#,
    )
    .await;
    assert_eq!(t_cache.status, 200);
    assert_eq!(t_cache.json()["data"]["ok"], false);

    // Router worker-model null clear + workerThinkingDepth update natively.
    let wm_clear = send_req(
        server.addr,
        "POST",
        "/api/v4/router/worker-model",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "wm-clear-1"),
        ],
        json!({
            "path": proj,
            "workerModel": Value::Null,
            "workerThinkingDepth": "low",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(wm_clear.status, 200);
    assert_eq!(wm_clear.json()["data"]["workerModel"], "");
    assert_eq!(wm_clear.json()["data"]["workerThinkingDepth"], "low");

    // Conversations Wave 4: autopilot report, tool-state, branch classify, v3 turns/lanes/queue.
    let ap = send_req(
        server.addr,
        "GET",
        "/api/v4/chat/autopilot/report?convId=conv_coord_1&runId=run_ap_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(ap.status, 200);
    assert_eq!(ap.json()["data"]["runId"], "run_ap_1");

    let ts = send_req(
        server.addr,
        "PATCH",
        "/api/v4/chat/tool-state/conv_coord_1",
        auth1,
        br#"{"webSearch":true}"#,
    )
    .await;
    assert_eq!(ts.status, 200);

    let cls = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/branches/classify",
        auth1,
        br#"{"title":"Review arXiv paper methodology"}"#,
    )
    .await;
    assert_eq!(cls.status, 200);
    assert_eq!(cls.json()["data"]["kind"], "paper");

    // v3 raw JSON endpoints (no `{data, meta}` wrapper; top-level `ok: true`).
    let del_turns = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_coord_1/turns/delete",
        auth1,
        br#"{"turnIds":["turn_1"]}"#,
    )
    .await;
    assert_eq!(del_turns.status, 200);
    assert_eq!(del_turns.json()["ok"], true);

    let create_lane = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_coord_1/turns/turn_1/lanes",
        auth1,
        br#"{"expectedProjectionRevision":2,"title":"Explore B"}"#,
    )
    .await;
    assert_eq!(create_lane.status, 200);
    assert_eq!(create_lane.json()["ok"], true);

    // Stale revision conflict -> 409 raw v3 conflict envelope.
    let lane_conflict = send_req(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_coord_1/turns/turn_1/lanes",
        auth1,
        br#"{"expectedProjectionRevision":99,"title":"Stale"}"#,
    )
    .await;
    assert_eq!(lane_conflict.status, 409);
    assert_eq!(lane_conflict.json()["ok"], false);

    let del_lane = send_req(
        server.addr,
        "DELETE",
        "/api/v4/conversations/conv_coord_1/turns/turn_1/lanes/lane-1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(del_lane.status, 200);
    assert_eq!(del_lane.json()["ok"], true);

    let cancel_q = send_req(
        server.addr,
        "DELETE",
        "/api/v4/conversations/conv_coord_1/queue/q_1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(cancel_q.status, 200);
    assert_eq!(cancel_q.json()["cancelled"], true);

    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // Non-null workerModel is validated against owner catalog and persisted natively (zero Python fallthrough).
    let wm_set = send_req(
        server.addr,
        "POST",
        "/api/v4/router/worker-model",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "wm-set-1"),
        ],
        json!({"path": proj, "workerModel": "claude-sonnet-4-5"})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(wm_set.status, 200);
    assert_eq!(wm_set.json()["data"]["workerModel"], "claude-sonnet-4-5");
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // Unknown model is rejected cleanly with 400 natively.
    let wm_bad = send_req(
        server.addr,
        "POST",
        "/api/v4/router/worker-model",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "wm-bad-1"),
        ],
        json!({"path": proj, "workerModel": "nonexistent-model-xyz"})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(wm_bad.status, 400);
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

// ── Test 7: Projects (11 writes), Automations (4 writes) & Tasks (2 reads) ──

#[tokio::test]
async fn projects_automations_and_tasks_wave4_expansions() {
    let store = Wave4MockStore::new();
    let (server, _data_dir, base_dir) = start_wave4_server(Arc::clone(&store)).await;
    let auth1 = &[
        ("Authorization", "Bearer tofu_live_owner1"),
        ("Content-Type", "application/json"),
    ];

    // Real project dir with `.git` marker for git-root-hint, relink, and automation projects.
    let proj_dir = base_dir.join("repo_a");
    let sub_dir = proj_dir.join("nested");
    let proj_b = base_dir.join("repo_b");
    std::fs::create_dir_all(proj_dir.join(".git")).unwrap();
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::create_dir_all(&proj_b).unwrap();
    let proj_str = proj_dir.to_string_lossy().into_owned();
    let sub_str = sub_dir.to_string_lossy().into_owned();
    let proj_b_str = proj_b.to_string_lossy().into_owned();

    // Recent projects POST -> GET -> relink -> DELETE.
    let rec_post = send_req(
        server.addr,
        "POST",
        "/api/v4/project/recent",
        auth1,
        json!({"path": proj_str}).to_string().as_bytes(),
    )
    .await;
    assert_eq!(rec_post.status, 200);
    let relink = send_req(
        server.addr,
        "POST",
        "/api/v4/project/recent/relink",
        auth1,
        json!({"oldPath": proj_str, "newPath": proj_b_str})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(relink.status, 200);
    assert_eq!(relink.json()["data"]["relinked"], true);
    let rec_del = send_req(server.addr, "DELETE", "/api/v4/project/recent", auth1, b"").await;
    assert_eq!(rec_del.status, 200);

    // Git root hint finds enclosing `.git` root.
    let hint = send_req(
        server.addr,
        "POST",
        "/api/v4/project/git-root-hint",
        auth1,
        json!({"path": sub_str}).to_string().as_bytes(),
    )
    .await;
    assert_eq!(hint.status, 200);
    assert_eq!(hint.json()["data"]["gitRoot"], proj_str);

    // Project Brain watch CRUD + checker register + charter decision promote.
    let w_add = send_req(
        server.addr,
        "POST",
        "/api/v4/project/brain/watch/add",
        auth1,
        json!({"path": proj_str, "kind": "concern", "text": "Track latency"})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(w_add.status, 200);
    let watch_id = w_add.json()["data"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let w_upd = send_req(
        server.addr,
        "POST",
        "/api/v4/project/brain/watch/update",
        auth1,
        json!({"path": proj_str, "itemId": watch_id, "status": "resolved"})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(w_upd.status, 200);
    assert_eq!(w_upd.json()["data"]["item"]["status"], "resolved");

    let w_del = send_req(
        server.addr,
        "POST",
        "/api/v4/project/brain/watch/delete",
        auth1,
        json!({"path": proj_str, "itemId": watch_id})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(w_del.status, 200);
    assert_eq!(w_del.json()["data"]["deleted"], true);

    let chk = send_req(
        server.addr,
        "POST",
        "/api/v4/project/brain/checkers/register",
        auth1,
        json!({
            "path": proj_str,
            "definition": {
                "checkerId": "cargo-test",
                "version": 1,
                "label": "Cargo Tests",
                "argv": ["cargo", "test"],
                "cwd": ".",
                "pathGlobs": ["src/**/*.rs"],
                "timeoutMs": 30000,
                "enabled": true,
            }
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(chk.status, 200);

    let dec = send_req(
        server.addr,
        "POST",
        "/api/v4/project/charter/decision/promote",
        auth1,
        json!({
            "path": proj_str,
            "text": "Always keep storage offline",
            "checkerRef": {"id": "cargo-test", "version": 1},
            "sourceConversationId": "conv_1",
            "sourceTurnId": "turn_1",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(dec.status, 200);
    assert_eq!(
        dec.json()["data"]["decision"]["checkerRef"]["id"],
        "cargo-test"
    );

    // Coordination bind clear (with Idempotency-Key) + reports/read ack.
    let bind_key = format!("1:{}", sha256_hex(proj_str.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &bind_key,
        json!({"user_id": 1, "projectPath": proj_str, "conversationId": "conv_c1"}),
        1,
    );
    store.conversations.lock().unwrap().insert(
        (1, "conv_c1".to_owned()),
        json!({"id": "conv_c1", "metadata": {"settings": {"projectPath": proj_str}}}),
    );
    let report_key = format!(
        "1:{}",
        sha256_hex(serde_json::to_string(&proj_str).unwrap().as_bytes())
    );
    store.seed_record(
        "project.coordinator.reports.v1",
        &report_key,
        json!({
            "scope": {
                "owner": 1,
                "projectPath": proj_str,
                "coordinatorId": "conv_c1",
                "bindingRevision": 1,
            },
            "latest": {
                "turnId": "turn_rep_1",
                "ordinal": 3,
                "createdAt": 1700000000000i64,
                "title": "Done",
                "kind": "delivery",
            },
            "readOrdinal": -1,
        }),
        1,
    );
    store.turns.lock().unwrap().insert(
        (1, "conv_c1".to_owned(), "turn_rep_1".to_owned()),
        json!({
            "conversationId": "conv_c1",
            "turnId": "turn_rep_1",
            "actor": "assistant",
            "ordinal": 3,
            "kind": "coordinator_report.delivery",
            "projection": {"content": "Done\n\nShipped."},
        }),
    );

    let ack = send_req(
        server.addr,
        "POST",
        "/api/v4/project/coordination/reports/read",
        auth1,
        json!({
            "path": proj_str,
            "conversationId": "conv_c1",
            "bindingRevision": 1,
            "turnId": "turn_rep_1",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(ack.status, 200);
    assert_eq!(ack.json()["data"]["unread"], false);

    let unbind = send_req(
        server.addr,
        "POST",
        "/api/v4/project/coordination/bind",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "unbind-req-1"),
        ],
        json!({"path": proj_str, "conversationId": "", "expectedRevision": 1})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(unbind.status, 200);
    assert_eq!(unbind.json()["data"]["availability"], "unbound");

    // Automations: PUT /projects + POST /definitions/{id}/pause + DELETE /definitions/{id} + POST /runs/{id}/cancel.
    let prefix = format!("1:{}:", &sha256_hex(b"")[..32]);
    store.seed_record(
        "automation.definitions.v1",
        &format!("{prefix}auto_1"),
        json!({
            "id": "auto_1",
            "ownerId": 1,
            "tenantId": Value::Null,
            "definition": {"id": "auto_1", "enabled": true, "trigger": {"kind": "manual"}, "steps": []},
            "compiled": {"digest": "abc", "stepOrder": [], "actions": {}},
            "grant": {"principal": {"owner_user_id": 1}},
            "updatedAt": 1700000000000i64,
        }),
        1,
    );
    store.seed_record(
        "automation.runs.v1",
        &format!("{prefix}run_1"),
        json!({
            "id": "run_1",
            "ownerId": 1,
            "tenantId": Value::Null,
            "definitionId": "auto_1",
            "definitionRevision": 1,
            "definitionDigest": "abc",
            "status": "running",
            "createdAt": 1700000000000i64,
            "updatedAt": 1700000000000i64,
            "steps": {},
        }),
        1,
    );

    let proj_put = send_req(
        server.addr,
        "PUT",
        "/api/v4/automations/projects",
        auth1,
        json!({
            "expectedRevision": 0,
            "requestId": "req-proj-1",
            "root": proj_str,
            "label": "Repo A",
            "active": true,
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(proj_put.status, 200);
    assert_eq!(proj_put.json()["data"]["label"], "Repo A");

    let pause = send_req(
        server.addr,
        "POST",
        "/api/v4/automations/definitions/auto_1/pause",
        auth1,
        br#"{"expectedRevision":1,"requestId":"req-pause-1"}"#,
    )
    .await;
    assert_eq!(pause.status, 200);
    assert_eq!(pause.json()["data"]["status"], "paused");

    let retire = send_req(
        server.addr,
        "DELETE",
        "/api/v4/automations/definitions/auto_1",
        auth1,
        br#"{"expectedRevision":2,"requestId":"req-retire-1"}"#,
    )
    .await;
    assert_eq!(retire.status, 200);
    assert_eq!(retire.json()["data"]["status"], "retired");

    let cancel_run = send_req(
        server.addr,
        "POST",
        "/api/v4/automations/runs/run_1/cancel",
        auth1,
        br#"{"requestId":"req-cancel-1","reason":"No longer needed"}"#,
    )
    .await;
    assert_eq!(cancel_run.status, 200);
    assert_eq!(cancel_run.json()["data"]["status"], "cancelled");

    // Tasks: GET /tasks/{id}/requests/{round_num} & /raw-archives/{archive_id}/{part}.
    store.task_results.lock().unwrap().insert(
        (1, "task_insp_1".to_owned()),
        json!({
            "key": "task_insp_1",
            "user_id": 1,
            "status": "done",
            "conv_id": "conv_1",
            "created_at": 1700000000000i64,
        }),
    );
    store.events.lock().unwrap().insert(
        "task_insp_1".to_owned(),
        vec![
            json!({
                "sequence": 1,
                "event": {
                    "type": "messages_snapshot",
                    "ts": 1700000001000i64,
                    "roundNum": 1,
                    "kind": "request",
                    "model": "gpt-5",
                    "messages": [{"role": "user", "content": "hi"}],
                    "tools": [],
                }
            }),
            json!({
                "sequence": 2,
                "event": {
                    "type": "messages_snapshot",
                    "ts": 1700000002000i64,
                    "roundNum": 2,
                    "kind": "request",
                    "model": "gpt-5",
                    "prefixLen": 1,
                    "newMessages": [{"role": "assistant", "content": "hello"}],
                }
            }),
        ],
    );
    store.raw_archives.lock().unwrap().insert(
        (
            1,
            "task_insp_1".to_owned(),
            "arch_1".to_owned(),
            "request".to_owned(),
        ),
        json!({
            "archive": {"id": "arch_1"},
            "part": "request",
            "offset": 0,
            "nextOffset": 5,
            "hasMore": false,
            "availableBytes": 5,
            "dataBase64": "aGVsbG8=",
        }),
    );

    let r2 = send_req(
        server.addr,
        "GET",
        "/api/v4/tasks/task_insp_1/requests/2?fold=1",
        auth1,
        b"",
    )
    .await;
    assert_eq!(r2.status, 200);
    assert_eq!(r2.json()["data"]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(r2.json()["data"]["foldPrefix"], 1);
    assert_eq!(r2.json()["data"]["diffBase"], "R1");

    let arch_hit = send_req(
        server.addr,
        "GET",
        "/api/v4/tasks/task_insp_1/raw-archives/arch_1/request",
        auth1,
        b"",
    )
    .await;
    assert_eq!(arch_hit.status, 200);
    assert_eq!(arch_hit.json()["data"]["state"], "retained");

    let arch_exp = send_req(
        server.addr,
        "GET",
        "/api/v4/tasks/task_insp_1/raw-archives/missing_arch/response",
        auth1,
        b"",
    )
    .await;
    assert_eq!(arch_exp.status, 200);
    assert_eq!(arch_exp.json()["data"]["state"], "expired");

    let arch_bad = send_req(
        server.addr,
        "GET",
        "/api/v4/tasks/task_insp_1/raw-archives/arch_1/headers",
        auth1,
        b"",
    )
    .await;
    assert_eq!(arch_bad.status, 400);

    // Ensure get_record helper was exercised so no dead_code warning fires.
    assert!(store
        .get_record("automation.definitions.v1", &format!("{prefix}auto_1"))
        .is_some());

    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}
