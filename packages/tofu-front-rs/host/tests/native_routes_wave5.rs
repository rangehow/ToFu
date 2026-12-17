//! Integration tests for Phase 5 Strangler Highway Wave 5 domains & write
//! expansion — covering all 123 newly migrated API v4 endpoints across 14 new
//! domain modules (`capabilities`, `uploads`, `translate`, `adapter`,
//! `providers`, `site_packs`, `auth_sources`, `mcp`, `client_support`,
//! `turn_review`, `proof`, `agents`, `oauth_accounts`, `user_context`) and 22
//! expanded Wave 1–4 modules (`meta`, `users`, `credentials`, `browser`,
//! `daily_report`, `config_surface`, `research`, `channels`,
//! `myday`, `artifacts`, `orchestrations`, `devices`, `automations`, `router`,
//! `tasks`, `mobile`, `logs`, `memory`, `conversations`, `paper`, `projects`):
//! - Full CRUD read/write lifecycles with zero upstream hits
//! - Multi-owner isolation & fail-closed AuthGate/scope/admin refusal (401/403)
//! - RFC 7807 error envelopes, weak ASCII-escaped ETags (`304`), strong ETags,
//!   byte Ranges (`206`/`416`), raw markdown/PNG/QR/PDF serving
//! - Dynamic proxy fallthrough verification for live-runtime/bridge/rendering cases.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::{AuthMode, AuthModeState};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use tofu_bytes_util::sha256_hex;

type PaperArtifactMap = HashMap<(i64, String, String), (Value, Vec<String>)>;

#[derive(Default)]
struct Wave5MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    attempts: Mutex<HashMap<(i64, String), Value>>,
    turn_images: Mutex<HashMap<(i64, String, String, i64), Value>>,
    active_workers: Mutex<Vec<Value>>,
    message_queues: Mutex<HashMap<(i64, String), Vec<Value>>>,
    artifacts: Mutex<HashMap<(i64, String), Value>>,
    paper_documents: Mutex<HashMap<(i64, String), Value>>,
    paper_artifacts: Mutex<PaperArtifactMap>,
    paper_reports: Mutex<HashMap<(i64, String, String), Value>>,
    paper_identities: Mutex<HashMap<(i64, String), Value>>,
    model_routing: Mutex<HashMap<i64, Value>>,
    credentials: Mutex<HashMap<String, Value>>,
    task_results: Mutex<HashMap<(i64, String), Value>>,
    events: Mutex<HashMap<String, Vec<Value>>>,
    research_artifacts: Mutex<HashMap<(i64, String, String), Value>>,
    catalog_page_limit: Mutex<Option<usize>>,
    wrap_catalog_page_metadata: Mutex<bool>,
    model_routing_secrets: Mutex<HashMap<(i64, String, String), Value>>,
    system_health_ready: Mutex<Option<bool>>,
    egress_agents: Mutex<HashMap<i64, String>>,
    round_directory_stale_seq: Mutex<Option<i64>>,
    scheduler_tasks: Mutex<HashMap<(i64, String), Value>>,
}

impl Wave5MockStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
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
}

impl ApiStoragePort for Wave5MockStore {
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
                if payload.contains_key("include_messages") {
                    return Err(RouteStorageError::new(
                        "database_protocol_error",
                        "conversation.get: does not accept include_messages; use derive_messages",
                        false,
                        None,
                        Some("conversation.get".to_owned()),
                    ));
                }
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let Some(doc) = self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id))
                    .cloned()
                else {
                    return Ok(Value::Null);
                };
                if let Some(window) = payload.get("message_window").and_then(Value::as_i64) {
                    let all_msgs = doc["messages"].as_array().cloned().unwrap_or_default();
                    let total = all_msgs.len() as i64;
                    let end = payload
                        .get("before_sequence")
                        .and_then(Value::as_i64)
                        .map(|b| b.clamp(0, total))
                        .unwrap_or(total);
                    let start = (end - window).max(0);
                    let slice = all_msgs[start as usize..end as usize].to_vec();
                    let mut out = doc;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("messages".to_owned(), Value::Array(slice));
                        obj.insert(
                            "message_page".to_owned(),
                            json!({"start": start, "end": end, "total_count": total}),
                        );
                    }
                    return Ok(out);
                }
                Ok(doc)
            }
            "conversation.turn_usage"
                if payload["conv_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("fixture-subscription-usage-")) =>
            {
                Ok(json!({
                    "turns": [{"apiRounds": [{
                        "providerId": "oauth_codex",
                        "subscriptionProvider": "codex",
                        "usageReceiptId": "fixture-shared-receipt",
                        "usage": {"input_tokens": 10, "output_tokens": 7},
                        "cost": {"costUsd": 0.125},
                        "requestTimestampMs": 1000,
                    }]}],
                }))
            }
            "conversation.turn_usage" if payload["conv_id"] == "fixture-account-usage" => {
                Ok(json!({"turns":[{"apiRounds":[
                    {
                        "providerId":"oauth_codex",
                        "subscriptionProvider":"codex",
                        "accountId":"oa_fixture",
                        "usageReceiptId":"fixture-account-present",
                        "usage":{"input_tokens":10,"output_tokens":6}
                    },
                    {
                        "providerId":"oauth_codex",
                        "subscriptionProvider":"codex",
                        "accountId":"oa_removed",
                        "usageReceiptId":"fixture-account-removed",
                        "usage":{"input_tokens":3,"output_tokens":1}
                    }
                ]}]}))
            }
            "conversation.turn_usage" => Ok(json!({"turns": []})),
            "conversation.list" => {
                let guard = self.conversations.lock().unwrap();
                let mut items: Vec<Value> = guard
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                items.sort_by(|a, b| {
                    let a_ts = a.get("updated_at").and_then(Value::as_i64).unwrap_or(0);
                    let b_ts = b.get("updated_at").and_then(Value::as_i64).unwrap_or(0);
                    let a_id = a.get("id").and_then(Value::as_str).unwrap_or("");
                    let b_id = b.get("id").and_then(Value::as_str).unwrap_or("");
                    (b_ts, b_id).cmp(&(a_ts, a_id))
                });
                if payload.get("catalog_page") == Some(&Value::Bool(true)) {
                    let before_ts = payload.get("before_updated_at").and_then(Value::as_i64);
                    let before_id = payload
                        .get("before_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let Some(ts) = before_ts {
                        items.retain(|v| {
                            let row_ts = v.get("updated_at").and_then(Value::as_i64).unwrap_or(0);
                            let row_id = v.get("id").and_then(Value::as_str).unwrap_or("");
                            (row_ts, row_id) < (ts, before_id)
                        });
                    }
                    let total_count = items.len();
                    let page_limit = self
                        .catalog_page_limit
                        .lock()
                        .unwrap()
                        .unwrap_or(usize::MAX);
                    let has_more = items.len() > page_limit;
                    items.truncate(page_limit);
                    if *self.wrap_catalog_page_metadata.lock().unwrap() {
                        items = items
                            .into_iter()
                            .map(|meta| {
                                json!({
                                    "metadata": meta,
                                    "messages": [],
                                    "source": "sidecar",
                                })
                            })
                            .collect();
                    }
                    Ok(json!({
                        "items": items,
                        "total_count": total_count,
                        "has_more": has_more,
                    }))
                } else if payload.get("ids").is_some() {
                    Ok(Value::Array(
                        items
                            .into_iter()
                            .map(|meta| json!({"metadata": meta}))
                            .collect(),
                    ))
                } else {
                    Ok(Value::Array(items))
                }
            }
            "conversation.search" => {
                let guard = self.conversations.lock().unwrap();
                let items: Vec<Value> = guard
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|((_, id), v)| {
                        json!({
                            "id": id,
                            "title": v.get("title").cloned().unwrap_or_else(|| json!("")),
                            "snippet": "matched snippet",
                            "updated_at": v.get("updated_at").cloned().unwrap_or_else(|| json!(0)),
                        })
                    })
                    .collect();
                Ok(json!({"items": items, "total_count": items.len(), "has_more": false}))
            }
            "turn.sync.page" => Ok(json!({"turns": [], "hasMore": false, "syncSequence": 0})),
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
            "turn.attempt.get" => {
                let attempt = payload["attempt_id"].as_str().unwrap_or_default();
                Ok(self
                    .attempts
                    .lock()
                    .unwrap()
                    .get(&(owner, attempt.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.image.get" => {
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
                let idx = payload
                    .get("image_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                Ok(self
                    .turn_images
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id, turn_id, idx))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.sync.snapshot" => {
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let Some(conv) = self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id.clone()))
                    .cloned()
                else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "Conversation not found",
                        false,
                        None,
                        None,
                    ));
                };
                Ok(json!({
                    "conversation": conv,
                    "settings": conv.get("settings").cloned().unwrap_or_else(|| json!({})),
                    "syncSequence": 1,
                    "authorityEpoch": "0123456789abcdef",
                    "headDigest": null,
                    "turns": [],
                    "lanes": [{"laneId": "main", "label": "Main"}],
                    "queuedMessages": [],
                    "hasMoreTurns": false,
                    "totalTurns": 0,
                }))
            }
            "worker_job.active.list" => {
                let rows: Vec<Value> = self
                    .active_workers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| {
                        r.get("user_id")
                            .or_else(|| r.get("userId"))
                            .and_then(Value::as_i64)
                            == Some(owner)
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "queue.list" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Value::Array(
                    self.message_queues
                        .lock()
                        .unwrap()
                        .get(&(owner, conv_id))
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "model_routing.get" => {
                let routing_owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        RouteStorageError::new(
                            "database_protocol_error",
                            "owner_user_id is required",
                            false,
                            None,
                            None,
                        )
                    })?;
                Ok(self
                    .model_routing
                    .lock()
                    .unwrap()
                    .get(&routing_owner)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "artifact.get" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let guard = self.artifacts.lock().unwrap();
                let found = if owner > 0 {
                    guard.get(&(owner, aid)).cloned()
                } else {
                    guard
                        .iter()
                        .find(|((_, id), _)| id == &aid)
                        .map(|(_, v)| v.clone())
                };
                Ok(found.unwrap_or(Value::Null))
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
                let conv = payload
                    .get("conv_id")
                    .or_else(|| payload.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let items: Vec<Value> = self
                    .artifacts
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), a)| {
                        *u == owner
                            && (conv.is_empty()
                                || a.get("conversationId").and_then(Value::as_str) == Some(conv))
                    })
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(items))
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
            "paper.document.resolve" => {
                let sources = payload
                    .get("sources")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let docs = self.paper_documents.lock().unwrap();
                let out: Vec<Value> = sources
                    .iter()
                    .map(|s| {
                        let mf = s.get("main_file").and_then(Value::as_str).unwrap_or("");
                        let pr = s.get("project_root").and_then(Value::as_str).unwrap_or("");
                        docs.iter()
                            .find(|((u, _), rec)| {
                                *u == owner
                                    && rec
                                        .get("source")
                                        .and_then(|rs| rs.get("main_file"))
                                        .and_then(Value::as_str)
                                        == Some(mf)
                                    && rec
                                        .get("source")
                                        .and_then(|rs| rs.get("project_root"))
                                        .and_then(Value::as_str)
                                        == Some(pr)
                            })
                            .map(|((_, id), _)| Value::String(id.clone()))
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                Ok(Value::Array(out))
            }
            "paper.document.current" => Ok(Value::Null),
            "paper.artifact.read" => {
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
                let seq = payload.get("sequence").and_then(Value::as_u64).unwrap_or(0) as usize;
                let guard = self.paper_artifacts.lock().unwrap();
                let Some((_, chunks)) = guard.get(&(owner, doc_id, build_id)) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "artifact chunk missing",
                        false,
                        None,
                        None,
                    ));
                };
                let Some(data) = chunks.get(seq) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "chunk seq missing",
                        false,
                        None,
                        None,
                    ));
                };
                Ok(json!({"data": data}))
            }
            "paper.report.get" => {
                let phash = payload
                    .get("paper_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let lang = payload
                    .get("lang")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .paper_reports
                    .lock()
                    .unwrap()
                    .get(&(owner, phash, lang))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "paper.library.identity" => {
                let phash = payload
                    .get("paper_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .paper_identities
                    .lock()
                    .unwrap()
                    .get(&(owner, phash))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "credential.get" => {
                let kid = payload
                    .get("credential_id")
                    .or_else(|| payload.get("key_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .credentials
                    .lock()
                    .unwrap()
                    .get(kid)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "task_results.get" => {
                let tid = payload
                    .get("task_id")
                    .or_else(|| payload.get("key"))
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
            "task_results.replay_get" => {
                let tid = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        RouteStorageError::new(
                            "database_protocol_error",
                            "key is required",
                            false,
                            None,
                            None,
                        )
                    })?
                    .to_owned();
                Ok(self
                    .task_results
                    .lock()
                    .unwrap()
                    .get(&(owner, tid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "event.list" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Array(
                    self.events
                        .lock()
                        .unwrap()
                        .get(tid)
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "research.artifact.get" => {
                let ph = payload
                    .get("paper_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let lk = payload
                    .get("lang_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .research_artifacts
                    .lock()
                    .unwrap()
                    .get(&(owner, ph, lk))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "research.workspace.get" | "project.dispatch.get" => Ok(Value::Null),
            "turn.timing_trace.list" | "task_results.summary_list" => Ok(json!({"records": []})),
            "task.list_by_conv" | "channel.outbox.list" | "project.dispatch.list" => {
                Ok(Value::Array(Vec::new()))
            }
            "channel.outbox.get" => Ok(Value::Null),
            "credential.exists" => Ok(json!({"exists": true})),
            "system.health" => {
                let ready = self.system_health_ready.lock().unwrap().unwrap_or(true);
                Ok(json!({
                    "contract": "tofu-db.system-health.v1",
                    "backend": "tofudb",
                    "ready": ready,
                }))
            }
            "system.schema_version" => Ok(json!({"schema_version": 1})),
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
                            "created_at": row
                                .get("created_at")
                                .cloned()
                                .unwrap_or_else(|| json!(1_700_000_000.0)),
                            "updated_at": row
                                .get("updated_at")
                                .cloned()
                                .unwrap_or_else(|| json!(1_700_000_000.0)),
                        })
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            "desktop.egress_agent.get" => {
                let pinned = self.egress_agents.lock().unwrap().get(&owner).cloned();
                Ok(match pinned {
                    Some(agent_id) => json!({"present": true, "agent_id": agent_id}),
                    None => json!({"present": false, "agent_id": ""}),
                })
            }
            "turn.sync.round_directory" => {
                if let Some(seq) = *self.round_directory_stale_seq.lock().unwrap() {
                    Ok(json!({
                        "conversationId": payload
                            .get("conversation_id")
                            .cloned()
                            .unwrap_or_else(|| json!("")),
                        "laneId": payload
                            .get("lane_id")
                            .cloned()
                            .unwrap_or_else(|| json!("main")),
                        "syncSeq": seq,
                        "stale": true,
                        "totalRounds": 1,
                        "offset": 0,
                        "entries": [],
                    }))
                } else {
                    Ok(Value::Null)
                }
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
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "model_routing.commit" => {
                let expected = payload
                    .get("expected_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let document = payload.get("document").cloned().unwrap_or(json!({}));
                let revision = expected + 1;
                self.model_routing.lock().unwrap().insert(
                    owner,
                    json!({
                        "revision": revision,
                        "updated_at": 1_700_000_000.0,
                        "document": document,
                    }),
                );
                Ok(json!({
                    "revision": revision,
                    "updated_at": 1_700_000_000.0,
                    "document": payload.get("document").cloned().unwrap_or(json!({})),
                }))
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
                if payload.contains_key(tofu_contracts::desktop_pairing::DETACH) {
                    let id = payload[tofu_contracts::desktop_pairing::DETACH]["credential_id"]
                        .as_str()
                        .unwrap();
                    let mut credentials = self.credentials.lock().unwrap();
                    let revoked = credentials.get(id).is_some_and(|row| {
                        row["owner_user_id"] == owner && row["scopes"] == json!(["agents:bridge"])
                    });
                    if revoked {
                        credentials.remove(id);
                    }
                    return Ok(
                        json!({"revoked":revoked,"revoked_credentials":if revoked { vec![id] } else { vec![] }}),
                    );
                }
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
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
                let existed = self.records.lock().unwrap().remove(&(ns, key)).is_some();
                Ok(json!({"deleted": existed}))
            }
            "conversation.create" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let settings = payload
                    .get("settings")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let now = payload
                    .get("created_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(1_700_000_000_000);
                let row = json!({
                    "id": conv_id,
                    "title": title,
                    "settings": settings,
                    "settingsVersion": 1,
                    "created_at": now,
                    "updated_at": now,
                    "msg_count": 0,
                });
                self.conversations
                    .lock()
                    .unwrap()
                    .insert((owner, conv_id), row.clone());
                Ok(row)
            }
            "conversation.settings.update" => {
                let conv_id = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        RouteStorageError::new(
                            "database_protocol_error",
                            "conv_id is required",
                            false,
                            None,
                            None,
                        )
                    })?
                    .to_owned();
                let mut guard = self.conversations.lock().unwrap();
                let Some(conv) = guard.get_mut(&(owner, conv_id)) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "Conversation not found",
                        false,
                        None,
                        None,
                    ));
                };
                let new_settings = payload
                    .get("updates")
                    .or_else(|| payload.get("settings"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if let Some(obj) = conv.as_object_mut() {
                    obj.insert("settings".to_owned(), new_settings.clone());
                    let next_ver = obj
                        .get("settingsVersion")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        + 1;
                    obj.insert("settingsVersion".to_owned(), Value::from(next_ver));
                }
                Ok(json!({"applied": true, "missing": false, "settings": new_settings}))
            }
            "turn.perception.record" => Ok(json!({
                "turnId": payload.get("turn_id").cloned().unwrap_or(Value::Null),
                "conversationId": payload.get("conversation_id").cloned().unwrap_or(Value::Null),
                "recorded": true,
            })),
            "turn.projection.update" => Ok(json!({
                "turnId": payload.get("turn_id").cloned().unwrap_or(Value::Null),
                "conversationId": payload.get("conversation_id").cloned().unwrap_or(Value::Null),
                "projectionRevision": 2,
                "syncSeq": 2,
            })),
            "turn.append_settled" => Ok(json!({
                "conversationId": payload.get("conversation_id").cloned().unwrap_or(Value::Null),
                "turnId": payload.get("turn_id").cloned().unwrap_or_else(|| json!("turn_settled_1")),
                "syncSeq": 3,
                "turn": {
                    "turnId": payload.get("turn_id").cloned().unwrap_or_else(|| json!("turn_settled_1")),
                    "kind": payload.get("kind").cloned().unwrap_or_else(|| json!("assistant")),
                },
            })),
            "paper.document.register" => {
                let source = payload.get("source").cloned().unwrap_or_else(|| json!({}));
                if source.get("source").and_then(Value::as_str) == Some("research") {
                    let ph = source
                        .get("paper_hash")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let doc_id = source
                        .get("document_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !self
                        .paper_documents
                        .lock()
                        .unwrap()
                        .contains_key(&(owner, doc_id.to_owned()))
                    {
                        return Err(RouteStorageError::new(
                            "database_not_found",
                            format!("research paper {ph} missing"),
                            false,
                            None,
                            None,
                        ));
                    }
                    let rec = self
                        .paper_documents
                        .lock()
                        .unwrap()
                        .get(&(owner, doc_id.to_owned()))
                        .cloned()
                        .unwrap();
                    return Ok(rec);
                }
                let doc_id = sha256_hex(
                    format!(
                        "{owner}:{}",
                        source
                            .get("main_file")
                            .and_then(Value::as_str)
                            .unwrap_or("main.tex")
                    )
                    .as_bytes(),
                );
                let mut src_with_id = source.as_object().cloned().unwrap_or_default();
                src_with_id.insert("document_id".to_owned(), Value::String(doc_id.clone()));
                let rec = json!({
                    "document_id": doc_id,
                    "source": Value::Object(src_with_id),
                    "generation": 1,
                    "status": "idle",
                    "receipt": Value::Null,
                    "reading": Value::Null,
                    "reading_revision": 0,
                });
                self.paper_documents
                    .lock()
                    .unwrap()
                    .insert((owner, doc_id), rec.clone());
                Ok(rec)
            }
            "paper.document.reading" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.paper_documents.lock().unwrap();
                let Some(rec) = guard.get_mut(&(owner, doc_id)) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "document not found",
                        false,
                        None,
                        None,
                    ));
                };
                let cur = rec
                    .get("reading_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let exp = payload
                    .get("expected_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                if cur != exp {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "reading revision conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let next = cur + 1;
                let state = payload.get("state").cloned().unwrap_or(Value::Null);
                let obj = rec.as_object_mut().unwrap();
                obj.insert("reading".to_owned(), state.clone());
                obj.insert("reading_revision".to_owned(), Value::from(next));
                Ok(json!({"revision": next, "state": state}))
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
                let guard = self.paper_artifacts.lock().unwrap();
                let Some((receipt, _)) = guard.get(&(owner, doc_id, build_id)) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "Retained build not found",
                        false,
                        None,
                        None,
                    ));
                };
                Ok(json!({
                    "retained": op != "release",
                    "receipt": receipt,
                }))
            }
            "credential.revoke" => {
                let kid = payload.get("key_id").and_then(Value::as_str).unwrap_or("");
                let removed = self.credentials.lock().unwrap().remove(kid).is_some();
                Ok(json!({"revoked": removed}))
            }
            "automation.run.trigger" => Ok(json!({
                "run": {
                    "key": "run_key_1",
                    "value": {
                        "contract": "tofu.automation-run/v1",
                        "id": "run_1",
                        "definitionId": payload.get("definition_id").cloned().unwrap_or(Value::Null),
                        "status": "queued",
                    },
                    "version": 1,
                }
            })),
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
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let updated_at = payload
                    .get("updated_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(1_700_000_000.0);
                self.model_routing_secrets.lock().unwrap().insert(
                    (owner, tenant_id, reference.clone()),
                    Value::Object(payload.clone()),
                );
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
            "desktop.egress_agent.initialize" | "desktop.egress_agent.set" => {
                let agent_id = payload
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.egress_agents
                    .lock()
                    .unwrap()
                    .insert(owner, agent_id.clone());
                Ok(json!({"agent_id": agent_id}))
            }
            "artifact.create" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut row = payload.clone();
                row.insert("id".to_owned(), Value::String(aid.clone()));
                if let Some(cid) = payload.get("conv_id").cloned() {
                    row.entry("conversationId".to_owned()).or_insert(cid);
                }
                row.entry("version".to_owned()).or_insert(json!(1));
                let val = Value::Object(row);
                self.artifacts
                    .lock()
                    .unwrap()
                    .insert((owner, aid), val.clone());
                Ok(json!({ "artifact": val }))
            }
            "scheduler.task.ensure" => {
                let tid = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut row = payload.clone();
                row.insert("id".to_owned(), Value::String(tid.clone()));
                let val = Value::Object(row);
                self.scheduler_tasks
                    .lock()
                    .unwrap()
                    .insert((owner, tid), val.clone());
                Ok(val)
            }
            "scheduler.task.update" => {
                let tid = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.scheduler_tasks.lock().unwrap();
                let entry = guard
                    .entry((owner, tid.clone()))
                    .or_insert_with(|| json!({ "id": tid }));
                if let Some(obj) = entry.as_object_mut() {
                    for (k, v) in payload {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                Ok(entry.clone())
            }
            "automation.run.approve" => Ok(json!({
                "run": {
                    "key": "run_key_1",
                    "value": {
                        "contract": "tofu.automation-run/v1",
                        "id": "run_1",
                        "status": "approved",
                    },
                    "version": 2,
                }
            })),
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
        let limited_scopes: std::collections::BTreeSet<String> =
            ["conversations"].into_iter().map(str::to_owned).collect();
        tokens.insert(
            "tofu_live_noscope".to_owned(),
            AuthContext {
                key_id: "key_limited".to_owned(),
                name: "Limited".to_owned(),
                scopes: limited_scopes,
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: "usr_1".to_owned(),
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
        let mut other_admin = tokens["tofu_admin_root"].clone();
        other_admin.owner_user_id = Some(2);
        other_admin.account_user_id = "usr_2".to_owned();
        tokens.insert("tofu_admin_other".to_owned(), other_admin);
        let mut tenant_admin = tokens["tofu_admin_root"].clone();
        tenant_admin.tenant_id = Some("tenant_fixture".to_owned());
        tokens.insert("tofu_admin_tenant".to_owned(), tenant_admin);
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

async fn start_wave5_server(store: Arc<Wave5MockStore>) -> (TestServer, PathBuf, PathBuf) {
    start_wave5_server_in_mode(store, AuthMode::Private).await
}

async fn start_wave5_server_in_mode(
    store: Arc<Wave5MockStore>,
    mode: AuthMode,
) -> (TestServer, PathBuf, PathBuf) {
    start_wave5_server_with_execution(store, mode, None).await
}

async fn start_wave5_server_with_execution(
    store: Arc<Wave5MockStore>,
    mode: AuthMode,
    execution: Option<tofu_front_host::routes::execution::SharedTaskExecutionPort>,
) -> (TestServer, PathBuf, PathBuf) {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let base_dir = std::env::temp_dir().join(format!("tofu-wave5-test-{}-{n}", std::process::id()));
    let data_dir = base_dir.join("data");
    let config_dir = data_dir.join("config");
    let uploads_dir = base_dir.join("uploads");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&uploads_dir).unwrap();

    let mode_provider = Arc::new(move || AuthModeState {
        mode,
        since: 0.0,
        set_by: "env".to_owned(),
        source: "env",
    });
    let auth_gate = Arc::new(AuthGate::with_policy(
        MockValidator::standard(),
        mode,
        false,
    ));
    let mut routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(mode_provider)
        .with_data_dir(&data_dir);
    if let Some(execution) = execution {
        routes = routes.with_task_execution(execution);
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: addr,
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
    })
    .unwrap()
    .with_auth(auth_gate)
    .with_native_routes(routes);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(listener, host, rx).await;
    });

    (
        TestServer {
            addr,
            shutdown: Some(tx),
            _base_dir: base_dir,
        },
        data_dir,
        uploads_dir,
    )
}

struct RawResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl RawResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "invalid json (status={}): {e}\nbody={}",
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
) -> RawResponse {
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
        .expect("http response separator");
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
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
    let body_bytes = raw[split + 4..].to_vec();
    RawResponse {
        status,
        headers: resp_headers,
        body: body_bytes,
    }
}

async fn send(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> RawResponse {
    send_body(addr, method, path, headers, b"").await
}

const AUTH1: (&str, &str) = ("Authorization", "Bearer tofu_live_owner1");
const AUTH2: (&str, &str) = ("Authorization", "Bearer tofu_live_owner2");
const ADMIN: (&str, &str) = ("Authorization", "Bearer tofu_admin_root");
const ADMIN2: (&str, &str) = ("Authorization", "Bearer tofu_admin_other");
const NOSCOPE: (&str, &str) = ("Authorization", "Bearer tofu_live_noscope");

fn assert_rfc7807_problem(resp: &RawResponse, expected_status: u16, expected_code: &str) -> Value {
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
async fn codex_device_login_publishes_only_the_owned_private_credential() {
    use tofu_front_host::routes::execution::{
        CodexDeviceRequest, CodexRefreshFuture, TaskExecutionPort,
    };

    const TOKEN: &str =
        "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC10ZXN0In19.fixture";
    #[derive(Default)]
    struct Provider(AtomicUsize, tokio::sync::Notify, tokio::sync::Notify);
    impl TaskExecutionPort for Provider {
        fn start_task(
            &self,
            _: i64,
            _: &Value,
        ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
            unreachable!("unexpected task request during device sign-in")
        }

        fn abort_task(
            &self,
            _: i64,
            _: &str,
        ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
            unreachable!("unexpected task cancellation during device sign-in")
        }

        fn codex_device_request(
            &self,
            owner: i64,
            request: CodexDeviceRequest,
        ) -> CodexRefreshFuture<'_> {
            Box::pin(async move {
                assert_eq!(owner, 1);
                self.0.fetch_add(1, Ordering::SeqCst);
                let payload = match request {
                    CodexDeviceRequest::Start => json!({
                        "user_code":"device-code","device_auth_id":"private-device-id","interval":1,
                    }),
                    CodexDeviceRequest::Poll {
                        device_auth_id,
                        user_code,
                    } => {
                        assert_eq!(device_auth_id, "private-device-id");
                        assert_eq!(user_code, "device-code");
                        self.1.notified().await;
                        json!({"authorization_code":"fixture-code","code_verifier":"fixture-verifier"})
                    }
                    CodexDeviceRequest::Exchange { form } => {
                        let fields = url::form_urlencoded::parse(&form).collect::<HashMap<_, _>>();
                        assert_eq!(
                            fields["redirect_uri"],
                            "https://auth.openai.com/deviceauth/callback"
                        );
                        assert_eq!(fields["grant_type"], "authorization_code");
                        assert_eq!(fields["code"], "fixture-code");
                        assert_eq!(fields["code_verifier"], "fixture-verifier");
                        self.2.notify_waiters();
                        json!({"access_token":TOKEN,"id_token":TOKEN,"refresh_token":"fixture-refresh","expires_in":3600})
                    }
                };
                Ok((http::StatusCode::OK, payload))
            })
        }
    }
    let provider = Arc::new(Provider::default());
    let (server, data, _) = start_wave5_server_with_execution(
        Wave5MockStore::new(),
        AuthMode::Open,
        Some(provider.clone()),
    )
    .await;
    let post_headers = [
        ("Content-Type", "application/json"),
        ("Sec-Fetch-Site", "same-origin"),
    ];
    let browser = [("Sec-Fetch-Site", "same-origin")];
    let post_path = "/api/v4/oauth/device-login";
    let read_path = "/api/v4/oauth/device-login?provider=codex";
    let kimi = send_body(
        server.addr,
        "POST",
        post_path,
        &post_headers,
        br#"{"provider":"kimi"}"#,
    )
    .await;
    assert_eq!(kimi.status, 501);
    assert_eq!(kimi.json()["code"], "device_login_unavailable");
    assert!(kimi.json()["detail"]
        .as_str()
        .unwrap()
        .contains("Kimi Code API key"));
    let directory = send(server.addr, "GET", "/api/v4/oauth/subscriptions", &[ADMIN])
        .await
        .json();
    let kimi = directory["data"]["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["provider"] == "kimi")
        .unwrap();
    let methods = kimi["access_methods"].as_array().unwrap();
    assert!(methods
        .iter()
        .any(|method| method["method"] == "oauth" && method["availability"] == "planned"));
    assert!(methods
        .iter()
        .any(|method| method["method"] == "plan_key" && method["availability"] == "available"));
    let body = br#"{"provider":"codex"}"#;
    let foreign = send_body(
        server.addr,
        "POST",
        post_path,
        &[post_headers[0], post_headers[1], AUTH2],
        body,
    )
    .await;
    assert_eq!(foreign.status, 403);
    let tenant = send_body(
        server.addr,
        "POST",
        post_path,
        &[
            post_headers[0],
            post_headers[1],
            ("Authorization", "Bearer tofu_admin_tenant"),
        ],
        body,
    )
    .await;
    assert_eq!(tenant.status, 403);
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    let started = send_body(server.addr, "POST", post_path, &post_headers, body).await;
    assert_eq!(started.status, 200, "{}", started.text());
    assert_eq!(started.json()["data"]["user_code"], "device-code");
    assert_eq!(started.headers["cache-control"], "no-store");
    assert!(!started.text().contains("private-device-id"));
    let foreign_denied = send_body(server.addr, "GET", read_path, &[browser[0], AUTH2], &[]).await;
    assert_eq!(foreign_denied.status, 403);
    let foreign = send_body(server.addr, "GET", read_path, &[browser[0], ADMIN2], &[]).await;
    assert_eq!(foreign.json()["data"]["status"], "idle");
    let waiting = send_body(server.addr, "GET", read_path, &browser, &[]).await;
    assert_eq!(waiting.json()["data"]["status"], "waiting_callback");
    assert!(!waiting.text().contains("private-device-id"));
    assert_eq!(waiting.headers["cache-control"], "no-store");
    let exchanged = provider.2.notified();
    provider.1.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        exchanged.await;
        loop {
            let status = send_body(server.addr, "GET", read_path, &browser, &[]).await;
            if status.json()["data"]["status"] == "success" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Codex device confirmation");
    let path = data.join("config/oauth/codex.json");
    let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["owner_user_id"], 1);
    assert_eq!(stored["account_id"], "acct-test");
    assert_eq!(stored["access_token"], TOKEN);
    assert_eq!(provider.0.load(Ordering::SeqCst), 3);
    let status = send_body(
        server.addr,
        "GET",
        "/api/v4/oauth/status?provider=codex",
        &browser,
        &[],
    )
    .await;
    assert_eq!(status.json()["data"]["authenticated"], true);
    assert!(!status.text().contains(TOKEN));
    let logout = send_body(
        server.addr,
        "POST",
        "/api/oauth/logout",
        &post_headers,
        body,
    )
    .await;
    assert_eq!(logout.status, 200, "{}", logout.text());
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn oauth_status_projects_only_a_verified_owned_codex_record() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    const ACCESS_TOKEN: &str =
        "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC10ZXN0In19.fixture";
    let store = Wave5MockStore::new();
    let (server, data_dir, _) = start_wave5_server(Arc::clone(&store)).await;
    let oauth_dir = data_dir.join("config").join("oauth");
    std::fs::create_dir_all(&oauth_dir).unwrap();
    let token_file = oauth_dir.join("codex.json");
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&token_file)
        .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut record = json!({
        "account_id": "acct-test",
        "email": "personal@example.invalid",
        "access_token": ACCESS_TOKEN,
        "expire": now + 1800,
    });
    file.write_all(record.to_string().as_bytes()).unwrap();
    drop(file);
    let path = "/api/v4/oauth/status?provider=codex";
    let active = send(server.addr, "GET", path, &[ADMIN]).await;
    assert_eq!(active.status, 200, "{}", active.text());
    assert_eq!(active.json()["data"]["authenticated"], true);
    assert_eq!(active.json()["data"]["logged_in"], true);
    assert_eq!(active.json()["data"]["provider_ready"], false);
    assert_eq!(active.json()["data"]["email"], "personal@example.invalid");
    assert_eq!(
        active.json()["data"]["expires_at"].as_f64(),
        Some((now + 1800) as f64)
    );
    assert!(!active.text().contains(ACCESS_TOKEN));
    let all = send(server.addr, "GET", "/api/v4/oauth/status", &[ADMIN]).await;
    assert_eq!(all.json()["data"]["codex"], active.json()["data"]);

    let cache_dir = data_dir.join("runtime-catalog-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join("antigravity_u1.json"),
        json!({
            "subscription": "antigravity",
            "models": [
                {"id": "fixture-model", "name": "Fixture model"},
                {"id": "fixture-model", "name": "Duplicate"},
                {"id": ""},
            ],
        })
        .to_string(),
    )
    .unwrap();
    let directory_path = "/api/v4/oauth/subscriptions";
    let codex_subscription = |directory: &Value| {
        let codex = directory["data"]["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["provider"] == "codex")
            .unwrap();
        (
            codex["connected"].as_bool().unwrap(),
            codex["account_count"].as_u64().unwrap(),
            codex["ready_account_count"].as_u64().unwrap(),
        )
    };
    let directory = send(server.addr, "GET", directory_path, &[ADMIN]).await;
    assert_eq!(directory.status, 200, "{}", directory.text());
    assert_eq!(codex_subscription(&directory.json()), (true, 1, 1));
    assert!(!directory.text().contains(ACCESS_TOKEN));
    let cached_models = |directory: &Value| {
        directory["data"]["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["provider"] == "antigravity")
            .unwrap()["model_count"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(cached_models(&directory.json()), 0);
    let inventory_path = "/api/v4/oauth/accounts?provider=codex";
    let inventory = send(server.addr, "GET", inventory_path, &[ADMIN]).await;
    assert_eq!(inventory.status, 200, "{}", inventory.text());
    assert_eq!(inventory.json()["data"]["accounts"], json!([]));
    assert_eq!(inventory.json()["data"]["usage"]["source"], "local_record");

    record["expire"] = json!(now - 1);
    std::fs::write(&token_file, record.to_string()).unwrap();
    let expired = send(server.addr, "GET", path, &[ADMIN]).await.json();
    assert_eq!(expired["data"]["authenticated"], false);
    assert_eq!(expired["data"]["access_token_expired"], true);
    let directory = send(server.addr, "GET", directory_path, &[ADMIN])
        .await
        .json();
    assert_eq!(codex_subscription(&directory), (true, 1, 0));

    record["expire"] = json!(now + 1800);
    record["owner_user_id"] = json!(2);
    std::fs::write(&token_file, record.to_string()).unwrap();
    let foreign = send(server.addr, "GET", path, &[ADMIN]).await.json();
    assert_eq!(foreign["data"]["authenticated"], false);
    assert!(foreign["data"]["email"].is_null());
    let directory = send(server.addr, "GET", directory_path, &[ADMIN])
        .await
        .json();
    assert_eq!(codex_subscription(&directory), (false, 0, 0));

    record["owner_user_id"] = json!(1);
    record["account_id"] = json!("wrong-account");
    std::fs::write(&token_file, record.to_string()).unwrap();
    let unproved = send(server.addr, "GET", path, &[ADMIN]).await.json();
    assert_eq!(unproved["data"]["authenticated"], false);
    assert!(unproved["data"]["email"].is_null());

    let owned_account = json!({
        "provider": "codex",
        "method": "oauth",
        "account_id": "oa_fixture",
        "is_default": true,
        "expires_at": now + 1800,
        "secret_reference": "fixture-private-reference",
    });
    let cli_account = json!({
        "provider": "antigravity",
        "method": "local_cli",
        "account_id": "oa_cli_fixture",
        "is_default": true,
        "expires_at": now + 1800,
    });
    store.model_routing.lock().unwrap().insert(
        1,
        json!({
            "revision": 9,
            "document": {"subscription_accounts": [owned_account, cli_account]},
        }),
    );
    let directory = send(server.addr, "GET", directory_path, &[ADMIN])
        .await
        .json();
    assert_eq!(directory["data"]["revision"], 9);
    assert_eq!(codex_subscription(&directory), (true, 1, 1));
    assert_eq!(cached_models(&directory), 1);
    let inventory = send(server.addr, "GET", inventory_path, &[ADMIN]).await;
    assert_eq!(inventory.status, 200, "{}", inventory.text());
    let data = &inventory.json()["data"];
    assert_eq!(data["revision"], 9);
    assert_eq!(data["default_account_id"], "oa_fixture");
    assert_eq!(data["accounts"][0]["status"], "authorized");
    assert_eq!(data["usage"]["accounts"]["oa_fixture"]["requests"], 0);
    assert!(!inventory.text().contains("fixture-private-reference"));
    store.conversations.lock().unwrap().insert(
        (1, "fixture-account-usage".to_owned()),
        json!({"id": "fixture-account-usage", "updated_at": now}),
    );
    let inventory = send(server.addr, "GET", inventory_path, &[ADMIN]).await;
    assert_eq!(inventory.status, 200, "{}", inventory.text());
    assert_eq!(
        inventory.json()["data"]["accounts"][0]["account_id"],
        "oa_fixture"
    );
    let data = inventory.json();
    let usage = &data["data"]["usage"];
    assert_eq!(usage["conversationsScanned"], 1);
    assert_eq!(usage["accounts"]["oa_fixture"]["requests"], 1);
    assert_eq!(usage["accounts"]["oa_fixture"]["tokens"], 16);
    assert_eq!(usage["unknown"]["requests"], 1);
    assert_eq!(usage["unknown"]["tokens"], 4);
    assert!(usage["accounts"].get("oa_removed").is_none());
    let tenant = send(
        server.addr,
        "GET",
        inventory_path,
        &[("Authorization", "Bearer tofu_admin_tenant")],
    )
    .await
    .json();
    assert_eq!(tenant["data"]["usage"]["status"], "unavailable");
    assert!(tenant["data"]["usage"]["accounts"].is_null());
    store.model_routing.lock().unwrap().get_mut(&1).unwrap()["document"]["subscription_accounts"]
        [0]["expires_at"] = json!(now - 1);
    let expired_inventory = send(server.addr, "GET", inventory_path, &[ADMIN])
        .await
        .json();
    assert_eq!(
        expired_inventory["data"]["accounts"][0]["status"],
        "needs_reauth"
    );
    let foreign_directory = send(
        server.addr,
        "GET",
        directory_path,
        &[("Authorization", "Bearer tofu_admin_other")],
    )
    .await
    .json();
    assert_eq!(codex_subscription(&foreign_directory), (false, 0, 0));
    assert_eq!(cached_models(&foreign_directory), 0);
    let foreign_inventory = send(
        server.addr,
        "GET",
        inventory_path,
        &[("Authorization", "Bearer tofu_admin_other")],
    )
    .await
    .json();
    assert_eq!(foreign_inventory["data"]["accounts"], json!([]));
}

#[tokio::test]
async fn oauth_tier_preferences_write_only_the_current_owned_revision() {
    let store = Wave5MockStore::new();
    let (server, _, _) = start_wave5_server(Arc::clone(&store)).await;
    let path = "/api/v4/oauth/accounts/commands";
    let picked = br#"{"action":"select_tier","provider":"opencode_go","tier":"Go Plus","expected_revision":0}"#;
    let invalid = br#"{"action":"select_tier","provider":"opencode_go","tier":"absent","expected_revision":0}"#;
    let stale = br#"{"action":"clear_tier","provider":"opencode_go","expected_revision":0}"#;
    let clear = br#"{"action":"clear_tier","provider":"opencode_go","expected_revision":1}"#;

    let rejected = send_body(server.addr, "POST", path, &[ADMIN, JSON_CT], invalid).await;
    assert_eq!(rejected.status, 400, "{}", rejected.text());
    assert_eq!(rejected.json()["code"], "subscription_tier_invalid");
    assert!(store.model_routing.lock().unwrap().is_empty());

    let selected = send_body(server.addr, "POST", path, &[ADMIN, JSON_CT], picked).await;
    assert_eq!(selected.status, 200, "{}", selected.text());
    assert_eq!(selected.json()["data"]["revision"], 1);
    let conflict = send_body(server.addr, "POST", path, &[ADMIN, JSON_CT], stale).await;
    assert_eq!(conflict.status, 409, "{}", conflict.text());

    let cleared = send_body(server.addr, "POST", path, &[ADMIN, JSON_CT], clear).await;
    assert_eq!(cleared.status, 200, "{}", cleared.text());
    assert_eq!(cleared.json()["data"]["revision"], 2);
    let saved = store.model_routing.lock().unwrap();
    assert_eq!(
        saved[&1]["document"]["subscription_tiers"].get("opencode_go"),
        Some(&Value::Null),
    );
}

#[tokio::test]
async fn oauth_plan_quotas_name_missing_readings_for_owned_accounts() {
    let store = Wave5MockStore::new();
    store.model_routing.lock().unwrap().insert(1, json!({
        "revision":1,
        "document":{
            "provider_accesses":[
                {"provider_id":"bailian_token_plan","provider_access_id":"token-plan"},
                {"provider_id":"opencode_go","provider_access_id":"go-plan"}
            ],
            "credentials":[
                {"provider_access_id":"token-plan","credential_id":"fixture-token","enabled":true},
                {"provider_access_id":"go-plan","credential_id":"fixture-go","enabled":true}
            ]
        }
    }));
    let (server, _, _) = start_wave5_server(Arc::clone(&store)).await;
    let path = "/api/v4/oauth/usage/quotas";
    let answer = send(server.addr, "GET", path, &[ADMIN]).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let reply = answer.json();
    let quotas = &reply["data"]["planQuotas"];
    let bailian = &quotas["bailian_token_plan"];
    assert_eq!(bailian["status"], "unavailable");
    assert_eq!(bailian["reason"], "account_credential_required");
    let id = tofu_oauth::accounts::account_id_for_credential("bailian_token_plan", "fixture-token");
    assert_eq!(bailian["accounts"][id]["reason"], bailian["reason"]);
    let go = &quotas["opencode_go"];
    assert_eq!(go["status"], "unavailable");
    assert_eq!(go["reason"], "credential_unavailable");
    let foreign = send(
        server.addr,
        "GET",
        path,
        &[("Authorization", "Bearer tofu_admin_other")],
    )
    .await;
    assert_eq!(foreign.status, 200, "{}", foreign.text());
    assert_eq!(foreign.json()["data"]["planQuotas"], json!({}));
}

#[tokio::test]
async fn oauth_usage_deduplicates_owned_native_conversation_receipts() {
    let store = Wave5MockStore::new();
    {
        let mut conversations = store.conversations.lock().unwrap();
        for id in [
            "fixture-subscription-usage-first",
            "fixture-subscription-usage-second",
        ] {
            conversations.insert((1, id.to_owned()), json!({"id": id, "updated_at": 1000}));
        }
    }
    let (server, data_dir, _) = start_wave5_server(Arc::clone(&store)).await;
    let oauth = data_dir.join("config").join("oauth");
    std::fs::create_dir_all(&oauth).unwrap();
    std::fs::write(
        oauth.join("codex.json"),
        br#"{"access_token":"fixture-opaque"}"#,
    )
    .unwrap();
    let path = "/api/v4/oauth/usage";
    let reply = send(server.addr, "GET", path, &[ADMIN]).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    let data = &body["data"];
    assert_eq!(data["conversationsScanned"], 2);
    assert_eq!(data["providers"]["codex"]["requests"], 1);
    assert_eq!(data["providers"]["codex"]["tokens"], 17);
    assert_eq!(data["providers"]["codex"]["costUsd"], 0.125);
    assert_eq!(data["source"], "local_record");
    assert!(!reply.text().contains("fixture-opaque"));

    let foreign = send(
        server.addr,
        "GET",
        path,
        &[("Authorization", "Bearer tofu_admin_other")],
    )
    .await;
    assert_eq!(foreign.status, 200, "{}", foreign.text());
    assert_eq!(foreign.json()["data"]["conversationsScanned"], 0);
    assert_eq!(foreign.json()["data"]["providers"], json!({}));
}

#[tokio::test]
async fn oauth_host_configuration_does_not_change_other_admins_directory_reads() {
    for (mode, auth) in [
        (
            AuthMode::Private,
            ("Authorization", "Bearer tofu_admin_other"),
        ),
        (
            AuthMode::Private,
            ("Authorization", "Bearer tofu_admin_tenant"),
        ),
        (AuthMode::MultiUser, ADMIN),
    ] {
        let (server, data_dir, _) = start_wave5_server_in_mode(Wave5MockStore::new(), mode).await;
        let oauth_dir = data_dir.join("config").join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        let fixture = br#"{"access_token":"fixture-token","email":"personal@example.invalid"}"#;
        std::fs::write(oauth_dir.join("codex.json"), fixture).unwrap();
        std::fs::write(data_dir.join("oauth_tokens.json"), fixture).unwrap();
        for (path, field) in [
            ("/api/v4/oauth/subscriptions", "subscriptions"),
            ("/api/v4/oauth/accounts?provider=codex", "accounts"),
            ("/api/v4/oauth/usage", "providers"),
        ] {
            let reply = send(server.addr, "GET", path, &[auth]).await;
            assert_eq!(reply.status, 200, "{mode:?} {path}: {}", reply.text());
            if field == "providers" && auth.1 == "Bearer tofu_admin_tenant" {
                assert_eq!(
                    reply.json()["data"],
                    json!({"source":"local_record","status":"unavailable"})
                );
                continue;
            }
            assert!(
                reply.json()["data"].get(field).is_some(),
                "{mode:?} {path}: {}",
                reply.text()
            );
            if field == "subscriptions" {
                let directory = reply.json();
                let codex = directory["data"][field]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["provider"] == "codex")
                    .unwrap();
                assert_eq!(codex["connected"], false);
            }
        }
        let status = send(
            server.addr,
            "GET",
            "/api/v4/oauth/status?provider=codex",
            &[auth],
        )
        .await;
        assert_eq!(status.status, 200, "{mode:?}: {}", status.text());
        assert_eq!(status.json()["data"]["authenticated"], false);
        assert!(status.json()["data"]["email"].is_null());
        let reset = send_body(
            server.addr,
            "POST",
            "/api/v4/oauth/reset-offer/consume",
            &[auth, JSON_CT],
            br#"{}"#,
        )
        .await;
        assert_eq!(reset.status, 401, "{mode:?}: {}", reset.text());
        assert_eq!(reset.json()["error"], "not_authenticated");
    }
}
const LIMITED: (&str, &str) = ("Authorization", "Bearer tofu_live_noscope");
const JSON_CT: (&str, &str) = ("Content-Type", "application/json");

#[tokio::test]
async fn wave5_capabilities_uploads_translate_adapter_and_provider_probe_status() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. capabilities: system-prompt default & blocks + conditional 304
    let r = send(
        server.addr,
        "GET",
        "/api/v4/system-prompt/default",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.json()["data"]["prompt"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    let etag = r.headers.get("etag").cloned().unwrap();
    let r304 = send(
        server.addr,
        "GET",
        "/api/v4/system-prompt/default",
        &[AUTH1, ("If-None-Match", &etag)],
    )
    .await;
    assert_eq!(r304.status, 304);

    let r = send(
        server.addr,
        "GET",
        "/api/v4/system-prompt/blocks?project=true&tools=true",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.json()["data"]["blocks"].is_array());

    // 2. uploads: /api/v4/images/models (empty fast-path)
    let r = send(server.addr, "GET", "/api/v4/images/models", &[AUTH1]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["models"], json!([]));

    // 3. translate: /api/v4/translate/previews/{conv_id} (idle & active worker)
    let r = send(
        server.addr,
        "GET",
        "/api/v4/translate/previews/conv_idle",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["previews"], json!([]));

    store.active_workers.lock().unwrap().push(json!({
        "user_id": 1,
        "conversation_id": "conv_busy",
        "kind": "chat",
    }));
    let r = send(
        server.addr,
        "GET",
        "/api/v4/translate/previews/conv_busy",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["previews"], json!([]));

    // 4. adapter: /api/v4/adapter/status (idle fast-path)
    let r = send(server.addr, "GET", "/api/v4/adapter/status", &[AUTH1]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["agents"], json!([]));

    // 5. providers: /api/v4/providers/{id}/probe-cells/status
    let r = send(
        server.addr,
        "GET",
        "/api/v4/providers/openai/probe-cells/status",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["status"], "none");
}

#[tokio::test]
async fn wave5_site_packs_crud_readback_and_rfc7807() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let initial = send(server.addr, "GET", "/api/v4/site-packs", &[AUTH1]).await;
    assert_eq!(initial.status, 200);
    assert!(initial.json()["data"]["packs"].is_array());

    // Non-admin principals cannot install or remove site packs (403).
    let denied_post = send_body(
        server.addr,
        "POST",
        "/api/v4/site-packs",
        &[AUTH1, JSON_CT],
        br#"{"id":"INVALID_UPPER"}"#,
    )
    .await;
    assert_eq!(denied_post.status, 403);
    let denied_del = send(
        server.addr,
        "DELETE",
        "/api/v4/site-packs/nonexistent_pack",
        &[AUTH1],
    )
    .await;
    assert_eq!(denied_del.status, 403);

    // Invalid manifest (as admin) -> RFC 7807 400
    let bad = send_body(
        server.addr,
        "POST",
        "/api/v4/site-packs",
        &[ADMIN, JSON_CT],
        br#"{"id":"INVALID_UPPER"}"#,
    )
    .await;
    assert_rfc7807_problem(&bad, 400, "bad_request");

    // Missing delete (as admin) -> RFC 7807 404
    let miss_del = send(
        server.addr,
        "DELETE",
        "/api/v4/site-packs/nonexistent_pack",
        &[ADMIN],
    )
    .await;
    assert_rfc7807_problem(&miss_del, 404, "not_found");

    // Valid user-tier site pack -> 200 + GET read-back + DELETE + GET confirms removal
    let valid_pack = json!({
        "pack": "tofu.site-pack/v1",
        "id": "demo_site_pack",
        "name": "Demo Site Pack",
        "version": 1,
        "domains": ["example.org"],
        "operations": [{
            "name": "open-home",
            "description": "Navigate to example.org home page",
            "access": "read",
            "steps": [{"do": "navigate", "url": "https://example.org/"}]
        }]
    });
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/site-packs",
        &[ADMIN, JSON_CT],
        serde_json::to_vec(&valid_pack).unwrap().as_slice(),
    )
    .await;
    assert_eq!(created.status, 200, "site-pack create: {}", created.text());
    assert_eq!(created.json()["data"]["pack"]["id"], "demo_site_pack");
    assert_eq!(created.json()["data"]["pack"]["layer"], "user");
    assert_eq!(created.json()["data"]["pack"]["writable"], true);

    let listed = send(server.addr, "GET", "/api/v4/site-packs", &[AUTH1]).await;
    assert_eq!(listed.status, 200);
    let persisted = listed.json()["data"]["packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "demo_site_pack")
        .cloned()
        .expect("demo_site_pack must persist on GET /api/v4/site-packs");
    assert_eq!(persisted["name"], "Demo Site Pack");
    assert_eq!(persisted["domains"], json!(["example.org"]));

    let deleted = send(
        server.addr,
        "DELETE",
        "/api/v4/site-packs/demo_site_pack",
        &[ADMIN],
    )
    .await;
    assert_eq!(deleted.status, 200, "site-pack delete: {}", deleted.text());
    assert_eq!(deleted.json()["data"]["deleted"], "demo_site_pack");

    let after_del = send(server.addr, "GET", "/api/v4/site-packs", &[AUTH1]).await;
    assert_eq!(after_del.status, 200);
    assert!(
        !after_del.json()["data"]["packs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "demo_site_pack"),
        "demo_site_pack must be removed after DELETE"
    );
}

#[tokio::test]
async fn wave5_auth_sources_crud_toggle_readback_and_rfc7807() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let denied = send(server.addr, "GET", "/api/v4/auth-sources", &[AUTH1]).await;
    assert_eq!(denied.status, 403);
    let initial = send(server.addr, "GET", "/api/v4/auth-sources", &[ADMIN]).await;
    assert_eq!(initial.status, 200);
    assert!(initial.json()["data"]["sources"].is_array());

    // Missing required domain -> RFC 7807 400
    let bad = send_body(
        server.addr,
        "POST",
        "/api/v4/auth-sources",
        &[ADMIN, JSON_CT],
        br#"{"label":"Missing Domain"}"#,
    )
    .await;
    assert_rfc7807_problem(&bad, 400, "bad_request");

    // Create auth source -> exact 200 + payload verification
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/auth-sources",
        &[ADMIN, JSON_CT],
        br#"{"domain":"example.org","label":"Example","access_strategy":"browser_first","enabled":true}"#,
    )
    .await;
    assert_eq!(created.status, 200, "POST auth-sources: {}", created.text());
    assert_eq!(created.json()["data"]["source"]["domain"], "example.org");
    assert_eq!(created.json()["data"]["source"]["label"], "Example");
    assert_eq!(
        created.json()["data"]["source"]["access_strategy"],
        "browser_first"
    );
    assert_eq!(created.json()["data"]["source"]["enabled"], true);

    // Read-back confirms persistence
    let listed = send(server.addr, "GET", "/api/v4/auth-sources", &[ADMIN]).await;
    assert_eq!(listed.status, 200);
    let persisted = listed.json()["data"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["domain"] == "example.org")
        .cloned()
        .expect("example.org must persist on GET /api/v4/auth-sources");
    assert_eq!(persisted["label"], "Example");
    assert_eq!(persisted["enabled"], true);

    // Toggle disabled -> exact 200 + read-back confirms enabled=false
    let toggled = send_body(
        server.addr,
        "POST",
        "/api/v4/auth-sources/example.org/toggle",
        &[ADMIN, JSON_CT],
        br#"{"enabled":false}"#,
    )
    .await;
    assert_eq!(toggled.status, 200, "toggle: {}", toggled.text());

    let after_toggle = send(server.addr, "GET", "/api/v4/auth-sources", &[ADMIN]).await;
    assert_eq!(after_toggle.status, 200);
    let toggled_row = after_toggle.json()["data"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["domain"] == "example.org")
        .cloned()
        .expect("example.org must still exist after toggle");
    assert_eq!(toggled_row["enabled"], false);

    // Live-session idle fast-path
    let live = send(
        server.addr,
        "GET",
        "/api/v4/auth-sources/example.org/live-session",
        &[ADMIN],
    )
    .await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json()["data"]["extension"], false);
    assert_eq!(live.json()["data"]["live_session"], false);
    assert_eq!(live.json()["data"]["matched"], json!([]));

    // Delete -> exact 200 + read-back confirms removal + second DELETE returns RFC 7807 404
    let deleted = send(
        server.addr,
        "DELETE",
        "/api/v4/auth-sources/example.org",
        &[ADMIN],
    )
    .await;
    assert_eq!(deleted.status, 200, "delete: {}", deleted.text());

    let after_del = send(server.addr, "GET", "/api/v4/auth-sources", &[ADMIN]).await;
    assert_eq!(after_del.status, 200);
    assert!(
        !after_del.json()["data"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["domain"] == "example.org"),
        "example.org must be gone after DELETE"
    );

    let del_again = send(
        server.addr,
        "DELETE",
        "/api/v4/auth-sources/example.org",
        &[ADMIN],
    )
    .await;
    assert_rfc7807_problem(&del_again, 404, "not_found");
}

#[tokio::test]
async fn wave5_mcp_servers_crud_readback_rfc7807_and_owner_isolation() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    assert_eq!(
        send(server.addr, "GET", "/api/v4/mcp/servers", &[AUTH1])
            .await
            .status,
        403
    );
    let r = send(server.addr, "GET", "/api/v4/mcp/servers", &[ADMIN]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["servers"], json!([]));
    let r = send(server.addr, "GET", "/api/v4/mcp/tools", &[ADMIN]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["tools"], json!([]));
    let r = send(server.addr, "GET", "/api/v4/mcp/catalog", &[ADMIN]).await;
    assert_eq!(r.status, 200);
    assert!(r.json()["data"]["catalog"].is_array());

    // Invalid SSE server without url -> RFC 7807 400
    let bad = send_body(
        server.addr,
        "POST",
        "/api/v4/mcp/servers",
        &[ADMIN, JSON_CT],
        br#"{"name":"bad_sse","transport":"sse","enabled":false}"#,
    )
    .await;
    assert_rfc7807_problem(&bad, 400, "bad_request");

    // Create disabled server -> exact 200 + message + GET read-back confirms persistence
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/mcp/servers",
        &[ADMIN, JSON_CT],
        br#"{"name":"demo_srv","transport":"stdio","command":"echo","args":["hi"],"enabled":false}"#,
    )
    .await;
    assert_eq!(created.status, 200, "mcp add: {}", created.text());
    assert_eq!(
        created.json()["data"]["message"],
        "Server \"demo_srv\" configured"
    );

    let list1 = send(server.addr, "GET", "/api/v4/mcp/servers", &[ADMIN]).await;
    assert_eq!(list1.status, 200);
    let srv_row = list1.json()["data"]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "demo_srv")
        .cloned()
        .expect("demo_srv must persist on GET /api/v4/mcp/servers");
    assert_eq!(srv_row["config"]["transport"], "stdio");
    assert_eq!(srv_row["enabled"], false);

    // Owner 2 isolation: cannot see, update, or delete Owner 1's MCP server
    let list2 = send(server.addr, "GET", "/api/v4/mcp/servers", &[ADMIN2]).await;
    assert_eq!(list2.status, 200);
    assert_eq!(list2.json()["data"]["servers"], json!([]));

    let foreign_put = send_body(
        server.addr,
        "PUT",
        "/api/v4/mcp/servers/demo_srv/tools",
        &[ADMIN2, JSON_CT],
        br#"{"disabled_tools":["hijack"]}"#,
    )
    .await;
    assert_rfc7807_problem(&foreign_put, 404, "not_found");

    let foreign_del = send(
        server.addr,
        "DELETE",
        "/api/v4/mcp/servers/demo_srv",
        &[ADMIN2],
    )
    .await;
    assert_eq!(
        foreign_del.status,
        200,
        "owner2 delete is isolated: {}",
        foreign_del.text()
    );
    let still_owned_by_1 = send(server.addr, "GET", "/api/v4/mcp/servers", &[ADMIN]).await;
    assert_eq!(still_owned_by_1.status, 200);
    assert!(
        still_owned_by_1.json()["data"]["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "demo_srv"),
        "owner2 DELETE must never delete owner1's MCP server"
    );

    // Owner 1 updates disabled_tools -> 200 + GET read-back confirms persistence
    let upd = send_body(
        server.addr,
        "PUT",
        "/api/v4/mcp/servers/demo_srv/tools",
        &[ADMIN, JSON_CT],
        br#"{"disabled_tools":["foo"]}"#,
    )
    .await;
    assert_eq!(upd.status, 200, "mcp tools put: {}", upd.text());

    let after_upd = send(server.addr, "GET", "/api/v4/mcp/servers", &[ADMIN]).await;
    assert_eq!(after_upd.status, 200);
    let updated_row = after_upd.json()["data"]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "demo_srv")
        .cloned()
        .expect("demo_srv must persist after tools update");
    assert_eq!(updated_row["disabled_tools"], json!(["foo"]));

    // Owner 1 deletes server -> 200 + GET read-back confirms removal
    let del = send(
        server.addr,
        "DELETE",
        "/api/v4/mcp/servers/demo_srv",
        &[ADMIN],
    )
    .await;
    assert_eq!(del.status, 200, "mcp delete: {}", del.text());

    let after_del = send(server.addr, "GET", "/api/v4/mcp/servers", &[ADMIN]).await;
    assert_eq!(after_del.status, 200);
    assert_eq!(after_del.json()["data"]["servers"], json!([]));

    // With no resident settings owner, Overleaf saves return RFC 7807 409 without proxying.
    let overleaf = send_body(
        server.addr,
        "POST",
        "/api/v4/mcp/servers",
        &[ADMIN, JSON_CT],
        br#"{"name":"overleaf","transport":"stdio","command":"npx","args":[],"enabled":false}"#,
    )
    .await;
    assert_rfc7807_problem(&overleaf, 409, "mcp_live_state_unavailable");
    assert_eq!(overleaf.headers.get("x-proxied-by"), None);
}

#[tokio::test]
async fn wave5_turn_review_lifecycle_rfc7807_and_cross_owner_isolation() {
    let store = Wave5MockStore::new();
    store.seed_conversation(
        1,
        "conv_rev",
        json!({"id": "conv_rev", "title": "Rev", "settings": {}}),
    );
    store.seed_turn(
        1,
        "conv_rev",
        "turn_1",
        json!({
            "turnId": "turn_1",
            "conversationId": "conv_rev",
            "actor": "assistant",
            "laneId": "main",
            "kind": "assistant",
            "projectionRevision": 1,
            "projection": {"content": "hello"},
        }),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let initial = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_rev/turns/turn_1/review",
        &[AUTH1],
    )
    .await;
    assert_eq!(initial.status, 200, "turn review get: {}", initial.text());
    assert_eq!(initial.json()["data"]["requirementsRevision"], 0);

    // Owner 2 gets exact 404 RFC 7807 on GET and POST (never leaks existence).
    let r_foreign_get = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_rev/turns/turn_1/review",
        &[AUTH2],
    )
    .await;
    assert_rfc7807_problem(&r_foreign_get, 404, "not_found");

    let r_foreign_post = send_body(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_rev/turns/turn_1/review",
        &[AUTH2, JSON_CT, ("Idempotency-Key", "rev-key-foreign")],
        br#"{"action":"requirements","requirementsRevision":0,"objective":"Hijack","criteria":[],"outputs":[]}"#,
    )
    .await;
    assert_rfc7807_problem(&r_foreign_post, 404, "not_found");

    // Owner 1 saves requirements -> 200 + GET read-back confirms persistence
    let r_post = send_body(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_rev/turns/turn_1/review",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "rev-key-1")],
        br#"{"action":"requirements","requirementsRevision":0,"objective":"Verify parity","criteria":[{"id":"c1","text":"No regressions","kind":"requirement"}],"outputs":[]}"#,
    )
    .await;
    assert_eq!(r_post.status, 200, "turn review post: {}", r_post.text());
    assert_eq!(r_post.json()["data"]["requirementsRevision"], 1);
    assert_eq!(r_post.json()["data"]["objective"], "Verify parity");

    let readback = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_rev/turns/turn_1/review",
        &[AUTH1],
    )
    .await;
    assert_eq!(readback.status, 200);
    assert_eq!(readback.json()["data"]["requirementsRevision"], 1);
    assert_eq!(readback.json()["data"]["objective"], "Verify parity");
    assert_eq!(readback.json()["data"]["criteria"][0]["id"], "c1");
}

#[tokio::test]
async fn wave5_client_support_proof_and_agents_memory_search() {
    let store = Wave5MockStore::new();
    let (server, data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. Client support crash-report & browser-reports
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/client/crash-report",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({
            "schema": "tofu.client-crash/v1",
            "pageInstanceId": "pg_1",
            "classification": "tab_discarded",
            "startedAt": 1_700_000_000_000i64,
            "lastSeenAt": 1_700_000_000_100i64,
            "detectedAt": 1_700_000_000_200i64,
            "navigationType": "navigate",
            "environment": {"userAgent": "TestUA", "extensions": []},
            "context": {
                "at": 1_700_000_000_100i64,
                "view": "chat",
                "conversationId": "c1",
                "streamActive": false,
            },
            "freeze": null,
            "errors": [{"kind": "error", "message": "boom", "at": 1_700_000_000_150i64}],
            "droppedErrors": 0,
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(r.status, 200, "crash-report: {}", r.text());
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/client/browser-reports",
        &[AUTH1, ("Content-Type", "application/reports+json")],
        br#"[{"type":"crash","url":"http://127.0.0.1/","body":{"reason":"oom"}}]"#,
    )
    .await;
    assert_eq!(r.status, 200, "browser-reports: {}", r.text());

    // 2. Proof: GET missing task -> RFC 7807 404; POST /api/v4/proof/verify -> 200 verdict
    let r = send(
        server.addr,
        "GET",
        "/api/v4/tasks/missing_task/proof",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&r, 404, "not_found");
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/proof/verify",
        &[AUTH1, JSON_CT],
        br#"{"bundle":{}}"#,
    )
    .await;
    assert_eq!(r.status, 200, "proof verify: {}", r.text());
    assert!(r.json()["data"]["verification"]["verdict"].is_string());

    // 3. Agents memory search
    let mem_dir = data_dir.join("memories").join("global");
    std::fs::create_dir_all(&mem_dir).unwrap();
    std::fs::write(
        mem_dir.join("mem_rust.md"),
        "---\nname: Rust Build Tip\ndescription: Always pass --offline --locked\ntype: lesson\n---\nUse --offline --locked when compiling Rust crates.\n",
    )
    .unwrap();
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/agents/memory/search",
        &[AUTH1, JSON_CT],
        br#"{"query":"offline locked rust","top_k":5}"#,
    )
    .await;
    assert_eq!(r.status, 200, "agents memory search: {}", r.text());
    assert!(r.json()["data"]["results"]
        .as_str()
        .unwrap()
        .contains("Rust Build Tip"));
}

#[tokio::test]
async fn wave5_oauth_accounts_subscriptions_and_local_codex_projection() {
    let store = Wave5MockStore::new();
    let (server, data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    for ep in [
        "/api/v4/oauth/subscriptions",
        "/api/v4/oauth/accounts?provider=claude",
        "/api/v4/oauth/usage",
    ] {
        let denied = send(server.addr, "GET", ep, &[AUTH1]).await;
        assert_rfc7807_problem(&denied, 403, "permission_denied");
        let ok = send(server.addr, "GET", ep, &[ADMIN]).await;
        assert_eq!(ok.status, 200, "{ep}: {}", ok.text());
    }

    // A configured routing aggregate plus a local CLI token must still be projected natively.
    store.model_routing.lock().unwrap().insert(
        1,
        json!({
            "revision": 7,
            "updated_at": 1_700_000_000.0,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 7,
                "creators": [],
                "models": [],
                "providers": [{"provider_id": "codex"}],
                "provider_accesses": [{"provider_access_id": "pa_codex", "provider_id": "codex"}],
                "connections": [],
                "credentials": [{"credential_id": "cr_codex", "provider_access_id": "pa_codex"}],
                "offerings": [],
                "deployments": [],
                "subscription_accounts": [],
                "subscription_tiers": {},
            }
        }),
    );
    let oauth_dir = data_dir.join("config").join("oauth");
    std::fs::create_dir_all(&oauth_dir).unwrap();
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(oauth_dir.join("codex.json"))
        .unwrap()
        .write_all(&
        serde_json::to_vec(&json!({
            "account_id": "acct-test",
            "access_token": "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC10ZXN0In19.fixture",
            "refresh_token": "test-refresh",
            "email": "owner@example.test",
            "expire": 9_999_999_999.0_f64,
        }))
        .unwrap())
        .unwrap();
    let subs = send(server.addr, "GET", "/api/v4/oauth/subscriptions", &[ADMIN]).await;
    assert_eq!(subs.status, 200, "{}", subs.text());
    let codex = subs.json()["data"]["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "codex")
        .cloned()
        .expect("codex subscription row");
    assert_eq!(codex["connected"], true, "{codex}");
    let status = send(
        server.addr,
        "GET",
        "/api/v4/oauth/status?provider=codex",
        &[ADMIN],
    )
    .await;
    assert_eq!(status.status, 200);
    assert_eq!(status.json()["data"]["authenticated"], true);
    assert_eq!(status.json()["data"]["email"], "owner@example.test");
    for ep in [
        "/api/v4/oauth/accounts?provider=codex",
        "/api/v4/oauth/usage",
    ] {
        let ok = send(server.addr, "GET", ep, &[ADMIN]).await;
        assert_eq!(ok.status, 200, "{ep}: {}", ok.text());
    }
}

#[tokio::test]
async fn wave5_meta_openapi_users_logout_credentials_and_browser_reads() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. meta: public GET /api/v4/openapi.json (unified complete OpenAPI 3.1 + v4 metadata)
    let r = send(server.addr, "GET", "/api/v4/openapi.json", &[]).await;
    assert_eq!(r.status, 200);
    let source: Value = serde_yaml::from_str(include_str!("../../../../contracts/api_v4.yaml"))
        .expect("valid v4 bootstrap contract");
    let served = r.json();
    assert_eq!(served["openapi"], "3.1.0");
    assert_eq!(served["x-tofu-contract"], source["x-tofu-contract"]);
    assert_eq!(served["x-tofu-api-major"], source["x-tofu-api-major"]);
    let served_paths = served["paths"].as_object().expect("paths object");
    assert!(
        served_paths.len() >= 700,
        "expected unified v4 OpenAPI to expose 700+ paths, got {}",
        served_paths.len()
    );
    for (v4_path, _) in source["paths"].as_object().expect("v4 paths") {
        assert!(
            served_paths.contains_key(v4_path),
            "unified /api/v4/openapi.json missing v4 bootstrap path {v4_path}"
        );
    }

    // 2. users: POST /api/v4/users/logout
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/users/logout",
        &[AUTH1, JSON_CT],
        b"{}",
    )
    .await;
    assert_eq!(r.status, 200);

    // 3. credentials: GET /api/v4/credentials (unauthenticated 401, admin 200)
    let unauth = send(server.addr, "GET", "/api/v4/credentials", &[]).await;
    assert_rfc7807_problem(&unauth, 401, "permission");
    let r = send(server.addr, "GET", "/api/v4/credentials", &[ADMIN]).await;
    assert_eq!(r.status, 200);
    assert!(r.json()["data"]["credentials"].is_array());

    // 4. browser: /browser/clients & /browser/credit-hub-quota
    let r = send(server.addr, "GET", "/api/v4/browser/clients", &[AUTH1]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["clients"], json!([]));
    let r = send(
        server.addr,
        "GET",
        "/api/v4/browser/credit-hub-quota",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["quota"], Value::Null);
}

#[tokio::test]
async fn wave5_daily_report_mutations_readback_rfc7807_and_owner_isolation() {
    let store = Wave5MockStore::new();
    let (server, data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // Invalid date -> RFC 7807 400
    let bad_date = send(
        server.addr,
        "GET",
        "/api/v4/daily-report/status/not-a-date",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&bad_date, 400, "bad_request");

    let r = send(
        server.addr,
        "GET",
        "/api/v4/daily-report/status/2026-12-01",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200);

    let dr_dir = data_dir.join("config").join("daily_reports").join("1");
    std::fs::create_dir_all(&dr_dir).unwrap();
    std::fs::write(
        dr_dir.join("2026-12-01.json"),
        serde_json::to_string(&json!({
            "date": "2026-12-01",
            "streams": [{"id": "s1", "name": "Ship Wave 5", "status": "in_progress"}],
            "tomorrow": [{"id": "td1", "text": "Run blackbox", "done": false}],
            "inherited_todos": [{"id": "itd1", "text": "Old item", "done": false, "origin_date": "2026-11-30"}],
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dr_dir.join("2026-11-30.json"),
        serde_json::to_string(&json!({
            "date": "2026-11-30",
            "streams": [],
            "tomorrow": [
                {"id": "itd1", "text": "Old item 1", "done": false},
                {"id": "itd2", "text": "Old item 2", "done": false},
            ],
        }))
        .unwrap(),
    )
    .unwrap();

    // Owner 2 isolation: cannot mutate Owner 1's daily report
    let foreign_patch = send_body(
        server.addr,
        "PATCH",
        "/api/v4/daily-report/task-status",
        &[AUTH2, JSON_CT],
        br#"{"date":"2026-12-01","stream_id":"s1","status":"done"}"#,
    )
    .await;
    assert_rfc7807_problem(&foreign_patch, 404, "not_found");

    // Owner 1 mutations + read-back verification
    let r = send_body(
        server.addr,
        "PATCH",
        "/api/v4/daily-report/task-status",
        &[AUTH1, JSON_CT],
        br#"{"date":"2026-12-01","stream_id":"s1","status":"done"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "task-status: {}", r.text());

    let r = send_body(
        server.addr,
        "PATCH",
        "/api/v4/daily-report/todo-toggle",
        &[AUTH1, JSON_CT],
        br#"{"date":"2026-12-01","todo_id":"td1","done":true}"#,
    )
    .await;
    assert_eq!(r.status, 200, "todo-toggle: {}", r.text());

    let r = send_body(
        server.addr,
        "PATCH",
        "/api/v4/daily-report/inherited-todo-toggle",
        &[AUTH1, JSON_CT],
        br#"{"origin_date":"2026-11-30","todo_id":"itd1","done":true}"#,
    )
    .await;
    assert_eq!(r.status, 200, "inherited-todo-toggle: {}", r.text());

    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/daily-report/task",
        &[AUTH1, JSON_CT],
        br#"{"date":"2026-12-01","task":"Added task"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "add task: {}", r.text());
    let added_task_id = r.json()["data"]["task_id"].as_str().unwrap().to_owned();

    // Read back persisted daily report to confirm stream status, todo toggle, and added task
    let read_before_del = send(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-12-01",
        &[AUTH1],
    )
    .await;
    assert_eq!(read_before_del.status, 200);
    let report_json = read_before_del.json()["data"].clone();
    assert_eq!(report_json["streams"][0]["status"], "done");
    assert_eq!(report_json["tomorrow"][0]["done"], true);
    assert!(
        report_json["tomorrow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == added_task_id && t["text"] == "Added task"),
        "added task must persist in daily report: {report_json}"
    );

    let r = send_body(
        server.addr,
        "DELETE",
        "/api/v4/daily-report/task",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({"date": "2026-12-01", "task_id": added_task_id}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(r.status, 200, "del task: {}", r.text());

    let read_after_del = send(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-12-01",
        &[AUTH1],
    )
    .await;
    assert_eq!(read_after_del.status, 200);
    assert!(
        !read_after_del.json()["data"]["tomorrow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == added_task_id),
        "deleted task must be removed from daily report"
    );

    let r = send_body(
        server.addr,
        "DELETE",
        "/api/v4/daily-report/inherited-todo",
        &[AUTH1, JSON_CT],
        br#"{"origin_date":"2026-11-30","todo_id":"itd1"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "del inherited: {}", r.text());

    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/daily-report/inherited-todo",
        &[AUTH1, JSON_CT],
        br#"{"origin_date":"2026-11-30","todo_id":"itd2"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "post del inherited: {}", r.text());

    // Owner 2 read of 2026-12-01 sees no Owner 1 data (404)
    let read_owner2 = send(
        server.addr,
        "GET",
        "/api/v4/daily-report/2026-12-01",
        &[AUTH2],
    )
    .await;
    assert_rfc7807_problem(&read_owner2, 404, "not_found");
}

#[tokio::test]
async fn wave5_lifecycle_approval_decide_non_admin_403_human_ui_403_and_admin_missing_404() {
    let store = Wave5MockStore::new();
    let (server, data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. Non-admin -> exact 403 permission_denied
    let non_admin = send_body(
        server.addr,
        "POST",
        "/api/v4/update/lifecycle-approvals/apr_1/decide",
        &[AUTH1, JSON_CT],
        br#"{"approved":true}"#,
    )
    .await;
    assert_rfc7807_problem(&non_admin, 403, "permission_denied");

    // 2. Admin Bearer API key (not a browser session cookie) -> exact 403 permission (human_approval_required)
    let bearer_admin = send_body(
        server.addr,
        "POST",
        "/api/v4/update/lifecycle-approvals/apr_1/decide",
        &[ADMIN, JSON_CT, ("Sec-Fetch-Site", "same-origin")],
        br#"{"approved":true}"#,
    )
    .await;
    let bearer_body = assert_rfc7807_problem(&bearer_admin, 403, "permission");
    assert!(
        bearer_body["detail"]
            .as_str()
            .unwrap_or("")
            .contains("human_approval_required"),
        "expected human_approval_required detail, got {bearer_body}"
    );

    // 3. Admin session cookie + same-origin fetch metadata on unknown approval -> exact 404 not_found
    let admin_cookie = ("Cookie", "tofu_session=tofu_admin_root");
    let missing_approval = send_body(
        server.addr,
        "POST",
        "/api/v4/update/lifecycle-approvals/apr_missing/decide",
        &[admin_cookie, JSON_CT, ("Sec-Fetch-Site", "same-origin")],
        br#"{"approved":true}"#,
    )
    .await;
    assert_rfc7807_problem(&missing_approval, 404, "not_found");

    // 4. Seed a pending approval record, approve it with admin human-UI headers -> 200 + GET read-back
    std::fs::write(
        data_dir.join("lifecycle_approvals.json"),
        serde_json::to_string(&json!({
            "records": [{
                "id": "apr_live",
                "action": "restart",
                "status": "pending",
                "created_at": 1_700_000_000.0,
                "expires_at": 9_999_999_999.0,
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let approved = send_body(
        server.addr,
        "POST",
        "/api/v4/update/lifecycle-approvals/apr_live/decide",
        &[admin_cookie, JSON_CT, ("Sec-Fetch-Site", "same-origin")],
        br#"{"approved":true}"#,
    )
    .await;
    assert_eq!(approved.status, 200, "decide live: {}", approved.text());
    assert_eq!(approved.json()["data"]["record"]["status"], "approved");
    assert_eq!(
        approved.json()["data"]["record"]["decided_assurance"],
        "authenticated"
    );

    let readback = send(
        server.addr,
        "GET",
        "/api/v4/update/lifecycle-approvals/apr_live",
        &[ADMIN],
    )
    .await;
    assert_eq!(readback.status, 200);
    assert_eq!(readback.json()["data"]["record"]["status"], "approved");
}

#[tokio::test]
async fn wave5_research_channels_outbox_and_myday_link_rfc7807_errors() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // research: /api/v4/research/manuscript/source.zip (empty tree -> RFC 7807 400)
    let r = send(
        server.addr,
        "GET",
        "/api/v4/research/manuscript/source.zip?direction=quantum",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&r, 400, "bad_request");

    // channels: /api/v4/channels/outbox/{id}/attachments/{idx} (missing -> RFC 7807 404)
    let r = send(
        server.addr,
        "GET",
        "/api/v4/channels/outbox/ob_1/attachments/0",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&r, 404, "not_found");

    // myday: POST /api/v4/myday/goals/{id}/link (no matching worker -> RFC 7807 400)
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/myday/goals/g_missing/link",
        &[AUTH1, JSON_CT],
        br#"{"projectPath":"/tmp/proj","sourceAttemptId":"att_1"}"#,
    )
    .await;
    assert_rfc7807_problem(&r, 400, "bad_request");
}

#[tokio::test]
async fn wave5_artifacts_review_scan_readback_rfc7807_and_owner_isolation() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let html_filler = "<p>Artifact verification paragraph.</p>\n".repeat(70);
    store.seed_conversation(
        1,
        "conv_1",
        json!({
            "id": "conv_1",
            "title": "Art Conv",
            "messages": [
                {
                    "role": "assistant",
                    "_msgId": "msg_1",
                    "content": format!("Here is the report:\n```html\n<!DOCTYPE html><html><head><title>Wave 5 Report</title></head><body><h1>Hello Wave 5</h1>\n{html_filler}</body></html>\n```")
                }
            ]
        }),
    );
    store.artifacts.lock().unwrap().insert(
        (1, "art_1".to_owned()),
        json!({
            "id": "art_1",
            "title": "Spec",
            "source": "tool",
            "conv_id": "conv_1",
            "conversationId": "conv_1",
            "content_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "version": 1,
        }),
    );

    // 1. Artifact review GET/POST + read-back + cross-owner 404 isolation
    let r = send(
        server.addr,
        "GET",
        "/api/v4/artifacts/art_1/review",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "artifact review get: {}", r.text());

    let foreign_rev = send(
        server.addr,
        "GET",
        "/api/v4/artifacts/art_1/review",
        &[AUTH2],
    )
    .await;
    assert_rfc7807_problem(&foreign_rev, 404, "not_found");

    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/artifacts/art_1/review",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "art-rev-1")],
        br#"{"action":"requirements","requirementsRevision":0,"objective":"Verify spec","criteria":[{"id":"c1","text":"Complete","kind":"requirement"}]}"#,
    )
    .await;
    assert_eq!(r.status, 200, "artifact review post: {}", r.text());
    assert_eq!(r.json()["data"]["requirementsRevision"], 1);

    let rev_readback = send(
        server.addr,
        "GET",
        "/api/v4/artifacts/art_1/review",
        &[AUTH1],
    )
    .await;
    assert_eq!(rev_readback.status, 200);
    assert_eq!(rev_readback.json()["data"]["objective"], "Verify spec");

    // 2. POST /api/v4/artifacts/scan: invalid unknown field -> exact 400 RFC 7807
    let scan_bad = send_body(
        server.addr,
        "POST",
        "/api/v4/artifacts/scan",
        &[AUTH1, JSON_CT],
        br#"{"path":"/nonexistent_scan_dir_wave5"}"#,
    )
    .await;
    assert_rfc7807_problem(&scan_bad, 400, "bad_request");

    // 3. POST /api/v4/artifacts/scan: missing conv -> exact 404 RFC 7807
    let scan_miss = send_body(
        server.addr,
        "POST",
        "/api/v4/artifacts/scan",
        &[AUTH1, JSON_CT],
        br#"{"conv_id":"conv_does_not_exist"}"#,
    )
    .await;
    assert_rfc7807_problem(&scan_miss, 404, "not_found");

    // 4. POST /api/v4/artifacts/scan: Owner 2 cannot scan Owner 1's conversation -> exact 404 RFC 7807
    let scan_foreign = send_body(
        server.addr,
        "POST",
        "/api/v4/artifacts/scan",
        &[AUTH2, JSON_CT],
        br#"{"conv_id":"conv_1"}"#,
    )
    .await;
    assert_rfc7807_problem(&scan_foreign, 404, "not_found");

    // 5. POST /api/v4/artifacts/scan: Owner 1 scans conv_1 -> exact 200 + persisted artifact
    let scan_ok = send_body(
        server.addr,
        "POST",
        "/api/v4/artifacts/scan",
        &[AUTH1, JSON_CT],
        br#"{"conv_id":"conv_1"}"#,
    )
    .await;
    assert_eq!(scan_ok.status, 200, "scan ok: {}", scan_ok.text());
    let scan_data = scan_ok.json()["data"].clone();
    assert_eq!(scan_data["conv_id"], "conv_1");
    assert_eq!(scan_data["scanned"], 1);
    assert_eq!(scan_data["created"], 1);
    let created_id = scan_data["artifacts"][0]["id"]
        .as_str()
        .expect("created artifact id")
        .to_owned();
    assert!(
        store
            .artifacts
            .lock()
            .unwrap()
            .contains_key(&(1, created_id)),
        "scanned artifact must be persisted in storage"
    );
}

#[tokio::test]
async fn wave5_oauth_account_rename_commits_natively() {
    let store = Wave5MockStore::new();
    let account_id = "oa_0123456789abcdef0123456789abcdef";
    let document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 2,
        "creators": [],
        "models": [],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": [],
        "subscription_accounts": [{
            "provider": "codex",
            "account_id": account_id,
            "subject_fingerprint": "0000000000000000000000000000000000000000000000000000000000000000",
            "secret_reference": "",
            "alias": "",
            "is_default": true,
            "expires_at": 0,
            "method": "browser",
            "credential_id": "cred_1",
        }],
        "subscription_tiers": {},
    });
    store.model_routing.lock().unwrap().insert(
        1,
        json!({"revision": 2, "updated_at": 1_700_000_000.0, "document": document}),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;
    let renamed = send_body(
        server.addr,
        "POST",
        "/api/v4/oauth/accounts/commands",
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "action": "rename",
            "provider": "codex",
            "account_id": account_id,
            "alias": "Work",
            "expected_revision": 2,
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(renamed.status, 200, "{}", renamed.text());
    assert_eq!(renamed.json()["data"]["revision"], 3);
    let stored = store
        .model_routing
        .lock()
        .unwrap()
        .get(&1)
        .cloned()
        .unwrap();
    assert_eq!(
        stored["document"]["subscription_accounts"][0]["alias"],
        "Work"
    );
}

#[tokio::test]
async fn wave5_provider_template_compile_returns_a_creatable_bundle() {
    let store = Wave5MockStore::new();
    let document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [{
            "creator_id": "openai",
            "model_id": "gpt-6.2-astra",
            "display_name": "GPT-6.2 Astra",
            "capabilities": ["text", "vision", "thinking"],
            "context_window": 200000,
            "quality_rank": 1,
        }],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": [],
    });
    store.model_routing.lock().unwrap().insert(
        1,
        json!({"revision": 1, "updated_at": 1_700_000_000.0, "document": document}),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;
    let compiled = send_body(
        server.addr,
        "POST",
        "/api/v4/providers/templates/compile",
        &[ADMIN, JSON_CT],
        br#"{"template_key":"openai"}"#,
    )
    .await;
    assert_eq!(compiled.status, 200, "{}", compiled.text());
    let bundle = compiled.json()["data"]["provider_bundle"].clone();
    assert_eq!(bundle["provider"]["provider_id"], "openai");
    assert!(bundle["offerings"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty()));
    // Chat recipes only reach offerings via the owner's known catalog
    // (here the single seeded gpt-6.2-astra row); media-kind recipes
    // additionally seed their Creator Model into the bundle.
    assert!(bundle["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["model"]["model_id"] == "gpt-6.2-astra"));
    assert!(bundle["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["model"]["model_id"] == "gpt-6.2-astra"
            || row["capabilities"].as_array().is_some_and(|caps| {
                caps.iter().any(|c| {
                    [
                        "image_gen",
                        "video_gen",
                        "audio_gen",
                        "tts",
                        "transcription",
                    ]
                    .contains(&c.as_str().unwrap_or_default())
                })
            })));

    let mut create = bundle;
    create["expected_revision"] = json!(1);
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/providers",
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&create).unwrap(),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.text());
    assert_eq!(
        created.json()["data"]["provider"]["provider"]["provider_id"],
        "openai"
    );
    assert_eq!(created.json()["data"]["revision"], 2);
}

#[tokio::test]
async fn wave5_provider_create_patch_delete_commit_natively() {
    let store = Wave5MockStore::new();
    let document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 3,
        "creators": [],
        "models": [],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": [],
    });
    store.model_routing.lock().unwrap().insert(
        1,
        json!({"revision": 3, "updated_at": 1_700_000_000.0, "document": document}),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;
    let bundle = json!({
        "provider": {
            "provider_id": "testprov",
            "name": "Test Provider",
            "scope": "owner",
        },
        "provider_access": {
            "provider_access_id": "pa_test",
            "provider_id": "testprov",
            "enabled": true,
            "quota_policy": {},
        },
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": [],
        "creators": [],
        "models": [],
        "expected_revision": 3,
    });
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/providers",
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&bundle).unwrap(),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.text());
    assert_eq!(created.json()["data"]["revision"], 4);
    assert_eq!(
        created.json()["data"]["provider"]["provider"]["provider_id"],
        "testprov"
    );

    let patched = send_body(
        server.addr,
        "PATCH",
        "/api/v4/providers/testprov",
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "provider": {
                "provider_id": "testprov",
                "name": "Test Provider Renamed",
                "scope": "owner",
            },
            "provider_access": {
                "provider_access_id": "pa_test",
                "provider_id": "testprov",
                "enabled": true,
                "quota_policy": {},
            },
            "connections": [],
            "credentials": [],
            "offerings": [],
            "deployments": [],
            "creators": [],
            "models": [],
            "expected_revision": 4,
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(patched.status, 200, "{}", patched.text());
    assert_eq!(patched.json()["data"]["revision"], 5);
    assert_eq!(
        patched.json()["data"]["provider"]["provider"]["name"],
        "Test Provider Renamed"
    );

    let deleted = send_body(
        server.addr,
        "DELETE",
        "/api/v4/providers/testprov",
        &[ADMIN, JSON_CT],
        br#"{"expected_revision":5}"#,
    )
    .await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());
    assert_eq!(deleted.json()["data"]["deleted"], "testprov");
    assert_eq!(deleted.json()["data"]["revision"], 6);
}

#[tokio::test]
async fn wave5_orchestrations_layout_devices_pair_code_and_automations_rfc7807() {
    let store = Wave5MockStore::new();
    store.credentials.lock().unwrap().insert(
        "key_desk_1".to_owned(),
        json!({
            "key_id": "key_desk_1",
            "owner_user_id": 1,
            "scopes": ["agents:bridge"],
            "name": "Desktop",
        }),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. orchestrations: POST /api/v4/orchestrations/layout
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/orchestrations/layout",
        &[AUTH1, JSON_CT],
        br#"{"definition":{"id":"wf1","name":"Demo","nodes":[{"id":"a","type":"start"},{"id":"b","type":"end"}],"edges":[{"from":"a","to":"b"}]}}"#,
    )
    .await;
    assert_eq!(r.status, 200, "orch layout: {}", r.text());
    assert!(r.json()["data"]["definition"]["nodes"].is_array());

    // 2. devices: POST /api/v4/desktop/pair-code & DELETE /api/v4/desktop/token/{key_id} (admin-only)
    assert_eq!(
        send_body(
            server.addr,
            "POST",
            "/api/v4/desktop/pair-code",
            &[AUTH1, JSON_CT],
            b"{}",
        )
        .await
        .status,
        403
    );
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/desktop/pair-code",
        &[ADMIN, JSON_CT],
        b"{}",
    )
    .await;
    assert_eq!(r.status, 201, "pair-code: {}", r.text());
    assert_eq!(r.json()["data"]["code"].as_str().unwrap().len(), 6);
    assert_eq!(
        send(
            server.addr,
            "DELETE",
            "/api/v4/desktop/token/key_desk_1",
            &[AUTH1],
        )
        .await
        .status,
        403
    );
    let r = send(
        server.addr,
        "DELETE",
        "/api/v4/desktop/token/key_desk_1",
        &[ADMIN],
    )
    .await;
    assert_eq!(r.status, 200);

    // 3. automations: POST trigger & approve missing -> exact RFC 7807 404
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/automations/definitions/def_missing/runs",
        &[AUTH1, JSON_CT],
        br#"{"expectedRevision":1,"requestId":"req-trigger-1"}"#,
    )
    .await;
    assert_rfc7807_problem(&r, 404, "automation_not_found");

    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/automations/runs/run_missing/approve",
        &[AUTH1, JSON_CT],
        br#"{"stepId":"step_1","expectedRevision":1,"requestId":"req-approve-1"}"#,
    )
    .await;
    assert_rfc7807_problem(&r, 404, "automation_not_found");
}

#[tokio::test]
async fn wave5_router_session_model_watchdog_portfolio_and_questions_rfc7807_and_isolation() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let r = send(server.addr, "GET", "/api/v4/router/projects", &[AUTH1]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["data"]["projects"], json!([]));

    store.seed_conversation(
        1,
        "conv_router_1",
        json!({
            "id": "conv_router_1",
            "title": "Router Conv",
            "metadata": {"settings": {"model": "claude-sonnet-4-6"}},
            "settings": {"model": "claude-sonnet-4-6"},
        }),
    );

    // Cross-owner isolation on session-model -> exact 403 permission_denied
    let foreign_sm = send_body(
        server.addr,
        "POST",
        "/api/v4/router/session-model",
        &[AUTH2, JSON_CT, ("Idempotency-Key", "sm-foreign")],
        br#"{"conversationId":"conv_router_1","model":null,"reason":"hijack"}"#,
    )
    .await;
    assert_rfc7807_problem(&foreign_sm, 403, "permission_denied");

    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/router/session-model",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "sm-1")],
        br#"{"conversationId":"conv_router_1","model":null,"reason":"reset to default"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "session-model: {}", r.text());

    // Watchdog review: missing Idempotency-Key -> 400, missing scope -> 403, valid -> 200 persisted
    let wd_no_key = send_body(
        server.addr,
        "POST",
        "/api/v4/router/watchdog/review",
        &[AUTH1, JSON_CT],
        br#"{"enabled":true}"#,
    )
    .await;
    assert_rfc7807_problem(&wd_no_key, 400, "bad_request");

    let wd_noscope = send_body(
        server.addr,
        "POST",
        "/api/v4/router/watchdog/review",
        &[NOSCOPE, JSON_CT, ("Idempotency-Key", "wd-noscope")],
        br#"{"enabled":true}"#,
    )
    .await;
    assert_rfc7807_problem(&wd_noscope, 403, "permission_denied");

    let wd_unopened = send_body(
        server.addr,
        "POST",
        "/api/v4/router/watchdog/review",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "wd-1")],
        br#"{"enabled":true}"#,
    )
    .await;
    let wd_body = assert_rfc7807_problem(&wd_unopened, 403, "permission_denied");
    assert!(
        wd_body["detail"]
            .as_str()
            .unwrap_or("")
            .contains("Open the Watchdog"),
        "expected unopened watchdog refusal, got {wd_body}"
    );

    // Portfolio review: invalid body -> 400, valid -> 200 persisted
    let pf_bad = send_body(
        server.addr,
        "POST",
        "/api/v4/router/portfolio/review",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "pf-bad")],
        br#"{"itemId":"p_missing","action":"dismiss"}"#,
    )
    .await;
    assert_rfc7807_problem(&pf_bad, 400, "bad_request");

    let pf_ok = send_body(
        server.addr,
        "POST",
        "/api/v4/router/portfolio/review",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "pf-1")],
        br#"{"enabled":true}"#,
    )
    .await;
    assert_eq!(pf_ok.status, 200, "portfolio review: {}", pf_ok.text());
    assert!(
        store
            .scheduler_tasks
            .lock()
            .unwrap()
            .keys()
            .any(|(u, tid)| *u == 1 && tid.contains("portfolio")),
        "portfolio review task must persist in scheduler store"
    );

    // Owner questions confirm-default: invalid body -> 400; missing question -> 409 owner_question_not_confirmable
    let q_bad = send_body(
        server.addr,
        "POST",
        "/api/v4/router/questions/confirm-default",
        &[AUTH1, JSON_CT],
        br#"{"questionId":"q_missing"}"#,
    )
    .await;
    assert_rfc7807_problem(&q_bad, 400, "bad_request");

    let q_miss = send_body(
        server.addr,
        "POST",
        "/api/v4/router/questions/confirm-default",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "q-confirm-1")],
        br#"{"coordinatorId":"coord_1","guidanceId":"g_missing"}"#,
    )
    .await;
    assert_rfc7807_problem(&q_miss, 409, "owner_question_not_confirmable");
}

#[tokio::test]
async fn wave5_tasks_conv_wire_mobile_qr_and_logs_clean_diagnostics() {
    let store = Wave5MockStore::new();
    store.seed_conversation(
        1,
        "conv_router_1",
        json!({
            "id": "conv_router_1",
            "title": "Router Conv",
            "metadata": {"settings": {"model": "claude-sonnet-4-6"}},
            "settings": {"model": "claude-sonnet-4-6"},
        }),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // tasks: GET /api/v4/tasks/conv-wire/{conv_id} (owned -> 200, missing -> 404, foreign -> 404)
    let r = send(
        server.addr,
        "GET",
        "/api/v4/tasks/conv-wire/conv_router_1",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "conv-wire owned: {}", r.text());
    let r_miss = send(
        server.addr,
        "GET",
        "/api/v4/tasks/conv-wire/conv_empty",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&r_miss, 404, "not_found");
    let r_foreign = send(
        server.addr,
        "GET",
        "/api/v4/tasks/conv-wire/conv_router_1",
        &[AUTH2],
    )
    .await;
    assert_rfc7807_problem(&r_foreign, 404, "not_found");

    // With no staged APK the connection QR works, but there is no download to authorize.
    for ep in ["/api/v4/mobile/android/link", "/api/v4/mobile/connect/link"] {
        assert_eq!(send(server.addr, "GET", ep, &[AUTH1]).await.status, 403);
        let r = send(server.addr, "GET", ep, &[ADMIN]).await;
        assert_eq!(r.status, 200, "{ep}: {}", r.text());
        if ep == "/api/v4/mobile/android/link" {
            let data = &r.json()["data"];
            assert_eq!(data["available"], false);
            assert_eq!(data["tokenEmbedded"], false);
            assert!(data["url"].is_null() && data["qr"].is_null());
            continue;
        }
        let qr = r.json()["data"]["qr"].as_str().unwrap_or("").to_owned();
        assert!(
            qr.starts_with("data:image/png;base64,"),
            "{ep} missing PNG data URI"
        );
    }

    // logs: POST /api/v4/logs/clean & GET /api/v4/logs/diagnostics (admin-only!)
    let dirty_log = (0..12)
        .map(|i| format!("\u{001b}[31m2026-12-01T12:00:{i:02}Z [INFO] worker:\u{001b}[0m line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/logs/clean",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({"text": dirty_log}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(r.status, 200, "logs clean: {}", r.text());
    assert!(r.json()["data"].is_object());
    let denied = send(server.addr, "GET", "/api/v4/logs/diagnostics", &[AUTH1]).await;
    assert_rfc7807_problem(&denied, 403, "permission_denied");
    let ok = send(server.addr, "GET", "/api/v4/logs/diagnostics", &[ADMIN]).await;
    assert_eq!(ok.status, 200);
}

#[tokio::test]
async fn logs_diagnostics_replays_legacy_error_rotations_for_admins() {
    let (server, data_dir, _) = start_wave5_server(Wave5MockStore::new()).await;
    let route = "/api/v4/logs/diagnostics";
    let empty = send(server.addr, "GET", route, &[ADMIN]).await.json();
    let timestamp = empty["data"]["generated_at"].as_str().unwrap();
    let legacy_timestamp = timestamp[..19].replace('T', " ");
    let error = |request| {
        format!("{legacy_timestamp} [ERROR] fixture.worker [Thread-1]: Storage request {request} failed\n")
    };
    let logs = data_dir.parent().unwrap().join("logs");
    std::fs::create_dir(&logs).unwrap();
    std::fs::write(
        logs.join("error.log"),
        format!(
            "{}2000-01-01 12:00:00 [ERROR] expired [Thread-1]: Expired record\n",
            error(101)
        ),
    )
    .unwrap();
    std::fs::write(logs.join("error.log.1"), error(102)).unwrap();
    std::fs::write(logs.join("error.log.archive"), error(103)).unwrap();

    let denied = send(server.addr, "GET", route, &[AUTH1]).await;
    assert_eq!(denied.status, 403);
    let report = send(server.addr, "GET", route, &[ADMIN]).await;
    assert_eq!(report.status, 200, "{}", report.text());
    let report = report.json();
    let report = &report["data"];
    assert_eq!(report["summary"]["source"], "error_log_fallback");
    assert_eq!(report["summary"]["physical_checkpoints"], 2);
    assert_eq!(report["summary"]["occurrences"], 2);
    assert_eq!(
        report["summary"].get("correlation_occurrences"),
        Some(&Value::Null)
    );
    assert_eq!(report["summary"]["unique_fingerprints"], 1);
    assert_eq!(report["incidents"][0]["logger"], "fixture.worker");
    assert_eq!(
        report["incidents"][0]["template"],
        "Storage request <n> failed"
    );
    assert_eq!(report["timeline"], json!([]));

    let filtered = send(
        server.addr,
        "GET",
        &format!("{route}?request_id=101"),
        &[ADMIN],
    )
    .await;
    assert_eq!(filtered.status, 200);
    assert_eq!(
        filtered.json()["data"]["summary"]["source"],
        "incident_journal"
    );
    assert_eq!(filtered.json()["data"]["incidents"], json!([]));

    let journal = logs.join("incident.jsonl");
    let expired =
        json!({"timestamp": "2000-01-01T12:00:00+00:00", "fingerprint": "expired"}).to_string();
    std::fs::write(&journal, &expired).unwrap();
    let fallback = send(server.addr, "GET", route, &[ADMIN]).await.json();
    let summary = &fallback["data"]["summary"];
    assert_eq!(summary["source"], "error_log_fallback");
    assert_eq!(summary["occurrences"], 2);
    assert_eq!(
        summary["bytes_scanned"].as_u64(),
        Some(
            expired.len() as u64
                + std::fs::metadata(logs.join("error.log")).unwrap().len()
                + std::fs::metadata(logs.join("error.log.1")).unwrap().len()
        )
    );

    std::fs::write(
        &journal,
        json!({
            "timestamp": timestamp, "level": "ERROR", "logger": "fixture.structured",
            "fingerprint": "fixture", "occurrence_delta": 3, "request_id": "fixture-request",
        })
        .to_string(),
    )
    .unwrap();
    let preferred = send(server.addr, "GET", route, &[ADMIN]).await.json();
    let preferred = &preferred["data"];
    assert_eq!(preferred["summary"]["source"], "incident_journal");
    assert_eq!(preferred["summary"]["occurrences"], 3);
    assert_eq!(
        preferred["summary"]["correlation_occurrences"]["request_id"],
        3
    );

    std::fs::write(journal, vec![b'x'; 8 * 1024 * 1024 + 1]).unwrap();
    let bounded = send(server.addr, "GET", route, &[ADMIN]).await.json();
    let bounded = &bounded["data"];
    assert_eq!(bounded["summary"]["source"], "incident_journal");
    assert_eq!(bounded["summary"]["bytes_scanned"], 8 * 1024 * 1024);
    assert_eq!(bounded["summary"]["scan_truncated"], true);
    assert_eq!(bounded["incidents"], json!([]));
}

#[tokio::test]
async fn memory_toggle_persists_only_the_enabled_field_of_visible_skill_packages() {
    let (server, data_dir, _) = start_wave5_server(Wave5MockStore::new()).await;
    let project = data_dir.join("project");
    let other_project = data_dir.join("other-project");
    std::fs::create_dir_all(&other_project).unwrap();
    let owner_dir = data_dir.join("skills/users/1/installed-demo");
    let other_owner_dir = data_dir.join("skills/users/2/foreign-demo");
    let legacy_dir = data_dir.join("skills/global/legacy-demo");
    let project_dir = project.join(".tofu/skills/project-demo");
    let original = concat!(
        "---\r\n",
        "# preserved annotation\r\n",
        "name: 'Installed demo'\r\n",
        "metadata: {\"openclaw\":{\"always\":true}}\r\n",
        "allow_implicit_invocation: false\r\n",
        "---\r\n",
        "The body stays intact.\r\nenabled: true\r\n",
    );
    for dir in [&owner_dir, &other_owner_dir, &legacy_dir, &project_dir] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), original).unwrap();
    }
    let manifest = owner_dir.join(".skill-origin.json");
    let manifest_bytes = br#"{"source_registry":"fixture","source_revision":"original"}"#;
    std::fs::write(&manifest, manifest_bytes).unwrap();
    let query = |root: &Path| {
        url::form_urlencoded::Serializer::new(String::new())
            .append_pair("project_path", root.to_str().unwrap())
            .finish()
    };
    let toggle = |id: &str, root: &Path| format!("/api/v4/memory/{id}/toggle?{}", query(root));
    let owner_toggle = toggle("installed-demo", &project);
    let original_owner_bytes = std::fs::read(owner_dir.join("SKILL.md")).unwrap();
    let unauthenticated = send(server.addr, "POST", &owner_toggle, &[]).await;
    assert_eq!(unauthenticated.status, 401);
    assert_eq!(
        send(server.addr, "POST", &owner_toggle, &[AUTH2])
            .await
            .status,
        404
    );
    assert_eq!(
        std::fs::read(owner_dir.join("SKILL.md")).unwrap(),
        original_owner_bytes
    );
    let disabled = send(server.addr, "POST", &owner_toggle, &[AUTH1]).await;
    assert_eq!(disabled.status, 200, "{}", disabled.text());
    assert_eq!(disabled.json()["data"]["id"], "installed-demo");
    assert_eq!(disabled.json()["data"]["is_package"], true);
    assert_eq!(disabled.json()["data"]["enabled"], false);
    let disabled_bytes = original.replacen("\r\n---\r\n", "\r\nenabled: false\r\n---\r\n", 1);
    assert_eq!(
        std::fs::read(owner_dir.join("SKILL.md")).unwrap(),
        disabled_bytes.as_bytes()
    );
    assert_eq!(std::fs::read(&manifest).unwrap(), manifest_bytes);

    let invalid = send_body(
        server.addr,
        "POST",
        &owner_toggle,
        &[AUTH1, JSON_CT],
        br#"{"enabled":"true"}"#,
    )
    .await;
    assert_eq!(invalid.status, 400);
    assert_eq!(
        std::fs::read(owner_dir.join("SKILL.md")).unwrap(),
        disabled_bytes.as_bytes()
    );
    let cold_list = |root: &Path| format!("/api/v4/skills?{}", query(root));
    let fresh = send(server.addr, "GET", &cold_list(&project), &[AUTH1]).await;
    assert_eq!(fresh.status, 200, "{}", fresh.text());
    let fresh = fresh.json();
    let fresh_owner = fresh["data"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["id"] == "installed-demo")
        .unwrap();
    assert_eq!(fresh_owner["enabled"], false);
    assert_eq!(fresh_owner["source_registry"], "fixture");

    for _ in 0..2 {
        let enabled = send_body(
            server.addr,
            "POST",
            &owner_toggle,
            &[AUTH1, JSON_CT],
            br#"{"enabled":true}"#,
        )
        .await;
        assert_eq!(enabled.status, 200, "{}", enabled.text());
        assert_eq!(enabled.json()["data"]["enabled"], true);
    }
    let enabled_bytes = disabled_bytes.replacen("enabled: false\r\n", "enabled: true\r\n", 1);
    assert_eq!(
        std::fs::read(owner_dir.join("SKILL.md")).unwrap(),
        enabled_bytes.as_bytes()
    );
    assert_eq!(std::fs::read(&manifest).unwrap(), manifest_bytes);
    assert_eq!(
        send_body(
            server.addr,
            "POST",
            "/api/v4/skills/installed-demo/toggle",
            &[AUTH1, JSON_CT],
            br#"{"enabled":false}"#,
        )
        .await
        .status,
        403
    );
    let settings_toggle = send_body(
        server.addr,
        "POST",
        "/api/v4/skills/installed-demo/toggle",
        &[ADMIN, JSON_CT],
        br#"{"enabled":false}"#,
    )
    .await;
    assert_eq!(settings_toggle.status, 200, "{}", settings_toggle.text());
    assert_eq!(settings_toggle.json()["data"]["enabled"], false);
    assert_eq!(
        std::fs::read(owner_dir.join("SKILL.md")).unwrap(),
        disabled_bytes.as_bytes()
    );

    for (id, root, auth) in [
        ("foreign-demo", &project, AUTH1),
        ("legacy-demo", &project, AUTH2),
        ("project-demo", &other_project, AUTH1),
    ] {
        let reply = send(server.addr, "POST", &toggle(id, root), &[auth]).await;
        assert_eq!(reply.status, 404, "{}", reply.text());
    }
    assert_eq!(
        std::fs::read(other_owner_dir.join("SKILL.md")).unwrap(),
        original.as_bytes()
    );
    for (id, dir) in [("legacy-demo", &legacy_dir), ("project-demo", &project_dir)] {
        assert_eq!(
            std::fs::read(dir.join("SKILL.md")).unwrap(),
            original.as_bytes()
        );
        let reply = send(server.addr, "POST", &toggle(id, &project), &[AUTH1]).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(reply.json()["data"]["enabled"], false);
        assert_eq!(
            std::fs::read(dir.join("SKILL.md")).unwrap(),
            disabled_bytes.as_bytes()
        );
    }
    #[cfg(unix)]
    {
        std::fs::create_dir_all(other_project.join(".tofu")).unwrap();
        std::os::unix::fs::symlink(
            project.join(".tofu/skills"),
            other_project.join(".tofu/skills"),
        )
        .unwrap();
        let escaped = send(
            server.addr,
            "POST",
            &toggle("project-demo", &other_project),
            &[AUTH1],
        )
        .await;
        assert_eq!(escaped.status, 404, "{}", escaped.text());
        assert_eq!(
            std::fs::read(project_dir.join("SKILL.md")).unwrap(),
            disabled_bytes.as_bytes()
        );
    }
    let malformed_dir = data_dir.join("skills/users/1/malformed-demo");
    std::fs::create_dir_all(&malformed_dir).unwrap();
    let malformed = original.replacen(
        "\r\n---\r\n",
        "\r\nenabled: true\r\nenabled: false\r\n---\r\n",
        1,
    );
    std::fs::write(malformed_dir.join("SKILL.md"), &malformed).unwrap();
    let rejected = send(
        server.addr,
        "POST",
        &toggle("malformed-demo", &project),
        &[AUTH1],
    )
    .await;
    assert_eq!(rejected.status, 409, "{}", rejected.text());
    assert_eq!(rejected.json()["code"], "memory_package_toggle_unavailable");
    assert_eq!(
        std::fs::read(malformed_dir.join("SKILL.md")).unwrap(),
        malformed.as_bytes()
    );
}

#[tokio::test]
async fn memory_toggle_preserves_nested_skill_metadata_and_openai_sidecars() {
    let (server, data_dir, _) = start_wave5_server(Wave5MockStore::new()).await;
    let project = data_dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("project_path", project.to_str().unwrap())
        .finish();
    let cases = [
        (
            "nested-demo",
            concat!(
                "---\nname: Nested demo\n",
                "allow_implicit_invocation: false\n",
                "metadata:\n  openclaw:\n    always: true\n",
                "  unknown:\n    owner_note: preserve this\n",
                "---\nParagraph stays intact.\n",
            ),
            None,
        ),
        (
            "policy-demo",
            "---\nname: Sidecar demo\n---\nBody stays intact.\n",
            Some(concat!(
                "policy:\n  allow_implicit_invocation: false\n",
                "unknown:\n  nested:\n    untouched: true\n",
            )),
        ),
    ];
    let mut replies = Vec::new();
    for (id, skill, sidecar) in cases {
        let package = data_dir.join("skills/users/1").join(id);
        let agents = package.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let instruction = package.join("SKILL.md");
        let policy = agents.join("openai.yaml");
        std::fs::write(&instruction, skill).unwrap();
        if let Some(text) = sidecar {
            std::fs::write(&policy, text).unwrap();
        }
        let route = format!("/api/v4/memory/{id}/toggle?{query}");
        replies.push((
            send(server.addr, "POST", &route, &[AUTH1]).await,
            id,
            instruction,
            skill,
            policy,
            sidecar,
        ));
    }
    assert!(
        replies.iter().all(|(reply, ..)| reply.status == 200),
        "{:?}",
        replies
            .iter()
            .map(|(reply, id, ..)| (id, reply.status, reply.text()))
            .collect::<Vec<_>>()
    );
    for (reply, id, instruction, skill, policy, sidecar) in replies {
        let response = reply.json();
        assert_eq!(response["data"]["id"], id);
        assert_eq!(response["data"]["enabled"], false);
        assert_eq!(response["data"]["allow_implicit_invocation"], false);
        assert_eq!(response["data"]["always"], id == "nested-demo");
        let expected = skill.replacen("\n---\n", "\nenabled: false\n---\n", 1);
        let persisted = std::fs::read_to_string(instruction).unwrap();
        assert_eq!(persisted, expected);
        let (cold_metadata, _) = tofu_memory::frontmatter::parse_frontmatter(&persisted);
        assert_eq!(cold_metadata["enabled"], false);
        if let Some(text) = sidecar {
            assert_eq!(std::fs::read(policy).unwrap(), text.as_bytes());
        }
    }
}

#[tokio::test]
async fn memory_merge_lists_all_missing_sources_before_writing() {
    let (server, data_dir, _) = start_wave5_server(Wave5MockStore::new()).await;
    let project = data_dir.join("merge-project");
    std::fs::create_dir(&project).unwrap();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("project_path", project.to_str().unwrap())
        .finish();
    let memory_route = format!("/api/v4/memory?{query}");
    let merge_route = format!("/api/v4/memory/merge?{query}");
    let global = data_dir.join("memories/global");
    let project_memories = project.join(".tofu/memories");

    let first = send_body(
        server.addr,
        "POST",
        &memory_route,
        &[AUTH1, JSON_CT],
        br#"{"name":"First merge source","body":"Preserve these bytes","scope":"global"}"#,
    )
    .await;
    assert_eq!(first.status, 201, "{}", first.text());
    let first_json = first.json();
    let first_id = first_json["data"]["id"].as_str().unwrap();
    let first_file = global.join(format!("{first_id}.md"));
    let first_bytes = std::fs::read(&first_file).unwrap();

    let missing = send_body(
        server.addr,
        "POST",
        &merge_route,
        &[AUTH1, JSON_CT],
        json!({
            "memory_ids": ["missing-zeta", first_id, "missing-alpha"],
            "name": "Rejected merge",
            "body": "Unpublished",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(missing.status, 400, "{}", missing.text());
    assert_eq!(
        missing.json()["detail"],
        "Memories not found: missing-zeta, missing-alpha"
    );
    assert_eq!(std::fs::read(&first_file).unwrap(), first_bytes);
    assert_eq!(std::fs::read_dir(&global).unwrap().count(), 1);
    assert!(!project_memories.exists());

    let invalid_file = global.join("invalid-source.md");
    std::fs::write(&invalid_file, [0xff, 0x00]).unwrap();
    let unreadable = send_body(
        server.addr,
        "POST",
        &merge_route,
        &[AUTH1, JSON_CT],
        json!({
            "memory_ids": [first_id, "invalid-source", "also-missing"],
            "name": "Unreadable merge",
            "body": "Unpublished",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(unreadable.status, 409, "{}", unreadable.text());
    assert_eq!(unreadable.json()["code"], "memory_merge_source_unavailable");
    assert_eq!(
        unreadable.json()["detail"],
        "Cannot read merge sources: invalid-source"
    );
    assert_eq!(std::fs::read(&first_file).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&invalid_file).unwrap(), [0xff, 0x00]);
    assert!(!project_memories.exists());
    let current = send(
        server.addr,
        "GET",
        &format!("/api/v4/memory/{first_id}?{query}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(current.status, 200, "{}", current.text());
    assert_eq!(current.json()["data"]["body"], "Preserve these bytes");

    let second = send_body(
        server.addr,
        "POST",
        &memory_route,
        &[AUTH1, JSON_CT],
        br#"{"name":"Second merge source","body":"Its own content","scope":"global"}"#,
    )
    .await;
    assert_eq!(second.status, 201, "{}", second.text());
    let second_json = second.json();
    let second_id = second_json["data"]["id"].as_str().unwrap();
    let merged = send_body(
        server.addr,
        "POST",
        &merge_route,
        &[AUTH1, JSON_CT],
        json!({
            "memory_ids": [first_id, second_id],
            "name": "Accepted merge",
            "body": "Verified merged content",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(merged.status, 201, "{}", merged.text());
    let merged = merged.json();
    assert_eq!(
        merged["data"]["merged_memory"]["body"],
        "Verified merged content"
    );
    assert_eq!(merged["data"]["deleted_ids"], json!([first_id, second_id]));
    assert_eq!(merged["data"]["failed_ids"], json!([]));
    assert!(!first_file.exists());
    assert!(!global.join(format!("{second_id}.md")).exists());
    assert_eq!(std::fs::read(&invalid_file).unwrap(), [0xff, 0x00]);
    assert_eq!(std::fs::read_dir(&project_memories).unwrap().count(), 1);

    let legacy_project = data_dir.join("unmigrated-project");
    let legacy_dir = legacy_project.join(".tofu/skills");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_file = legacy_dir.join("legacy-source.md");
    let legacy_bytes = b"---\nname: Legacy source\n---\nKeep this file in place\n";
    std::fs::write(&legacy_file, legacy_bytes).unwrap();
    let legacy_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("project_path", legacy_project.to_str().unwrap())
        .finish();
    let legacy = send_body(
        server.addr,
        "POST",
        &format!("/api/v4/memory/merge?{legacy_query}"),
        &[AUTH1, JSON_CT],
        br#"{"memory_ids":["legacy-source","missing-legacy-peer"],"name":"Rejected migration"}"#,
    )
    .await;
    assert_eq!(legacy.status, 409, "{}", legacy.text());
    assert_eq!(legacy.json()["code"], "memory_merge_source_unavailable");
    assert_eq!(std::fs::read(legacy_file).unwrap(), legacy_bytes);
    assert!(!legacy_project.join(".tofu/memories").exists());
}

#[tokio::test]
async fn wave5_flat_memory_crud_toggle_merge_clear_and_readback() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let c1 = send_body(
        server.addr,
        "POST",
        "/api/v4/memory",
        &[AUTH1, JSON_CT],
        br#"{"name":"First Lesson","body":"Check error codes carefully.","scope":"global"}"#,
    )
    .await;
    assert_eq!(c1.status, 201, "create mem 1: {}", c1.text());
    let id1 = c1.json()["data"]["id"].as_str().unwrap().to_owned();

    let c2 = send_body(
        server.addr,
        "POST",
        "/api/v4/memory",
        &[AUTH1, JSON_CT],
        br#"{"name":"Second Lesson","body":"Verify ETags on every read.","scope":"global"}"#,
    )
    .await;
    assert_eq!(c2.status, 201);
    let id2 = c2.json()["data"]["id"].as_str().unwrap().to_owned();

    let upd = send_body(
        server.addr,
        "PUT",
        &format!("/api/v4/memory/{id1}"),
        &[AUTH1, JSON_CT],
        br#"{"name":"First Lesson Updated","body":"Check RFC 7807 codes."}"#,
    )
    .await;
    assert_eq!(upd.status, 200, "update mem: {}", upd.text());
    assert_eq!(upd.json()["data"]["name"], "First Lesson Updated");

    // Read-back verifies updated content persisted
    let get1 = send(
        server.addr,
        "GET",
        &format!("/api/v4/memory/{id1}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(get1.status, 200);
    assert_eq!(get1.json()["data"]["name"], "First Lesson Updated");
    assert_eq!(get1.json()["data"]["body"], "Check RFC 7807 codes.");

    let tog = send_body(
        server.addr,
        "POST",
        &format!("/api/v4/memory/{id1}/toggle"),
        &[AUTH1, JSON_CT],
        b"{}",
    )
    .await;
    assert_eq!(tog.status, 200);
    assert_eq!(tog.json()["data"]["enabled"], false);

    let mrg = send_body(
        server.addr,
        "POST",
        "/api/v4/memory/merge",
        &[AUTH1, JSON_CT],
        format!(
            r#"{{"memory_ids":["{id1}","{id2}"],"name":"Merged Lesson","body":"Combined guidance"}}"#
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(mrg.status, 201, "merge mem: {}", mrg.text());
    let merged_id = mrg.json()["data"]["merged_memory"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let del = send(
        server.addr,
        "DELETE",
        &format!("/api/v4/memory/{merged_id}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(del.status, 200);

    let after_del = send(
        server.addr,
        "GET",
        &format!("/api/v4/memory/{merged_id}"),
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&after_del, 404, "not_found");

    // Clear requires confirm=true (RFC 7807 400 without, 200 with).
    let clr_bad = send_body(
        server.addr,
        "POST",
        "/api/v4/memory/actions/clear",
        &[AUTH1, JSON_CT],
        br#"{"confirm":false}"#,
    )
    .await;
    assert_rfc7807_problem(&clr_bad, 400, "bad_request");

    let clr = send_body(
        server.addr,
        "POST",
        "/api/v4/memory/actions/clear",
        &[AUTH1, JSON_CT],
        br#"{"confirm":true}"#,
    )
    .await;
    assert_eq!(clr.status, 200, "clear mem: {}", clr.text());
}

#[tokio::test]
async fn wave5_user_context_crud_isolation_delete_and_undo_rfc7807() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let ctx_get = send(server.addr, "GET", "/api/v4/context", &[AUTH1]).await;
    assert_eq!(ctx_get.status, 200);
    assert_eq!(ctx_get.json()["data"]["items"], json!([]));

    let ctx_add = send_body(
        server.addr,
        "POST",
        "/api/v4/context",
        &[AUTH1, JSON_CT],
        br#"{"type":"response_preference","text":"Prefer concise Rust code."}"#,
    )
    .await;
    assert_eq!(ctx_add.status, 201, "context add: {}", ctx_add.text());
    let item_id = ctx_add.json()["data"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Owner 2 isolation: cannot see or delete Owner 1's context item!
    let ctx2 = send(server.addr, "GET", "/api/v4/context", &[AUTH2]).await;
    assert_eq!(ctx2.status, 200);
    assert_eq!(ctx2.json()["data"]["items"], json!([]));

    let ctx2_del = send(
        server.addr,
        "DELETE",
        &format!("/api/v4/context/{item_id}"),
        &[AUTH2],
    )
    .await;
    assert_rfc7807_problem(&ctx2_del, 404, "not_found");

    // Owner 1 updates item -> 200 + GET read-back confirms updated text
    let ctx_upd = send_body(
        server.addr,
        "PUT",
        &format!("/api/v4/context/{item_id}"),
        &[AUTH1, JSON_CT],
        br#"{"text":"Prefer concise safe Rust code."}"#,
    )
    .await;
    assert_eq!(ctx_upd.status, 200);

    let ctx_readback = send(server.addr, "GET", "/api/v4/context", &[AUTH1]).await;
    assert_eq!(ctx_readback.status, 200);
    assert_eq!(
        ctx_readback.json()["data"]["items"][0]["text"],
        "Prefer concise safe Rust code."
    );

    // Owner 1 deletes existing item -> exact 200 + read-back confirms empty
    let ctx_del_ok = send(
        server.addr,
        "DELETE",
        &format!("/api/v4/context/{item_id}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(
        ctx_del_ok.status,
        200,
        "delete existing: {}",
        ctx_del_ok.text()
    );
    assert_eq!(ctx_del_ok.json()["data"]["deleted"], true);

    let after_del = send(server.addr, "GET", "/api/v4/context", &[AUTH1]).await;
    assert_eq!(after_del.status, 200);
    assert_eq!(after_del.json()["data"]["items"], json!([]));

    // Deleting the already-removed item -> exact RFC 7807 404
    let ctx_del_miss = send(
        server.addr,
        "DELETE",
        &format!("/api/v4/context/{item_id}"),
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&ctx_del_miss, 404, "not_found");

    // Bulk replace PUT /api/v4/context -> 200 + read-back verifies replacement
    let ctx_put = send_body(
        server.addr,
        "PUT",
        "/api/v4/context",
        &[AUTH1, JSON_CT],
        br#"{"items":[{"type":"response_preference","text":"Safe Rust only"}]}"#,
    )
    .await;
    assert_eq!(ctx_put.status, 200, "context put: {}", ctx_put.text());

    let after_put = send(server.addr, "GET", "/api/v4/context", &[AUTH1]).await;
    assert_eq!(after_put.status, 200);
    assert_eq!(
        after_put.json()["data"]["items"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        after_put.json()["data"]["items"][0]["text"],
        "Safe Rust only"
    );

    // Missing change undo -> exact RFC 7807 404
    let undo_miss = send_body(
        server.addr,
        "POST",
        "/api/v4/context/changes/chg_missing/undo",
        &[AUTH1, JSON_CT],
        b"{}",
    )
    .await;
    assert_rfc7807_problem(&undo_miss, 404, "not_found");
}

#[tokio::test]
async fn wave5_profile_and_owner_memory_explain_found_and_missing() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. Profile GET/PUT + GET read-back + pending missing -> RFC 7807 404
    let prof_get = send(server.addr, "GET", "/api/v4/profile", &[AUTH1]).await;
    assert_eq!(prof_get.status, 200);
    let prof_put = send_body(
        server.addr,
        "PUT",
        "/api/v4/profile",
        &[AUTH1, JSON_CT],
        br###"{"body":"## About Me\nSystems engineer."}"###,
    )
    .await;
    assert_eq!(prof_put.status, 200);

    let prof_after = send(server.addr, "GET", "/api/v4/profile", &[AUTH1]).await;
    assert_eq!(prof_after.status, 200);
    assert!(prof_after.json()["data"]["body"]
        .as_str()
        .unwrap_or("")
        .contains("Systems engineer."));

    let pend = send_body(
        server.addr,
        "POST",
        "/api/v4/profile/pending/pend_missing",
        &[AUTH1, JSON_CT],
        br#"{"accept":false}"#,
    )
    .await;
    assert_rfc7807_problem(&pend, 404, "not_found");

    // 2. Owner-memory search & explain: missing -> RFC 7807 404; present -> 200 + cross-owner 404
    let ctx_add = send_body(
        server.addr,
        "POST",
        "/api/v4/context",
        &[AUTH1, JSON_CT],
        br#"{"type":"response_preference","text":"Prefer explicit types."}"#,
    )
    .await;
    assert_eq!(ctx_add.status, 201);
    let ctx_id = ctx_add.json()["data"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let om = send(server.addr, "GET", "/api/v4/owner-memory", &[AUTH1]).await;
    assert_eq!(om.status, 200);

    let om_miss = send(
        server.addr,
        "GET",
        "/api/v4/owner-memory/nonexistent_item",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&om_miss, 404, "not_found");

    // ?conversation_id= with missing item -> exact RFC 7807 404
    let om_conv_miss = send(
        server.addr,
        "GET",
        "/api/v4/owner-memory/any_item?conversation_id=conv_1",
        &[AUTH1],
    )
    .await;
    assert_rfc7807_problem(&om_conv_miss, 404, "not_found");
    assert_eq!(om_conv_miss.headers.get("x-proxied-by"), None);

    // ?conversation_id= with present owned item -> exact 200 + item body
    let om_conv_found = send(
        server.addr,
        "GET",
        &format!("/api/v4/owner-memory/{ctx_id}?conversation_id=conv_1"),
        &[AUTH1],
    )
    .await;
    assert_eq!(
        om_conv_found.status,
        200,
        "explain found: {}",
        om_conv_found.text()
    );
    assert_eq!(om_conv_found.headers.get("x-proxied-by"), None);
    assert_eq!(om_conv_found.json()["data"]["item"]["id"], ctx_id);

    // Owner 2 cannot explain Owner 1's context item -> exact 404
    let om_foreign = send(
        server.addr,
        "GET",
        &format!("/api/v4/owner-memory/{ctx_id}?conversation_id=conv_1"),
        &[AUTH2],
    )
    .await;
    assert_rfc7807_problem(&om_foreign, 404, "not_found");
}

#[tokio::test]
async fn wave5_conversations_search_resolve_export_sync_turns_images_autopilot_and_flow_trace() {
    let store = Wave5MockStore::new();
    store.seed_conversation(
        1,
        "conv_w5",
        json!({
            "id": "conv_w5",
            "metadata": {"title":"Wave 5 Chat", "rev":2},
            "message_page": {"total_count":2,"start":0,"end":2},
            "title": "Wave 5 Chat",
            "settings": {"model": "claude-sonnet-4-6", "autopilotEnabled": false},
            "settingsVersion": 1,
            "messages": [
                {"role": "user", "content": "Hello"},
                {"role": "assistant", "content": "Hi there!"},
            ],
            "created_at": 1_700_000_000_000i64,
            "updated_at": 1_700_000_000_000i64,
        }),
    );
    store.seed_turn(
        1,
        "conv_w5",
        "turn_a",
        json!({
            "turnId": "turn_a",
            "conversationId": "conv_w5",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {
                "content": "Done",
                "toolRounds": [{
                    "round": 0,
                    "status": "done",
                    "toolCallId": "tc_1",
                    "toolName": "read_files",
                    "toolContent": "matched line",
                    "results": [{"output": "matched line"}],
                    "executionEffect": {
                        "operationId": "0123456789abcdef0123456789abcdef",
                        "scope": "other",
                    },
                }],
            },
        }),
    );
    store.seed_turn(
        1,
        "conv_w5",
        "turn_plain",
        json!({
            "turnId": "turn_plain",
            "conversationId": "conv_w5",
            "actor": "assistant",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {
                "content": "Initial",
            },
        }),
    );
    // 1x1 PNG bytes base64
    store.turn_images.lock().unwrap().insert(
        (1, "conv_w5".to_owned(), "turn_a".to_owned(), 0),
        json!({"base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}),
    );
    store.task_results.lock().unwrap().insert(
        (1, "task_flow_1".to_owned()),
        json!({
            "user_id": 1,
            "metadata": {
                "flowLabel": "deep_dive",
                "flowTrace": [{"step": "search", "ms": 42}],
            },
        }),
    );

    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. Search
    let r = send(
        server.addr,
        "GET",
        "/api/v4/conversations/search?q=Wave",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "search: {}", r.text());
    assert_eq!(r.json()["data"]["items"].as_array().unwrap().len(), 1);

    // 2. Config / Settings resolve (3 endpoints)
    for (method, ep) in [
        ("POST", "/api/v4/conversations/config/resolve"),
        ("POST", "/api/v4/conversations/settings/resolve"),
        ("PATCH", "/api/v4/conversations/conv_w5/settings/resolve"),
    ] {
        let r = send_body(
            server.addr,
            method,
            ep,
            &[AUTH1, JSON_CT],
            br#"{"conv_settings":{"model":"opus-high","desktopEnabled":true,"desktopControlEnabled":true},"overrides":{"planMode":true}}"#,
        )
        .await;
        assert_eq!(r.status, 200, "{method} {ep}: {}", r.text());
    }

    // A stale copy of composer settings cannot re-grant desktop access.
    let stored =
        || store.conversations.lock().unwrap()[&(1, "conv_w5".to_owned())]["settings"].clone();
    assert!(stored().get("desktopEnabled").is_none());
    assert!(stored().get("desktopControlEnabled").is_none());
    let grant = send_body(
        server.addr,
        "PATCH",
        "/api/v4/conversations/conv_w5/settings",
        &[AUTH1, JSON_CT],
        br#"{"desktopEnabled":true,"desktopControlEnabled":true}"#,
    )
    .await;
    assert_eq!(grant.status, 200, "desktop control grant: {}", grant.text());
    assert_eq!(stored()["desktopEnabled"], true);
    assert_eq!(stored()["desktopControlEnabled"], true);

    // 3. Export markdown (native raw text/markdown)
    let r = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_w5/export?format=markdown",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "export md: {}", r.text());
    assert!(r
        .headers
        .get("content-type")
        .unwrap()
        .starts_with("text/markdown"));
    assert!(r.text().contains("Hello") && r.text().contains("Hi there!"));

    // 4. Sync snapshot (idle)
    let r = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_w5/sync",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "sync: {}", r.text());
    assert_eq!(r.json()["heartbeatIntervalMs"], 15000);

    // 5. Turn tool-results, images (+ 304), tool-effects
    let scope_q = "projectionRevision=1&ownerScope=104a034cec8a9585ee0f250a";
    let r = send(
        server.addr,
        "GET",
        &format!("/api/v4/conversations/conv_w5/turns/turn_a/tool-results/0?{scope_q}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "tool-results: {}", r.text());
    let r_img = send(
        server.addr,
        "GET",
        &format!("/api/v4/conversations/conv_w5/turns/turn_a/images/0?{scope_q}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(r_img.status, 200, "turn image: {}", r_img.text());
    assert_eq!(r_img.headers.get("content-type").unwrap(), "image/png");
    let img_etag = r_img.headers.get("etag").cloned().unwrap();
    let r_img_304 = send(
        server.addr,
        "GET",
        &format!("/api/v4/conversations/conv_w5/turns/turn_a/images/0?{scope_q}"),
        &[AUTH1, ("If-None-Match", &img_etag)],
    )
    .await;
    assert_eq!(r_img_304.status, 304);

    let r = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_w5/turns/turn_a/tool-effects/0123456789abcdef0123456789abcdef?ownerScope=104a034cec8a9585ee0f250a",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "tool-effects: {}", r.text());

    // 6. Turn mutations: perception (valid 200 + contract violation 400), PATCH turn, POST turns/settled
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_w5/turns/turn_a/perception",
        &[AUTH1, JSON_CT],
        br#"{"observationId":"obs_1","attemptId":"att_1","clientId":"cli_1","kind":"terminal_painted"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "perception: {}", r.text());
    let r_bad = send_body(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_w5/turns/turn_a/perception",
        &[AUTH1, JSON_CT],
        br#"{"observationId":"obs_1","attemptId":"att_1","kind":"seen"}"#,
    )
    .await;
    assert_eq!(r_bad.status, 400, "perception bad: {}", r_bad.text());
    assert!(r_bad.json()["violations"].is_array());

    let r = send_body(
        server.addr,
        "PATCH",
        "/api/v4/conversations/conv_w5/turns/turn_plain",
        &[AUTH1, JSON_CT],
        br#"{"expectedProjectionRevision":1,"projection":{"content":"Edited"}}"#,
    )
    .await;
    assert_eq!(r.status, 200, "patch turn: {}", r.text());

    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/conversations/conv_w5/turns/settled",
        &[AUTH1, JSON_CT],
        br#"{"commandId":"cmd_s1","actor":"assistant","kind":"ingested","projection":{"content":"Settled"}}"#,
    )
    .await;
    assert_eq!(r.status, 200, "settled turn: {}", r.text());

    // 7. Autopilot arm & disarm (idle fast-path)
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/chat/autopilot/arm",
        &[AUTH1, JSON_CT],
        br#"{"convId":"conv_w5"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "autopilot arm: {}", r.text());
    let r = send_body(
        server.addr,
        "POST",
        "/api/v4/chat/autopilot/disarm",
        &[AUTH1, JSON_CT],
        br#"{"convId":"conv_w5"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "autopilot disarm: {}", r.text());

    // 8. Flow trace (idle/persisted) + owner2 isolation
    let r = send(
        server.addr,
        "GET",
        "/api/v4/chat/flow-trace/task_flow_1",
        &[AUTH1],
    )
    .await;
    assert_eq!(r.status, 200, "flow-trace: {}", r.text());
    assert_eq!(r.json()["data"]["flowLabel"], "deep_dive");
    let r2 = send(
        server.addr,
        "GET",
        "/api/v4/chat/flow-trace/task_flow_1",
        &[AUTH2],
    )
    .await;
    assert_eq!(r2.status, 404);

    // Text references and refs-segment snapshots both reach the native front host.
    let ft1 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_w5/export?format=text",
        &[AUTH1],
    )
    .await;
    assert_eq!(ft1.status, 200);
    assert!(ft1.json()["data"]["text"].is_string());
    let ft2 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_w5/sync?segmentPayload=refs",
        &[AUTH1],
    )
    .await;
    assert_eq!(ft2.status, 200);
    assert_eq!(ft2.headers.get("x-proxied-by"), None);
}

#[tokio::test]
async fn wave5_paper_documents_retained_builds_podcast_status_and_report_export() {
    let store = Wave5MockStore::new();
    let (server, data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // Create a local TeX workspace for discover/select/open/source tests.
    let tex_dir = data_dir.parent().unwrap().join("tex_proj");
    std::fs::create_dir_all(&tex_dir).unwrap();
    std::fs::write(
        tex_dir.join("main.tex"),
        "\\documentclass{article}\n\\begin{document}\nHello Wave 5!\n\\end{document}\n",
    )
    .unwrap();
    let tex_root = tex_dir.to_string_lossy().into_owned();

    store.seed_conversation(
        1,
        "conv_paper",
        json!({
            "id": "conv_paper",
            "title": "Paper Chat",
            "settings": {
                "projectPath": tex_root,
                "mcpEnabled": false,
                "paperOverleafSources": [],
            },
            "settingsVersion": 1,
        }),
    );

    // Seed a paper report for markdown export
    let phash = "abcdef0123456789abcdef0123456789";
    store.paper_reports.lock().unwrap().insert(
        (1, phash.to_owned(), "en".to_owned()),
        json!({"report": "## Summary\nGreat paper!"}),
    );
    store.paper_identities.lock().unwrap().insert(
        (1, phash.to_owned()),
        json!({"title": "Wave 5 Native Paper", "arxiv_id": ""}),
    );

    // Seed a retained paper build artifact (PDF = b"%PDF-1.4\nhello world")
    let pdf_bytes = b"%PDF-1.4\nhello world";
    let pdf_sha = sha256_hex(pdf_bytes);
    let doc_hex = "a".repeat(64);
    let build_hex = "b".repeat(32);
    let viewer_hex = "c".repeat(32);
    store.paper_artifacts.lock().unwrap().insert(
        (1, doc_hex.clone(), build_hex.clone()),
        (
            json!({
                "schema_version": 1,
                "build_id": build_hex,
                "document_id": doc_hex,
                "owner_user_id": 1,
                "target": "host",
                "source_digest": "d".repeat(64),
                "version_verified": true,
                "main_file": "main.tex",
                "engine": "pdflatex",
                "toolchain": "texlive",
                "status": "success",
                "started_at": 1000,
                "completed_at": 2000,
                "artifacts": [{
                    "name": "document.pdf",
                    "sha256": pdf_sha,
                    "size_bytes": pdf_bytes.len(),
                }],
                "diagnostics": [],
            }),
            vec!["JVBERi0xLjQKaGVsbG8gd29ybGQ=".to_owned()],
        ),
    );

    // 1. Podcast status (no-TTS fast-path + ETag 304)
    let ps = send(server.addr, "GET", "/api/v4/paper/podcast/status", &[AUTH1]).await;
    assert_eq!(ps.status, 200);
    assert_eq!(ps.json()["data"]["tts_available"], false);
    assert_eq!(ps.json()["data"]["modes"]["short"]["target"], 300);
    let ps_etag = ps.headers.get("etag").cloned().unwrap();
    let ps_304 = send(
        server.addr,
        "GET",
        "/api/v4/paper/podcast/status",
        &[AUTH1, ("If-None-Match", &ps_etag)],
    )
    .await;
    assert_eq!(ps_304.status, 304);

    // 2. Report export format=md (raw markdown with prepended H1 title!)
    let exp = send(
        server.addr,
        "GET",
        &format!("/api/v4/paper/report/export?paper_hash={phash}&lang=en&format=md"),
        &[AUTH1],
    )
    .await;
    assert_eq!(exp.status, 200, "report export: {}", exp.text());
    assert_eq!(
        exp.headers.get("content-type").unwrap(),
        "text/markdown; charset=utf-8"
    );
    assert!(exp.text().starts_with("# Wave 5 Native Paper\n\n"));

    // 3. Scope enforcement on paper builds/documents (LIMITED lacks `tasks` scope!)
    let denied = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/discover",
        &[LIMITED, JSON_CT],
        br#"{"conv_id":"conv_paper"}"#,
    )
    .await;
    assert_eq!(denied.status, 403);

    // 4. Discover -> Select -> Open -> Source -> Reading -> Overleaf Remove -> Research Open
    let disc = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/discover",
        &[AUTH1, JSON_CT],
        br#"{"conv_id":"conv_paper"}"#,
    )
    .await;
    assert_eq!(disc.status, 200, "discover: {}", disc.text());
    assert_eq!(
        disc.json()["data"]["documents"].as_array().unwrap().len(),
        1
    );
    assert_eq!(disc.json()["data"]["selected"]["main_file"], "main.tex");

    let sel = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/select",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({
            "conv_id": "conv_paper",
            "path": "main.tex",
            "project_root": tex_root,
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(sel.status, 200, "select: {}", sel.text());
    let doc_id = sel.json()["data"]["selected"]["document_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let open = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/open",
        &[AUTH1, JSON_CT],
        br#"{"conv_id":"conv_paper"}"#,
    )
    .await;
    assert_eq!(open.status, 200, "open: {}", open.text());
    assert_eq!(open.json()["data"]["document"]["can_compile"], true);

    let src = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/source",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({"document_id": doc_id, "path": "main.tex"}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(src.status, 200, "source: {}", src.text());
    assert!(src.json()["data"]["content"]
        .as_str()
        .unwrap()
        .contains("Hello Wave 5!"));

    let reading = send_body(
        server.addr,
        "POST",
        &format!("/api/v4/paper/documents/{doc_id}/reading"),
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({
            "expected_revision": 0,
            "writer_id": viewer_hex,
            "sequence": 1,
            "state": {
                "build_id": build_hex,
                "page": 1,
                "fraction": 0.25,
                "horizontal": 0.0,
                "scale": 1.0,
                "fit": true,
                "reading_mode": false,
            },
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(reading.status, 200, "reading: {}", reading.text());
    assert_eq!(reading.json()["data"]["revision"], 1);

    let rm_ol = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/overleaf/remove",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({
            "conv_id": "conv_paper",
            "project_id": "0".repeat(24),
            "mcp_server": "overleaf",
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(rm_ol.status, 200);
    assert_eq!(rm_ol.json()["data"]["removed"], true);

    let res_open = send_body(
        server.addr,
        "POST",
        "/api/v4/paper/documents/research/open",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({
            "direction": "missing direction",
            "lang": "en",
            "document_id": "e".repeat(64),
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(res_open.status, 404);
    assert_eq!(res_open.json()["code"], "document_not_found");

    // 5. Build viewers retain + renew + release
    let vw = send_body(
        server.addr,
        "POST",
        &format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/viewers"),
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({"viewer_id": viewer_hex, "operation": "retain"}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(vw.status, 200, "viewer retain: {}", vw.text());
    assert_eq!(vw.json()["data"]["retained"], true);
    assert_eq!(vw.json()["data"]["expires_in_seconds"], 240);

    // 6. Retained artifact GET 200, Range 206, suffix Range 206, 416, ETag 304, HEAD, 404 bad name
    let art_path = format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/artifacts/document.pdf");
    let a200 = send(server.addr, "GET", &art_path, &[AUTH1]).await;
    assert_eq!(a200.status, 200);
    assert_eq!(a200.headers.get("content-type").unwrap(), "application/pdf");
    assert_eq!(a200.headers.get("x-artifact-sha256").unwrap(), &pdf_sha);
    assert_eq!(a200.body.as_slice(), pdf_bytes);

    let a206 = send(
        server.addr,
        "GET",
        &art_path,
        &[AUTH1, ("Range", "bytes=0-0")],
    )
    .await;
    assert_eq!(a206.status, 206);
    assert_eq!(a206.body.as_slice(), b"%");

    let a206_suf = send(
        server.addr,
        "GET",
        &art_path,
        &[AUTH1, ("Range", "bytes=-5")],
    )
    .await;
    assert_eq!(a206_suf.status, 206);
    assert_eq!(a206_suf.body.as_slice(), b"world");

    let a416 = send(
        server.addr,
        "GET",
        &art_path,
        &[AUTH1, ("Range", "bytes=999-")],
    )
    .await;
    assert_eq!(a416.status, 416);

    let a304 = send(
        server.addr,
        "GET",
        &art_path,
        &[AUTH1, ("If-None-Match", &format!("\"{pdf_sha}\""))],
    )
    .await;
    assert_eq!(a304.status, 304);

    let ahead = send(server.addr, "HEAD", &art_path, &[AUTH1]).await;
    assert_eq!(ahead.status, 200);
    assert!(ahead.body.is_empty());

    let a404 = send(
        server.addr,
        "GET",
        &format!("/api/v4/paper/builds/{doc_hex}/{build_hex}/artifacts/evil.exe"),
        &[AUTH1],
    )
    .await;
    assert_eq!(a404.status, 404);

    // Owner 2 cannot read Owner 1's retained artifact!
    let a_foreign = send(server.addr, "GET", &art_path, &[AUTH2]).await;
    assert_eq!(a_foreign.status, 404);

    // HTML report export is native.
    let html_ft = send(
        server.addr,
        "GET",
        &format!("/api/v4/paper/report/export?paper_hash={phash}&lang=en&format=html"),
        &[AUTH1],
    )
    .await;
    assert_eq!(html_ft.status, 200);
    assert!(html_ft.text().contains("<!doctype html>"));
    assert_eq!(html_ft.headers.get("x-proxied-by"), None);
}

#[tokio::test]
async fn wave5_projects_browse_mkdir_and_coordination_full_surface() {
    let store = Wave5MockStore::new();
    let (server, data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let proj_dir = data_dir.parent().unwrap().join("my_proj");
    std::fs::create_dir_all(proj_dir.join("src")).unwrap();
    std::fs::write(proj_dir.join("README.md"), "hi").unwrap();
    let proj_path = proj_dir.to_string_lossy().into_owned();
    let enc_path = proj_path.replace('/', "%2F");

    // Seed owned folder on disk (`data/config/folders.json`) for coordination/create
    let config_dir = data_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("folders.json"),
        serde_json::to_vec(&json!([
            {
                "id": "fld_proj1",
                "ownerUserId": 1,
                "name": "My Proj",
                "projectPath": proj_path,
                "projectPaths": [proj_path],
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    // 1. POST /api/v4/project/browse & /mkdir
    let br = send_body(
        server.addr,
        "POST",
        "/api/v4/project/browse",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({"path": proj_path, "showHidden": false}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(br.status, 200, "browse: {}", br.text());
    assert_eq!(br.json()["data"]["dirs"][0]["name"], "src");
    assert_eq!(br.json()["data"]["filesCount"], 1);

    let mk = send_body(
        server.addr,
        "POST",
        "/api/v4/project/mkdir",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({"parent": proj_path, "name": "new_sub"}))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(mk.status, 200, "mkdir: {}", mk.text());
    assert!(proj_dir.join("new_sub").is_dir());

    // System path refusal
    let mk_bad = send_body(
        server.addr,
        "POST",
        "/api/v4/project/mkdir",
        &[AUTH1, JSON_CT],
        br#"{"parent":"/etc","name":"tofu_forbidden_test"}"#,
    )
    .await;
    assert_eq!(mk_bad.status, 400);

    // 2. POST /api/v4/project/coordination/create (provision + foreign folder 403)
    let cc_forb = send_body(
        server.addr,
        "POST",
        "/api/v4/project/coordination/create",
        &[AUTH2, JSON_CT, ("Idempotency-Key", "cc-1")],
        serde_json::to_vec(&json!({
            "path": proj_path,
            "folderId": "fld_proj1",
            "expectedRevision": 0,
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(cc_forb.status, 403);

    let cc = send_body(
        server.addr,
        "POST",
        "/api/v4/project/coordination/create",
        &[AUTH1, JSON_CT, ("Idempotency-Key", "cc-1")],
        serde_json::to_vec(&json!({
            "path": proj_path,
            "folderId": "fld_proj1",
            "expectedRevision": 0,
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(cc.status, 200, "coord create: {}", cc.text());
    let coord_conv_id = cc.json()["data"]["conversationId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(coord_conv_id.starts_with("coordinator-"));

    // 3. GET /api/v4/project/coordination/conversations (empty matching project -> complete)
    let convs = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/conversations?path={enc_path}&cursor="),
        &[AUTH1],
    )
    .await;
    // A matching row without _coordinatorSource is not a coordinator member;
    // the native route answers it (empty array), never falling through to a
    // missing proxy. The Rust-only server returned 404 for the router path
    // and the office retried forever (2026-12-04).
    assert_eq!(convs.status, 200);
    assert!(convs.json()["data"]["conversations"].is_array());

    // Test clean empty project on conversations (zero matching rows -> 100% native!)
    let empty_proj = "/tmp/wave5_empty_coord_proj";
    let enc_empty = empty_proj.replace('/', "%2F");
    let convs_empty = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/conversations?path={enc_empty}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(convs_empty.status, 200);
    assert_eq!(convs_empty.json()["data"]["coverage"], "complete");
    assert_eq!(convs_empty.json()["data"]["conversations"], json!([]));

    // 4. GET progress & progress/history (empty/unbound fast-path)
    let prog = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress?path={enc_path}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(prog.status, 200, "progress: {}", prog.text());
    assert_eq!(prog.json()["data"]["board"], Value::Null);
    assert_eq!(prog.json()["data"]["workEvidence"]["coverage"], "unknown");

    let hist = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress/history?path={enc_path}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(hist.status, 200, "progress history: {}", hist.text());
    assert_eq!(hist.json()["data"]["coverage"], "complete");
    assert_eq!(hist.json()["data"]["tasks"], json!([]));

    // 5. POST /api/v4/project/coordination/report-links
    let rlinks = send_body(
        server.addr,
        "POST",
        "/api/v4/project/coordination/report-links",
        &[AUTH1, JSON_CT],
        serde_json::to_vec(&json!({
            "path": proj_path,
            "conversationId": coord_conv_id,
            "links": [{"turnId": "turn_not_a_report", "tasks": ["Some Task"]}],
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(rlinks.status, 200, "report-links: {}", rlinks.text());
    assert_eq!(rlinks.json()["data"]["linked"], json!([]));
    assert_eq!(
        rlinks.json()["data"]["unlinked"][0]["reason"],
        "not a report of this lead"
    );

    // 6. GET deliverables (owned conversation with no deliverables)
    let deliv = send(
        server.addr,
        "GET",
        &format!(
            "/api/v4/project/coordination/deliverables?conversationId={coord_conv_id}&path={enc_path}"
        ),
        &[AUTH1],
    )
    .await;
    assert_eq!(deliv.status, 200, "deliverables: {}", deliv.text());
    assert_eq!(deliv.json()["data"]["items"], json!([]));
    assert_eq!(deliv.json()["data"]["otherCount"], 0);

    // 7. GET assignments, scope-changes, responsibilities, responsibilities/read, shared-files, batches
    // First verify `chat` scope refusal for LIMITED!
    let no_chat = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/assignments?path={enc_empty}"),
        &[LIMITED],
    )
    .await;
    assert_eq!(no_chat.status, 403);

    let asgn = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/assignments?path={enc_empty}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(asgn.status, 200);
    assert_eq!(asgn.json()["data"]["assignments"], json!([]));

    let sc = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/scope-changes?path={enc_empty}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(sc.status, 200);
    assert_eq!(sc.json()["data"]["scopeChanges"], json!([]));

    let resp_list = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/responsibilities?path={enc_empty}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(resp_list.status, 200);
    assert_eq!(resp_list.json()["data"]["responsibilities"], json!([]));

    let resp_read = send(
        server.addr,
        "GET",
        &format!(
            "/api/v4/project/coordination/responsibilities/read?path={enc_empty}&responsibilityId=r_missing"
        ),
        &[AUTH1],
    )
    .await;
    assert_eq!(resp_read.status, 400);

    let sf = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/shared-files?path={enc_empty}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(sf.status, 200);
    assert_eq!(sf.json()["data"]["entries"], json!([]));
    assert_eq!(sf.json()["data"]["revision"], 0);

    let batches = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/batches?path={enc_empty}&commandId=cmd_123"),
        &[AUTH1],
    )
    .await;
    assert_eq!(batches.status, 200);
    assert_eq!(batches.json()["data"]["batch"], Value::Null);

    // Zero additional upstream hits across ALL coordination reads & writes!
}

#[tokio::test]
async fn wave5_model_routing_put_commits_natively_with_revision_cas() {
    let store = Wave5MockStore::new();
    let document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 3,
        "creators": [],
        "models": [],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": [],
    });
    store.model_routing.lock().unwrap().insert(
        1,
        json!({
            "revision": 3,
            "updated_at": 1_700_000_000.0,
            "document": document,
        }),
    );
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    let stale = serde_json::to_vec(&json!({
        "model_routing": document,
        "expected_revision": 2,
    }))
    .unwrap();
    let rejected = send_body(
        server.addr,
        "PUT",
        "/api/v4/model-routing",
        &[ADMIN, JSON_CT],
        &stale,
    )
    .await;
    assert_eq!(rejected.status, 409, "{}", rejected.text());

    let current = serde_json::to_vec(&json!({
        "model_routing": document,
        "expected_revision": 3,
    }))
    .unwrap();
    let committed = send_body(
        server.addr,
        "PUT",
        "/api/v4/model-routing",
        &[ADMIN, JSON_CT],
        &current,
    )
    .await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    assert_eq!(committed.json()["data"]["revision"], 4);
    assert_eq!(
        committed.json()["data"]["model_routing"]["contract_version"],
        "tofu.model-routing/v2"
    );
}

#[tokio::test]
async fn project_assignment_history_keeps_legacy_cursors_and_exact_views() {
    use tofu_project::dispatch_repo_core::repo_command_identity;

    let store = Wave5MockStore::new();
    let project = "/legacy-dispatch";
    let namespace = "project.dispatch.v1";
    let key = format!("1:{}", sha256_hex(project.as_bytes()));
    let id = repo_command_identity(namespace, &key, "saved-grant").unwrap();
    let rows: Vec<_> = (1..=33)
        .map(|seq| {
            let assignment = if seq == 1 {
                id.clone()
            } else {
                format!("assignment-{seq}")
            };
            json!({
                "id":assignment,"execution":null,"review":null,
                "grant":{"owner":1,"tenant":null,"revision":1,"revoked":false},
                "request":{"projectPath":project,"recipientId":"recipient","coordinatorId":"lead",
                    "brief":"Review the proposal","budget":{"maxTokens":32}}
            })
        })
        .collect();
    store.seed_record(
        namespace,
        &key,
        json!({
            "format":"tofu.project-dispatch-cutover/v2","original":{"assignments":rows},
        }),
        5,
    );
    let (server, _, _) = start_wave5_server(store).await;
    let root = "/api/v4/project/coordination/assignments?path=%2Flegacy-dispatch";
    let latest = send(server.addr, "GET", root, &[AUTH1]).await;
    assert_eq!(latest.status, 200, "{}", latest.text());
    let latest = latest.json();
    let visible = latest["data"]["assignments"].as_array().unwrap();
    assert_eq!(visible.len(), 32);
    assert_eq!(visible[0]["assignmentId"], "assignment-33");
    assert!(visible[0]["request"]["budget"].is_null());
    let older = latest["data"]["olderCursor"].as_str().unwrap();
    let page = send(
        server.addr,
        "GET",
        &format!("{root}&cursor={older}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(page.status, 200, "{}", page.text());
    let page = page.json();
    assert_eq!(page["data"]["assignments"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"]["assignments"][0]["assignmentId"], id);
    let newer = page["data"]["newerCursor"].as_str().unwrap();
    let page = send(
        server.addr,
        "GET",
        &format!("{root}&cursor={newer}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(
        page.json()["data"]["assignments"],
        latest["data"]["assignments"]
    );
    let lookup = send(
        server.addr,
        "GET",
        &format!("{root}&commandId=saved-grant"),
        &[AUTH1],
    )
    .await;
    assert_eq!(lookup.status, 200, "{}", lookup.text());
    assert_eq!(
        lookup.json()["data"]["assignments"][0]["request"]["budget"]["maxTokens"],
        32
    );
    let foreign = send(
        server.addr,
        "GET",
        &format!("{root}&cursor={older}"),
        &[AUTH2],
    )
    .await;
    assert_eq!(foreign.status, 400, "{}", foreign.text());
}

#[tokio::test]
async fn turn_review_follows_the_current_owned_continuation_source() {
    let store = Wave5MockStore::new();
    let conversation = "review-continuation";
    let seed_turn = |id, attempt| {
        store.seed_turn(
            1,
            conversation,
            id,
            json!({
                "turnId":id,"conversationId":conversation,"currentAttemptId":attempt,
                "actor":"assistant","laneId":"main","status":"completed","projectionRevision":1,
            }),
        );
    };
    let seed_attempt = |turn, attempt: &str, task, config| {
        store.attempts.lock().unwrap().insert(
            (1, attempt.to_owned()),
            json!({
                "attemptId":attempt,"turnId":turn,"conversationId":conversation,
                "taskId":task,"config":config,
            }),
        );
    };
    seed_turn("origin", "origin-attempt");
    seed_turn("continuation", "continuation-attempt");
    seed_attempt(
        "origin",
        "origin-attempt",
        "origin-task",
        json!({"_turnPrincipalTenantId":""}),
    );
    let bound = json!({
        "version":1,"owner":1,"tenant":"","conversation":conversation,
        "turn":"origin","attempt":"origin-attempt","task":"origin-task",
    });
    let continuation_config =
        |source: &Value| json!({"_turnPrincipalTenantId":"","_turnReviewSource":source});
    seed_attempt(
        "continuation",
        "continuation-attempt",
        "continuation-task",
        continuation_config(&bound),
    );
    let (server, _, _) = start_wave5_server(store.clone()).await;
    let prefix = format!("/api/v4/conversations/{conversation}/turns");
    let origin = format!("{prefix}/origin/review");
    let continuation = format!("{prefix}/continuation/review");
    let saved = send_body(server.addr, "POST", &origin, &[AUTH1, JSON_CT],
        br#"{"action":"requirements","requirementsRevision":0,"objective":"Shared owner requirements","criteria":[{"id":"c1","text":"Retain the title","kind":"requirement"}],"outputs":[]}"#,
    ).await;
    assert_eq!(saved.status, 200, "{}", saved.text());
    let continued = send(server.addr, "GET", &continuation, &[AUTH1]).await;
    assert_eq!(continued.status, 200, "{}", continued.text());
    assert_eq!(continued.json()["data"]["turnId"], "continuation");
    assert_eq!(
        continued.json()["data"]["criteria"],
        saved.json()["data"]["criteria"]
    );

    let mut forged = bound.clone();
    forged["owner"] = json!(2);
    seed_attempt(
        "continuation",
        "continuation-attempt",
        "continuation-task",
        continuation_config(&forged),
    );
    assert_eq!(
        send(server.addr, "GET", &continuation, &[AUTH1])
            .await
            .status,
        404
    );

    seed_attempt(
        "continuation",
        "continuation-attempt",
        "continuation-task",
        continuation_config(&bound),
    );
    seed_turn("origin", "replacement-attempt");
    assert_eq!(
        send(server.addr, "GET", &continuation, &[AUTH1])
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn project_coordination_conversations_unwraps_sidecar_metadata_envelope_and_paginates() {
    let store = Wave5MockStore::new();
    let project = "/tmp/sidecar-coord-proj";
    let enc_project = project.replace('/', "%2F");

    store.seed_conversation(
        1,
        "conv_3",
        json!({
            "id": "conv_3",
            "title": "Worker Three",
            "msg_count": 5,
            "created_at": 1_000,
            "updated_at": 3_000,
            "settings": {
                "projectPath": project,
                "_coordinatorSource": "coord-lead-1",
                "folderId": "fld_1",
            },
        }),
    );
    store.seed_conversation(
        1,
        "conv_2",
        json!({
            "id": "conv_2",
            "title": "Worker Two",
            "msg_count": 3,
            "created_at": 900,
            "updated_at": 2_000,
            "settings": {
                "projectPath": project,
                "_coordinatorSource": "coord-lead-1",
            },
        }),
    );
    store.seed_conversation(
        1,
        "conv_1",
        json!({
            "id": "conv_1",
            "title": "Worker One",
            "msg_count": 1,
            "created_at": 800,
            "updated_at": 1_000,
            "settings": {
                "projectPath": project,
                "_coordinatorSource": "coord-lead-1",
            },
        }),
    );
    // Archived and non-coordinator rows should be filtered out cleanly.
    store.seed_conversation(
        1,
        "conv_archived",
        json!({
            "id": "conv_archived",
            "title": "Archived Worker",
            "msg_count": 2,
            "created_at": 700,
            "updated_at": 2_500,
            "settings": {
                "projectPath": project,
                "_coordinatorSource": "coord-lead-1",
                "archived": true,
            },
        }),
    );
    store.active_workers.lock().unwrap().push(json!({
        "user_id": 1,
        "conversation_id": "conv_3",
    }));
    *store.catalog_page_limit.lock().unwrap() = Some(2);
    *store.wrap_catalog_page_metadata.lock().unwrap() = true;

    let (server, _data_dir, _uploads_dir) = start_wave5_server(store).await;

    let page1 = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/conversations?path={enc_project}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(page1.status, 200, "page1: {}", page1.text());
    let p1 = page1.json();
    assert_eq!(p1["data"]["coverage"], "page");
    let rows1 = p1["data"]["conversations"].as_array().unwrap();
    assert_eq!(rows1.len(), 1);
    assert_eq!(rows1[0]["conversationId"], "conv_3");
    assert_eq!(rows1[0]["title"], "Worker Three");
    assert_eq!(rows1[0]["turnCount"], 5);
    assert_eq!(rows1[0]["busy"], true);
    assert_eq!(rows1[0]["coordinatorId"], "coord-lead-1");
    assert_eq!(rows1[0]["folderId"], "fld_1");
    let cursor1 = p1["data"]["nextCursor"]
        .as_str()
        .expect("page1 must emit nextCursor when has_more is true");
    assert!(!cursor1.is_empty());

    let page2 = send(
        server.addr,
        "GET",
        &format!("/api/v4/project/coordination/conversations?path={enc_project}&cursor={cursor1}"),
        &[AUTH1],
    )
    .await;
    assert_eq!(page2.status, 200, "page2: {}", page2.text());
    let p2 = page2.json();
    assert_eq!(p2["data"]["coverage"], "complete");
    assert!(p2["data"]["nextCursor"].is_null());
    let rows2 = p2["data"]["conversations"].as_array().unwrap();
    assert_eq!(rows2.len(), 2);
    assert_eq!(rows2[0]["conversationId"], "conv_2");
    assert_eq!(rows2[0]["title"], "Worker Two");
    assert_eq!(rows2[0]["turnCount"], 3);
    assert_eq!(rows2[1]["conversationId"], "conv_1");
    assert_eq!(rows2[1]["title"], "Worker One");
    assert_eq!(rows2[1]["turnCount"], 1);
}

#[tokio::test]
async fn wave5_stability_storage_ops_quiescence_egress_reset_offer_and_stale_rounds() {
    let store = Wave5MockStore::new();
    let (server, _data_dir, _uploads_dir) = start_wave5_server(Arc::clone(&store)).await;

    // 1. GET /api/v4/database/status queries real `system.health` and reflects `ready`.
    let db_ok = send(server.addr, "GET", "/api/v4/database/status", &[ADMIN]).await;
    assert_eq!(db_ok.status, 200, "{}", db_ok.text());
    assert_eq!(db_ok.json()["data"]["engine"]["ready"], true);
    *store.system_health_ready.lock().unwrap() = Some(false);
    let db_degraded = send(server.addr, "GET", "/api/v4/database/status", &[ADMIN]).await;
    assert_eq!(db_degraded.status, 200, "{}", db_degraded.text());
    assert_eq!(db_degraded.json()["data"]["engine"]["ready"], false);
    *store.system_health_ready.lock().unwrap() = Some(true);

    // 2. GET /health/quiescence reports what this process could measure. This
    //    composition attaches no engine live-attempt source, so the honest
    //    answer is `unknown` with null booleans: the constant `quiet` this route
    //    used to print was a claim the front door cannot make (the manager's
    //    restart gate and the Android kernel lifecycle both read it as one).
    let quiescence = send(server.addr, "GET", "/health/quiescence", &[]).await;
    assert_eq!(quiescence.status, 200, "{}", quiescence.text());
    let quiescence = quiescence.json();
    assert_eq!(quiescence["state"], "unknown");
    assert_eq!(quiescence["source"], "none");
    assert_eq!(quiescence["quiet"], Value::Null);
    assert_eq!(quiescence["quiescent"], Value::Null);
    assert_eq!(quiescence["in_flight"], Value::Null);
    assert!(
        quiescence["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("no engine live-attempt source"),
        "{quiescence}"
    );

    // 3. OAuth store-token / status / reset-offer consume / logout use `model_routing.secret.*`.
    let stored = send_body(
        server.addr,
        "POST",
        "/api/oauth/store-token",
        &[ADMIN, JSON_CT],
        br#"{"provider":"claude","access_token":"sk-ant-oauth-fixture-123456"}"#,
    )
    .await;
    assert_eq!(stored.status, 200, "{}", stored.text());
    assert_eq!(stored.json()["stored"], true);
    assert!(store.model_routing_secrets.lock().unwrap().contains_key(&(
        1,
        String::new(),
        "oauth_token:claude".to_owned()
    )));

    let status = send(
        server.addr,
        "GET",
        "/api/v4/oauth/status?provider=claude",
        &[ADMIN],
    )
    .await;
    assert_eq!(status.status, 200, "{}", status.text());
    assert_eq!(status.json()["data"]["authenticated"], true);

    let consumed = send_body(
        server.addr,
        "POST",
        "/api/v4/oauth/reset-offer/consume",
        &[ADMIN, JSON_CT],
        br#"{}"#,
    )
    .await;
    assert_eq!(consumed.status, 200, "{}", consumed.text());
    assert_eq!(consumed.json()["ok"], true);
    assert_eq!(consumed.json()["consumed"], true);

    let logout = send_body(
        server.addr,
        "POST",
        "/api/oauth/logout",
        &[ADMIN, JSON_CT],
        br#"{"provider":"claude"}"#,
    )
    .await;
    assert_eq!(logout.status, 200, "{}", logout.text());
    assert_eq!(logout.json()["logged_out"], true);
    assert!(!store.model_routing_secrets.lock().unwrap().contains_key(&(
        1,
        String::new(),
        "oauth_token:claude".to_owned()
    )));

    let after_logout = send(
        server.addr,
        "GET",
        "/api/v4/oauth/status?provider=claude",
        &[ADMIN],
    )
    .await;
    assert_eq!(after_logout.status, 200, "{}", after_logout.text());
    assert_eq!(after_logout.json()["data"]["authenticated"], false);

    // 4. POST /api/v4/oauth/egress-agent validates against registered online egress nodes (admin-only).
    assert_eq!(
        send_body(
            server.addr,
            "POST",
            "/api/v4/oauth/egress-agent",
            &[AUTH1, JSON_CT],
            br#"{"agent_id":"node-missing"}"#,
        )
        .await
        .status,
        403
    );
    let bad_egress = send_body(
        server.addr,
        "POST",
        "/api/v4/oauth/egress-agent",
        &[ADMIN, JSON_CT],
        br#"{"agent_id":"node-missing"}"#,
    )
    .await;
    assert_eq!(bad_egress.status, 400, "{}", bad_egress.text());

    store.seed_record(
        "desktop.node.v1",
        "1:node-egress",
        json!({
            "owner": 1,
            "nodeId": "node-egress",
            "status": "paired",
            "online": true,
            "capabilities": { "egress": true },
        }),
        1,
    );
    let ok_egress = send_body(
        server.addr,
        "POST",
        "/api/v4/oauth/egress-agent",
        &[ADMIN, JSON_CT],
        br#"{"agent_id":"node-egress"}"#,
    )
    .await;
    assert_eq!(ok_egress.status, 200, "{}", ok_egress.text());
    assert_eq!(ok_egress.json()["data"]["pinned"], "node-egress");

    let clear_egress = send_body(
        server.addr,
        "POST",
        "/api/v4/oauth/egress-agent",
        &[ADMIN, JSON_CT],
        br#"{"agent_id":""}"#,
    )
    .await;
    assert_eq!(clear_egress.status, 200, "{}", clear_egress.text());
    assert_eq!(clear_egress.json()["data"]["pinned"], "");

    // 5. GET /turns/rounds returns 409 round_directory_stale when head stays stale.
    *store.round_directory_stale_seq.lock().unwrap() = Some(6);
    let stale_rounds = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv_stale/turns/rounds?laneId=main&syncSeq=5",
        &[AUTH1],
    )
    .await;
    assert_eq!(stale_rounds.status, 409, "{}", stale_rounds.text());
    assert_eq!(stale_rounds.json()["ok"], false);
    assert_eq!(stale_rounds.json()["error"], "round_directory_stale");
    assert_eq!(stale_rounds.json()["currentSyncSeq"], 6);
}

#[tokio::test]
async fn wave5_update_shutdown_forwards_to_attached_supervisor_stop() {
    let sup_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sup_port = sup_listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_task = Arc::clone(&captured);
    let sup_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = sup_listener.accept().await {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            let mut expected_total: Option<usize> = None;
            loop {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let header_end = pos + 4;
                                let headers_str = String::from_utf8_lossy(&raw[..header_end]);
                                let content_len = headers_str
                                    .lines()
                                    .find_map(|line| {
                                        let (k, v) = line.split_once(':')?;
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            v.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                expected_total = Some(header_end + content_len);
                            }
                        }
                        if expected_total.is_some_and(|total| raw.len() >= total) {
                            break;
                        }
                    }
                }
            }
            *captured_task.lock().unwrap() = String::from_utf8_lossy(&raw).into_owned();
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let base_dir = std::env::temp_dir().join(format!("tofu-wave5-shutdown-{}", std::process::id()));
    let data_dir = base_dir.join("data");
    std::fs::create_dir_all(data_dir.join("config")).unwrap();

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
    let routes = NativeRoutes::with_store(Wave5MockStore::new())
        .with_auth_mode_provider(mode_provider)
        .with_data_dir(&data_dir)
        .with_project_root(&base_dir)
        .with_restart_supervisor(sup_port);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: addr,
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
    })
    .unwrap()
    .with_auth(auth_gate)
    .with_native_routes(routes);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = serve(listener, host, rx).await;
    });

    let ui_headers = [
        ("Cookie", "tofu_session=tofu_admin_root"),
        ("Content-Type", "application/json"),
        ("Sec-Fetch-Site", "same-origin"),
    ];
    let pending = send_body(addr, "POST", "/api/v4/update/shutdown", &ui_headers, b"{}").await;
    assert_eq!(pending.status, 202, "{}", pending.text());
    let approval_id = pending.json()["data"]["pendingApproval"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let decided = send_body(
        addr,
        "POST",
        &format!("/api/v4/update/lifecycle-approvals/{approval_id}/decide"),
        &ui_headers,
        br#"{"approved":true}"#,
    )
    .await;
    assert_eq!(decided.status, 200, "{}", decided.text());
    assert_eq!(decided.json()["data"]["record"]["status"], "approved");

    let payload = json!({"approvalId": approval_id}).to_string();
    let executed = send_body(
        addr,
        "POST",
        "/api/v4/update/shutdown",
        &ui_headers,
        payload.as_bytes(),
    )
    .await;
    assert_eq!(executed.status, 202, "{}", executed.text());
    assert_eq!(executed.json()["data"]["shutdownAccepted"], true);
    assert_eq!(executed.json()["data"]["ok"], true);

    let _ = sup_task.await;
    let raw_sup_req = captured.lock().unwrap().clone();
    assert!(
        raw_sup_req.starts_with("POST /stop "),
        "unexpected supervisor request: {raw_sup_req}"
    );
    assert!(
        raw_sup_req.contains("application-shutdown"),
        "missing shutdown source in supervisor request: {raw_sup_req}"
    );

    let _ = tx.send(());
    srv.abort();
    let _ = std::fs::remove_dir_all(&base_dir);
}

#[tokio::test]
async fn oauth_codex_browser_pkce_flow_and_browser_store_token_provision_model_routing() {
    use tofu_front_host::routes::execution::{
        CodexRefreshFuture, OAuthTokenExchangeRequest, TaskExecutionFailure, TaskExecutionPort,
    };

    // Valid unsigned JWT payload carrying `chatgpt_account_id: "acct-pkce"` and `email`.
    const FIXTURE_TOKEN: &str = "e30.eyJlbWFpbCI6InBrY2VAZXhhbXBsZS5pbnZhbGlkIiwiaHR0cHM6Ly9hcGkub3BlbmFpLmNvbS9hdXRoIjp7ImNoYXRncHRfYWNjb3VudF9pZCI6ImFjY3QtcGtjZSIsImNoYXRncHRfcGxhbl90eXBlIjoicHJvIn19.sig";

    struct ExchangeExec;
    impl TaskExecutionPort for ExchangeExec {
        fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }
        fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }
        fn oauth_token_exchange(
            &self,
            owner: i64,
            request: OAuthTokenExchangeRequest,
        ) -> CodexRefreshFuture<'_> {
            Box::pin(async move {
                assert_eq!(owner, 1);
                match request {
                    OAuthTokenExchangeRequest::CodexForm { form } => {
                        let fields = url::form_urlencoded::parse(&form).collect::<HashMap<_, _>>();
                        assert_eq!(fields["grant_type"], "authorization_code");
                        assert_eq!(fields["code"], "code-from-openai");
                        assert!(!fields["code_verifier"].is_empty());
                        Ok((
                            http::StatusCode::OK,
                            json!({
                                "access_token": FIXTURE_TOKEN,
                                "id_token": FIXTURE_TOKEN,
                                "refresh_token": "rt-fixture",
                                "expires_in": 3600,
                            }),
                        ))
                    }
                    OAuthTokenExchangeRequest::ClaudeJson { .. } => {
                        unreachable!()
                    }
                }
            })
        }
    }

    let store = Wave5MockStore::new();
    let (server, data_dir, _) = start_wave5_server_with_execution(
        Arc::clone(&store),
        AuthMode::Open,
        Some(Arc::new(ExchangeExec)),
    )
    .await;
    let headers = [
        ("Content-Type", "application/json"),
        ("Sec-Fetch-Site", "same-origin"),
    ];

    // 1. Start Codex browser OAuth login with real PKCE + exchange metadata.
    let started = send_body(
        server.addr,
        "POST",
        "/api/oauth/login",
        &headers,
        br#"{"provider":"codex","redirect_mode":"manual"}"#,
    )
    .await;
    assert_eq!(started.status, 200, "{}", started.text());
    let started_json = started.json();
    assert_eq!(started_json["status"], "started");
    assert!(started_json["auth_url"]
        .as_str()
        .unwrap()
        .contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
    assert_eq!(started_json["exchange"]["style"], "form");
    let state = started_json["state"].as_str().unwrap().to_owned();

    // 2. Complete callback by pasting full localhost callback URL.
    let cb_body = json!({
        "provider": "codex",
        "code": format!("http://localhost:1455/auth/callback?code=code-from-openai&state={state}"),
        "manual": true,
    })
    .to_string();
    let cb = send_body(
        server.addr,
        "POST",
        "/api/oauth/callback",
        &headers,
        cb_body.as_bytes(),
    )
    .await;
    assert_eq!(cb.status, 200, "{}", cb.text());
    assert_eq!(cb.json()["status"], "success");
    assert_eq!(cb.json()["authenticated"], true);
    assert_eq!(cb.json()["provider_ready"], true);
    assert!(cb.json()["model_count"].as_u64().unwrap() > 0);
    assert!(data_dir.join("config/oauth/codex.json").is_file());

    // 3. Status reflects authenticated + provider_ready + shared_login_reuse_supported.
    let status = send_body(
        server.addr,
        "GET",
        "/api/v4/oauth/status?provider=codex",
        &[("Sec-Fetch-Site", "same-origin")],
        &[],
    )
    .await;
    assert_eq!(status.status, 200, "{}", status.text());
    let st = &status.json()["data"];
    assert_eq!(st["authenticated"], true);
    assert_eq!(st["provider_ready"], true);
    assert_eq!(st["shared_login_reuse_supported"], true);
    assert!(st["model_count"].as_u64().unwrap() > 0);

    // 4. Browser-exchange object payload to /api/oauth/store-token also succeeds cleanly.
    let store_body = json!({
        "provider": "codex",
        "token": {
            "access_token": FIXTURE_TOKEN,
            "id_token": FIXTURE_TOKEN,
            "refresh_token": "rt-browser",
            "expires_in": 3600,
        }
    })
    .to_string();
    let stored = send_body(
        server.addr,
        "POST",
        "/api/oauth/store-token",
        &headers,
        store_body.as_bytes(),
    )
    .await;
    assert_eq!(stored.status, 200, "{}", stored.text());
    assert_eq!(stored.json()["stored"], true);
    assert_eq!(stored.json()["provider_ready"], true);

    // 5. Verify committed model_routing satisfies tofu-db subscription_accounts
    //    invariants (`method == "browser"`, `secret_reference` starts with `oauth_`,
    //    and `responses_profile == "codex"` on the Codex connection).
    let committed_row = store
        .model_routing
        .lock()
        .unwrap()
        .get(&1)
        .cloned()
        .expect("model_routing document must have been committed");
    let committed_doc = &committed_row["document"];
    let codex_conn = committed_doc["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["base_url"] == "https://chatgpt.com/backend-api/codex")
        .expect("oauth_codex connection");
    assert_eq!(codex_conn["responses_profile"], "codex");
    let accounts = committed_doc["subscription_accounts"]
        .as_array()
        .expect("subscription_accounts array");
    let codex_acct = accounts
        .iter()
        .find(|a| a["provider"] == "codex")
        .expect("codex subscription account row");
    assert_eq!(codex_acct["method"], "browser");
    let acct_secret_ref = codex_acct["secret_reference"]
        .as_str()
        .expect("secret_reference");
    assert!(
        acct_secret_ref.starts_with("oauth_"),
        "tofu-db requires browser OAuth account secret_reference to start with oauth_, got: {acct_secret_ref}"
    );
    assert!(
        store.model_routing_secrets.lock().unwrap().contains_key(&(
            1,
            String::new(),
            acct_secret_ref.to_owned()
        )),
        "sealed secret {acct_secret_ref} must exist before model_routing.commit"
    );
}

#[tokio::test]
async fn oauth_plan_key_account_commands_preserve_sibling_providers_and_expose_new_plans() {
    let store = Wave5MockStore::new();
    let codex_account_id = "oa_11111111111111111111111111111111";
    let seed = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [],
        "models": [],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": [],
        "subscription_accounts": [{
            "provider": "codex",
            "account_id": codex_account_id,
            "subject_fingerprint": "a".repeat(64),
            "secret_reference": "oauth_11111111111111111111111111111111",
            "alias": "Existing Codex",
            "is_default": true,
            "expires_at": 4_102_444_800u64,
            "method": "browser",
            "credential_id": "",
        }],
    });
    store.model_routing.lock().unwrap().insert(
        1,
        json!({"revision": 1, "updated_at": 1_700_000_000.0, "document": seed}),
    );
    let (server, _, _) = start_wave5_server(Arc::clone(&store)).await;

    // 1. Directory exposes both new plans (glm_coding_plan & baidu_token_plan) and status exposes egress.state.
    let dir = send(server.addr, "GET", "/api/v4/oauth/subscriptions", &[ADMIN]).await;
    assert_eq!(dir.status, 200, "{}", dir.text());
    let dir_json = dir.json();
    let providers: Vec<&str> = dir_json["data"]["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["provider"].as_str())
        .collect();
    assert!(providers.contains(&"glm_coding_plan"), "{providers:?}");
    assert!(providers.contains(&"baidu_token_plan"), "{providers:?}");

    let status = send(
        server.addr,
        "GET",
        "/api/v4/oauth/status?provider=codex",
        &[ADMIN],
    )
    .await;
    assert_eq!(status.status, 200, "{}", status.text());
    assert_eq!(status.json()["data"]["egress"]["state"], "direct");

    // 2. Add, rename, rekey, and remove a glm_coding_plan account without touching the sibling codex row.
    let cmd_path = "/api/v4/oauth/accounts/commands";
    let added = send_body(
        server.addr,
        "POST",
        cmd_path,
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "action": "add",
            "provider": "glm_coding_plan",
            "method": "api_key",
            "api_key": "glm-key-synthetic-1",
            "alias": "GLM Main",
            "expected_revision": 1,
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(added.status, 200, "{}", added.text());
    assert_eq!(added.json()["data"]["revision"], 2);
    let glm_aid = added.json()["data"]["account_id"]
        .as_str()
        .expect("account_id")
        .to_owned();

    let renamed = send_body(
        server.addr,
        "POST",
        cmd_path,
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "action": "rename",
            "provider": "glm_coding_plan",
            "account_id": glm_aid,
            "alias": "GLM Work",
            "expected_revision": 2,
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(renamed.status, 200, "{}", renamed.text());
    assert_eq!(renamed.json()["data"]["revision"], 3);

    // Sibling codex account must remain untouched!
    let mid_doc = store.model_routing.lock().unwrap()[&1]["document"].clone();
    let mid_rows = mid_doc["subscription_accounts"].as_array().unwrap();
    assert!(
        mid_rows
            .iter()
            .any(|r| r["provider"] == "codex" && r["account_id"] == codex_account_id),
        "sibling codex account was wiped: {mid_rows:?}"
    );
    assert!(
        mid_rows
            .iter()
            .any(|r| r["provider"] == "glm_coding_plan" && r["alias"] == "GLM Work"),
        "glm_coding_plan rename did not persist: {mid_rows:?}"
    );

    let rekeyed = send_body(
        server.addr,
        "POST",
        cmd_path,
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "action": "reauth",
            "provider": "glm_coding_plan",
            "method": "api_key",
            "account_id": glm_aid,
            "api_key": "glm-key-synthetic-2",
            "expected_revision": 3,
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(rekeyed.status, 200, "{}", rekeyed.text());
    assert_eq!(rekeyed.json()["data"]["revision"], 4);

    let removed = send_body(
        server.addr,
        "POST",
        cmd_path,
        &[ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "action": "remove",
            "provider": "glm_coding_plan",
            "account_id": glm_aid,
            "expected_revision": 4,
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(removed.status, 200, "{}", removed.text());
    assert_eq!(removed.json()["data"]["revision"], 5);

    let final_doc = store.model_routing.lock().unwrap()[&1]["document"].clone();
    let final_rows = final_doc["subscription_accounts"].as_array().unwrap();
    assert_eq!(final_rows.len(), 1, "{final_rows:?}");
    assert_eq!(final_rows[0]["provider"], "codex");
}
