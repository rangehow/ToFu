//! Integration tests for the native Rust HTTP domain router (`routes/mod.rs`)
//! covering `GET`/`HEAD` `/api/v4/meta`, `/api/v4/auth/mode`,
//! `/api/v4/conversations`, `/api/v4/conversations/{id}`,
//! `/api/v4/conversations/{id}/turns/rounds`,
//! `/api/v4/conversations/{id}/turns/history`, and
//! `/api/v4/conversations/{id}/turns/{turnId}` — plus auth/scope/owner
//! isolation, RFC 7807 vs native error envelopes, conditional ETag/304, and
//! clean upstream proxy pass-through for non-native routes.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::{AuthMode, AuthModeState};
use tofu_front_host::conversation_sse::{encode_cursor, ReplayPosition};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[path = "native_routes/scheduled_agent.rs"]
mod scheduled_agent;

const EPOCH_A: &str = "0123456789abcdef";
const DIGEST_5: &str = "0000000000000005";
const DIGEST_6: &str = "0000000000000006";

#[derive(Clone, Debug)]
struct RecordedQuery {
    operation: String,
    payload: Map<String, Value>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct RecordedCommand {
    operation: String,
    payload: Map<String, Value>,
    command_id: Option<String>,
}

type ScriptedReply = Result<Value, RouteStorageError>;
type OwnerConvScripts = Mutex<HashMap<(i64, String), VecDeque<ScriptedReply>>>;
type OpScripts = Mutex<HashMap<String, VecDeque<ScriptedReply>>>;

struct MockApiStore {
    has_any_key: Mutex<bool>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    busy_rows: Mutex<Vec<Value>>,
    round_directories: OwnerConvScripts,
    turn_pages: OwnerConvScripts,
    records: Mutex<HashMap<(String, String), (Value, i64)>>,
    tenant_users: Mutex<HashMap<String, Value>>,
    credentials: Mutex<HashMap<(i64, String, String), Value>>,
    scheduled_tasks: Mutex<HashMap<(i64, String), Value>>,
    poll_logs: Mutex<HashMap<(i64, String), Vec<Value>>>,
    timers: Mutex<HashMap<(i64, String), Value>>,
    timer_poll_logs: Mutex<HashMap<(i64, String), Vec<Value>>>,
    model_routing: Mutex<HashMap<(i64, String), Value>>,
    diagnostics: Mutex<HashMap<(i64, String), Value>>,
    overrides: OpScripts,
    queries: Mutex<Vec<RecordedQuery>>,
    commands: Mutex<Vec<RecordedCommand>>,
}

impl MockApiStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            has_any_key: Mutex::new(false),
            conversations: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            busy_rows: Mutex::new(Vec::new()),
            round_directories: Mutex::new(HashMap::new()),
            turn_pages: Mutex::new(HashMap::new()),
            records: Mutex::new(HashMap::new()),
            tenant_users: Mutex::new(HashMap::new()),
            credentials: Mutex::new(HashMap::new()),
            scheduled_tasks: Mutex::new(HashMap::new()),
            poll_logs: Mutex::new(HashMap::new()),
            timers: Mutex::new(HashMap::new()),
            timer_poll_logs: Mutex::new(HashMap::new()),
            model_routing: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(HashMap::new()),
            overrides: Mutex::new(HashMap::new()),
            queries: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
        })
    }

    fn seed_conversation(&self, user_id: i64, conv_id: &str, doc: Value) {
        self.conversations
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned()), doc);
    }

    fn seed_turn(&self, user_id: i64, conv_id: &str, turn_id: &str, turn: Value) {
        self.turns
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned(), turn_id.to_owned()), turn);
    }

    fn seed_record(&self, namespace: &str, key: &str, value: Value, version: i64) {
        self.records
            .lock()
            .unwrap()
            .insert((namespace.to_owned(), key.to_owned()), (value, version));
    }

    fn seed_tenant_user(&self, user_id: &str, row: Value) {
        self.tenant_users
            .lock()
            .unwrap()
            .insert(user_id.to_owned(), row);
    }

    fn seed_scheduled_task(&self, user_id: i64, task_id: &str, row: Value) {
        self.scheduled_tasks
            .lock()
            .unwrap()
            .insert((user_id, task_id.to_owned()), row);
    }

    fn seed_poll_log(&self, user_id: i64, task_id: &str, entries: Vec<Value>) {
        self.poll_logs
            .lock()
            .unwrap()
            .insert((user_id, task_id.to_owned()), entries);
    }

    fn seed_timer(&self, user_id: i64, timer_id: &str, row: Value) {
        self.timers
            .lock()
            .unwrap()
            .insert((user_id, timer_id.to_owned()), row);
    }

    fn seed_timer_poll_log(&self, user_id: i64, timer_id: &str, entries: Vec<Value>) {
        self.timer_poll_logs
            .lock()
            .unwrap()
            .insert((user_id, timer_id.to_owned()), entries);
    }

    fn seed_model_routing(&self, owner_user_id: i64, tenant_id: &str, row: Value) {
        self.model_routing
            .lock()
            .unwrap()
            .insert((owner_user_id, tenant_id.to_owned()), row);
    }

    fn seed_diagnostic(&self, user_id: i64, conv_id: &str, row: Value) {
        self.diagnostics
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned()), row);
    }

    fn recorded_commands(&self) -> Vec<RecordedCommand> {
        self.commands.lock().unwrap().clone()
    }

    fn push_override(&self, op: &str, outcome: Result<Value, RouteStorageError>) {
        self.overrides
            .lock()
            .unwrap()
            .entry(op.to_owned())
            .or_default()
            .push_back(outcome);
    }

    fn push_round_directory(
        &self,
        user_id: i64,
        conv_id: &str,
        outcome: Result<Value, RouteStorageError>,
    ) {
        self.round_directories
            .lock()
            .unwrap()
            .entry((user_id, conv_id.to_owned()))
            .or_default()
            .push_back(outcome);
    }

    fn push_turn_page(
        &self,
        user_id: i64,
        conv_id: &str,
        outcome: Result<Value, RouteStorageError>,
    ) {
        self.turn_pages
            .lock()
            .unwrap()
            .entry((user_id, conv_id.to_owned()))
            .or_default()
            .push_back(outcome);
    }

    fn recorded_queries(&self) -> Vec<RecordedQuery> {
        self.queries.lock().unwrap().clone()
    }
}

impl ApiStoragePort for MockApiStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.queries.lock().unwrap().push(RecordedQuery {
            operation: operation.to_owned(),
            payload: payload.clone(),
        });
        if let Some(next) = self
            .overrides
            .lock()
            .unwrap()
            .get_mut(operation)
            .and_then(VecDeque::pop_front)
        {
            return next;
        }
        match operation {
            "credential.exists" => Ok(json!({ "exists": *self.has_any_key.lock().unwrap() })),
            "worker_job.active.list" => Ok(Value::Array(self.busy_rows.lock().unwrap().clone())),
            "conversation.list" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let folder_id = payload.get("folder_id").and_then(Value::as_str);
                let before_updated_at = payload.get("before_updated_at").and_then(Value::as_i64);
                let before_id = payload
                    .get("before_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut rows: Vec<Value> = self
                    .conversations
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((owner, _), _)| *owner == user_id)
                    .map(|(_, doc)| doc.clone())
                    .filter(|doc| match folder_id {
                        None => true,
                        Some(want) => {
                            doc["metadata"]["settings"]["folderId"].as_str() == Some(want)
                        }
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    let au = a["metadata"]["updated_at"].as_i64().unwrap_or(0);
                    let bu = b["metadata"]["updated_at"].as_i64().unwrap_or(0);
                    let ai = a["metadata"]["id"].as_str().unwrap_or("");
                    let bi = b["metadata"]["id"].as_str().unwrap_or("");
                    bu.cmp(&au).then_with(|| bi.cmp(ai))
                });
                let total_count = rows.len() as i64;
                if let Some(before) = before_updated_at {
                    rows.retain(|doc| {
                        let u = doc["metadata"]["updated_at"].as_i64().unwrap_or(0);
                        let id = doc["metadata"]["id"].as_str().unwrap_or("");
                        u < before || (u == before && !before_id.is_empty() && id < before_id)
                    });
                }
                let has_more = rows.len() > limit;
                rows.truncate(limit);
                let items: Vec<Value> = rows
                    .into_iter()
                    .map(|doc| json!({"metadata": doc["metadata"], "messages": []}))
                    .collect();
                Ok(json!({
                    "items": items,
                    "total_count": total_count,
                    "has_more": has_more,
                }))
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
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                let Some(doc) = self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(user_id, conv_id.to_owned()))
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
                    return Ok(json!({
                        "metadata": doc["metadata"],
                        "messages": slice,
                        "message_page": {
                            "start": start,
                            "end": end,
                            "total_count": total,
                        }
                    }));
                }
                Ok(doc)
            }
            "turn.get" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .turns
                    .lock()
                    .unwrap()
                    .get(&(user_id, conv_id.to_owned(), turn_id.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.sync.round_directory" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(next) = self
                    .round_directories
                    .lock()
                    .unwrap()
                    .get_mut(&(user_id, conv_id.to_owned()))
                    .and_then(VecDeque::pop_front)
                {
                    return next;
                }
                Ok(Value::Null)
            }
            "turn.sync.page" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(next) = self
                    .turn_pages
                    .lock()
                    .unwrap()
                    .get_mut(&(user_id, conv_id.to_owned()))
                    .and_then(VecDeque::pop_front)
                {
                    return next;
                }
                Ok(Value::Null)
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
                    .map(|(val, ver)| json!({"value": val, "version": ver}))
                    .unwrap_or(Value::Null))
            }
            "tenant.user.get" => {
                let uid = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .tenant_users
                    .lock()
                    .unwrap()
                    .get(uid)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "tenant.user.list" => {
                let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut rows: Vec<Value> = self
                    .tenant_users
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|r| {
                        status.is_empty() || r.get("status").and_then(Value::as_str) == Some(status)
                    })
                    .cloned()
                    .collect();
                rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                let page: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
                Ok(Value::Array(page))
            }
            "credential.list" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut rows: Vec<Value> = self
                    .credentials
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((o, t, _), _)| *o == owner && t == tenant)
                    .map(|(_, row)| row.clone())
                    .collect();
                rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(Value::Array(rows))
            }
            "credential.get" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cid = payload
                    .get("credential_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .credentials
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant.to_owned(), cid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "scheduler.task.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let enabled_only = payload
                    .get("enabled_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut rows: Vec<Value> = self
                    .scheduled_tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((o, _), row)| {
                        *o == owner
                            && (!enabled_only
                                || row.get("enabled").and_then(Value::as_bool).unwrap_or(false))
                    })
                    .map(|(_, r)| r.clone())
                    .collect();
                rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(Value::Array(rows))
            }
            "scheduler.task.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let task = self
                    .scheduled_tasks
                    .lock()
                    .unwrap()
                    .get(&(owner, tid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null);
                if payload.contains_key(tofu_contracts::scheduler_run_history::HISTORY_LIMIT) {
                    return Ok(json!({"task":task,"history":[]}));
                }
                Ok(task)
            }
            "scheduler.poll.log" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize;
                let mut rows = self
                    .poll_logs
                    .lock()
                    .unwrap()
                    .get(&(owner, tid.to_owned()))
                    .cloned()
                    .unwrap_or_default();
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "timer.list" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let mut rows: Vec<Value> = self
                    .timers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((o, _), _)| *o == owner)
                    .map(|(_, r)| r.clone())
                    .collect();
                rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(Value::Array(rows))
            }
            "timer.history" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let has = self.timers.lock().unwrap().keys().any(|(o, _)| *o == owner);
                Ok(Value::Bool(has))
            }
            "timer.active.count" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let count = self
                    .timers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((o, _), r)| {
                        *o == owner && r.get("status").and_then(Value::as_str) == Some("active")
                    })
                    .count() as i64;
                Ok(Value::from(count))
            }
            "timer.get" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload
                    .get("timer_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .timers
                    .lock()
                    .unwrap()
                    .get(&(owner, tid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "timer.poll.log" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload
                    .get("timer_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                let mut rows = self
                    .timer_poll_logs
                    .lock()
                    .unwrap()
                    .get(&(owner, tid.to_owned()))
                    .cloned()
                    .unwrap_or_default();
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            "model_routing.get" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .model_routing
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "conversation.diagnostic" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .diagnostics
                    .lock()
                    .unwrap()
                    .get(&(owner, conv_id.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            other => Err(RouteStorageError::new(
                "unknown_operation",
                format!("unexpected op {other}"),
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
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.commands.lock().unwrap().push(RecordedCommand {
            operation: operation.to_owned(),
            payload: payload.clone(),
            command_id: command_id.map(str::to_owned),
        });
        if let Some(next) = self
            .overrides
            .lock()
            .unwrap()
            .get_mut(operation)
            .and_then(VecDeque::pop_front)
        {
            return next;
        }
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
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut records = self.records.lock().unwrap();
                let current_ver = records
                    .get(&(ns.clone(), key.clone()))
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
                records.insert((ns, key), (value, next_ver));
                Ok(json!({"version": next_ver}))
            }
            tofu_contracts::account_patch::ADMIN_USER_PATCH => {
                use tofu_contracts::account_patch::AccountPatch;
                let patch: AccountPatch =
                    serde_json::from_value(Value::Object(payload.clone())).unwrap();
                assert!(patch.valid());
                let mut users = self.tenant_users.lock().unwrap();
                let Some(row) = users.get_mut(&patch.user_id) else {
                    return Ok(Value::Null);
                };
                assert_eq!(row["owner_user_id"], patch.target_owner_user_id);
                if let Some(role) = patch.role {
                    row["role"] = Value::String(role);
                }
                if let Some(status) = patch.status {
                    row["status"] = Value::String(status);
                }
                Ok(row.clone())
            }
            "credential.create" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let src = payload
                    .get("credential")
                    .and_then(Value::as_object)
                    .unwrap_or(payload);
                let tenant = src
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let cid = src
                    .get("credential_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let row = json!({
                    "account_user_id": src.get("account_user_id").cloned().unwrap_or(json!("")),
                    "created_at": src.get("created_at").cloned().unwrap_or(json!(0.0)),
                    "disabled": false,
                    "expires_at": src.get("expires_at").cloned().unwrap_or(Value::Null),
                    "id": cid,
                    "last_used_at": Value::Null,
                    "metadata": src.get("metadata").cloned().unwrap_or(json!({})),
                    "name": src.get("name").cloned().unwrap_or(json!("")),
                    "owner_user_id": owner,
                    "prefix": src.get("prefix").cloned().unwrap_or(json!("")),
                    "rate_limit_rpm": src.get("rate_limit_rpm").cloned().unwrap_or(json!(0)),
                    "rate_limit_tpd": src.get("rate_limit_tpd").cloned().unwrap_or(json!(0)),
                    "scopes": src.get("scopes").cloned().unwrap_or(json!([])),
                    "tenant_id": tenant,
                });
                self.credentials
                    .lock()
                    .unwrap()
                    .insert((owner, tenant, cid), row.clone());
                Ok(row)
            }
            "credential.update" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let cid = payload
                    .get("credential_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut creds = self.credentials.lock().unwrap();
                let Some(row) = creds.get_mut(&(owner, tenant, cid)) else {
                    return Ok(Value::Null);
                };
                if let Some(updates) = payload.get("updates").and_then(Value::as_object) {
                    if let Some(obj) = row.as_object_mut() {
                        for (k, v) in updates {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                }
                Ok(row.clone())
            }
            "credential.revoke" => {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let cid = payload
                    .get("credential_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let removed = self
                    .credentials
                    .lock()
                    .unwrap()
                    .remove(&(owner, tenant, cid));
                match removed {
                    Some(row) => Ok(json!({
                        "revoked": true,
                        "metadata": row.get("metadata").cloned().unwrap_or(json!({})),
                    })),
                    None => Ok(json!({"revoked": false, "metadata": {}})),
                }
            }
            "scheduler.task.update" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut tasks = self.scheduled_tasks.lock().unwrap();
                let Some(row) = tasks.get_mut(&(owner, tid)) else {
                    return Ok(json!({"changed": false}));
                };
                if let Some(obj) = row.as_object_mut() {
                    if let Some(control) =
                        tofu_contracts::scheduler_owner_control::OwnerControl::parse(payload)
                    {
                        obj.extend(control.updates(obj));
                        return Ok(json!({"changed": true}));
                    }
                    for (k, v) in payload {
                        if k != "task_id" && k != "user_id" {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                }
                Ok(json!({"changed": true}))
            }
            "timer.cancel" => Ok(json!({"changed": true})),
            "scheduler.task.delete" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let tid = payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let deleted = self
                    .scheduled_tasks
                    .lock()
                    .unwrap()
                    .remove(&(owner, tid))
                    .is_some();
                Ok(json!({"deleted": deleted}))
            }
            "artifact.create" => {
                let aid = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut row = payload.clone();
                row.insert("id".to_owned(), Value::String(aid));
                if let Some(cid) = payload.get("conv_id").cloned() {
                    row.entry("conversationId".to_owned()).or_insert(cid);
                }
                row.entry("version".to_owned()).or_insert(json!(1));
                Ok(json!({ "artifact": Value::Object(row) }))
            }
            other => Err(RouteStorageError::new(
                "unknown_operation",
                format!("unexpected command {other}"),
                false,
                None,
                None,
            )),
        }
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

fn auth_ctx(owner_user_id: i64, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner_user_id}"),
        name: format!("user-{owner_user_id}"),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_user_id),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
    .unwrap()
}

struct TestServer {
    addr: SocketAddr,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn spawn_host(
    store: Arc<MockApiStore>,
    mode: AuthMode,
    tokens: HashMap<String, AuthContext>,
) -> TestServer {
    spawn_host_with_dirs(store, mode, tokens, None, None).await
}

async fn spawn_host_with_dirs(
    store: Arc<MockApiStore>,
    mode: AuthMode,
    tokens: HashMap<String, AuthContext>,
    data_dir: Option<PathBuf>,
    project_root: Option<PathBuf>,
) -> TestServer {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
    };
    let validator = Arc::new(TokenMapValidator { tokens });
    let gate = Arc::new(AuthGate::with_policy(validator, mode, false));
    let mut routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(Arc::new(move || AuthModeState {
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
        }))
        .with_server_build("0.19.4-test");
    if let Some(dir) = data_dir {
        routes = routes.with_data_dir(dir);
    }
    if let Some(root) = project_root {
        routes = routes.with_project_root(root);
    }
    let host = FrontHost::new(config)
        .unwrap()
        .with_auth(gate)
        .with_native_routes(routes);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, shutdown_rx).await;
    });
    TestServer {
        addr,
        _shutdown: shutdown_tx,
    }
}

struct HttpReply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpReply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!(
                "invalid json ({err}): {:?}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

async fn send(addr: SocketAddr, method: &str, target: &str, headers: &[(&str, &str)]) -> HttpReply {
    send_body(addr, method, target, headers, b"").await
}

async fn send_body(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpReply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("\r\n");
    stream.write_all(raw.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    let mut bytes = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut bytes),
    )
    .await
    .expect("response timeout")
    .unwrap();
    let split = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("missing header separator");
    let head = String::from_utf8_lossy(&bytes[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut map = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    HttpReply {
        status,
        headers: map,
        body: bytes[split + 4..].to_vec(),
    }
}

#[tokio::test]
async fn meta_and_auth_mode_serve_natively_with_exact_contract_and_conditional_304() {
    let store = MockApiStore::new();
    *store.has_any_key.lock().unwrap() = true;
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, HashMap::new()).await;

    // GET /api/v4/meta is public even in private mode and matches exact field order.
    let meta = send(
        server.addr,
        "GET",
        "/api/v4/meta",
        &[("X-Request-ID", "meta-req-1")],
    )
    .await;
    assert_eq!(meta.status, 200);
    assert_eq!(
        meta.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        meta.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        meta.headers.get("x-request-id").map(String::as_str),
        Some("meta-req-1")
    );
    let meta_text = String::from_utf8(meta.body.clone()).unwrap();
    let expected_schema = tofu_storage_client::contract::contract().storage_schema_version;
    let expected_prefix = format!(
        "{{\"data\":{{\"apiMajor\":4,\"schemaVersion\":{expected_schema},\"serverBuild\":\"0.19.4-test\",\"minDesktopBuild\":\"0.16.0\",\"minAndroidBuild\":17}},\"meta\":{{\"requestId\":\"meta-req-1\",\"serverTimeMs\":"
    );
    assert!(
        meta_text.starts_with(&expected_prefix),
        "unexpected meta wire bytes: {meta_text}"
    );

    // HEAD /api/v4/meta keeps Content-Length and returns empty body.
    let head_meta = send(
        server.addr,
        "HEAD",
        "/api/v4/meta",
        &[("X-Request-ID", "meta-req-1")],
    )
    .await;
    assert_eq!(head_meta.status, 200);
    assert!(head_meta.body.is_empty());
    assert_eq!(
        head_meta.headers.get("content-length"),
        meta.headers.get("content-length")
    );

    // GET /api/v4/auth/mode is public in private mode and checks credential.exists.
    let auth_mode = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("X-Request-ID", "mode-req-1")],
    )
    .await;
    assert_eq!(auth_mode.status, 200);
    assert_eq!(
        auth_mode.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        auth_mode.headers.get("cache-control").map(String::as_str),
        Some("private, no-cache")
    );
    let etag = auth_mode.headers.get("etag").expect("weak etag").clone();
    assert!(etag.starts_with("W/\""), "{etag}");
    let auth_body = auth_mode.json();
    assert_eq!(auth_body["data"]["mode"], "private");
    assert_eq!(auth_body["data"]["env_locked"], true);
    assert_eq!(auth_body["data"]["has_any_key"], true);
    assert_eq!(auth_body["data"]["source"], "env");
    assert_eq!(auth_body["data"]["set_by"], "env");
    assert_eq!(
        auth_body["data"]["modes"],
        json!(["multi-user", "open", "private"])
    );
    assert_eq!(auth_body["meta"]["requestId"], "mode-req-1");
    // Exact float formatting: `"since":0.0`.
    assert!(
        String::from_utf8_lossy(&auth_mode.body).contains("\"since\":0.0"),
        "{}",
        String::from_utf8_lossy(&auth_mode.body)
    );

    // Conditional revalidation answers 304.
    let not_mod = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("If-None-Match", &etag), ("X-Request-ID", "mode-req-2")],
    )
    .await;
    assert_eq!(not_mod.status, 304);
    assert!(not_mod.body.is_empty());
    assert_eq!(not_mod.headers.get("etag"), Some(&etag));
    assert_eq!(
        not_mod.headers.get("cache-control").map(String::as_str),
        Some("private, no-cache")
    );

    // Storage failure on /api/v4/auth/mode returns RFC 7807 503.
    store.push_override(
        "credential.exists",
        Err(RouteStorageError::new(
            "database_unavailable",
            "down",
            true,
            Some(500),
            None,
        )),
    );
    let err_resp = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("X-Request-ID", "mode-err")],
    )
    .await;
    assert_eq!(err_resp.status, 503);
    assert_eq!(
        err_resp.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(err_resp.json()["code"], "storage_unavailable");

    // Zero hits reached upstream Python!
}

#[tokio::test]
async fn conversations_list_and_get_enforce_owner_isolation_pagination_etag_and_rfc7807() {
    let store = MockApiStore::new();
    store.seed_conversation(
        1,
        "c-old",
        json!({
            "metadata": {
                "id": "c-old",
                "title": "Old chat",
                "msg_count": 2,
                "created_at": 100,
                "updated_at": 200,
                "settings": {"folderId": "work", "model": "m1", "_mcpWireDeclarations": "secret", "_portableImport": true},
                "rev": 2
            },
            "messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "yo"}]
        }),
    );
    store.seed_conversation(
        1,
        "c-new",
        json!({
            "metadata": {
                "id": "c-new",
                "title": "New chat",
                "msg_count": 1,
                "created_at": 300,
                "updated_at": 400,
                "settings": {"folderId": "work", "pinned": true, "model": "m2"},
                "rev": 5
            },
            "messages": [{"role": "user", "content": "latest"}]
        }),
    );
    store.seed_conversation(
        2,
        "c-other-owner",
        json!({
            "metadata": {
                "id": "c-other-owner",
                "title": "Tenant 2 secret",
                "msg_count": 1,
                "created_at": 500,
                "updated_at": 600,
                "settings": {},
                "rev": 1
            },
            "messages": [{"role": "user", "content": "private"}]
        }),
    );
    *store.busy_rows.lock().unwrap() = vec![json!({
        "taskId": "task-1",
        "userId": 1,
        "taskKind": "conversation-attempt",
        "conversationId": "c-new",
        "status": "running",
        "createdAtMs": 1000
    })];

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations", "chat"]),
    );
    tokens.insert("tofu_live_usage_only".to_owned(), auth_ctx(1, &["usage"]));

    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. Unauthenticated -> 401 RFC 7807.
    let unauth = send(server.addr, "GET", "/api/v4/conversations", &[]).await;
    assert_eq!(unauth.status, 401);
    assert_eq!(
        unauth.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );

    // 2. Wrong scope -> 403 RFC 7807.
    let forbidden = send(
        server.addr,
        "GET",
        "/api/v4/conversations",
        &[("Authorization", "Bearer tofu_live_usage_only")],
    )
    .await;
    assert_eq!(forbidden.status, 403);
    assert_eq!(forbidden.json()["code"], "permission_denied");

    // 3. `full=1` -> 400 RFC 7807.
    let full_err = send(
        server.addr,
        "GET",
        "/api/v4/conversations?full=1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "bad-full"),
        ],
    )
    .await;
    assert_eq!(full_err.status, 400);
    assert_eq!(
        full_err.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(full_err.json()["code"], "bad_request");

    // 4. Paginated list for owner 1 (`limit=1`).
    let page1 = send(
        server.addr,
        "GET",
        "/api/v4/conversations?limit=1&folderId=work",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "list-1"),
        ],
    )
    .await;
    assert_eq!(page1.status, 200);
    assert_eq!(
        page1.headers.get("cache-control").map(String::as_str),
        Some("private, max-age=5")
    );
    assert_eq!(
        page1.headers.get("x-total-count").map(String::as_str),
        Some("2")
    );
    let list_etag = page1.headers.get("etag").expect("strong etag").clone();
    assert!(list_etag.starts_with('"') && !list_etag.starts_with("W/"));
    let p1 = page1.json();
    assert_eq!(p1["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(p1["data"]["items"][0]["id"], "c-new");
    assert_eq!(p1["data"]["items"][0]["busy"], true);
    // Sidebar filters out non-catalog settings like `model` and private keys.
    assert_eq!(
        p1["data"]["items"][0]["settings"],
        json!({"folderId": "work", "pinned": true})
    );
    assert_eq!(p1["data"]["page"]["hasMore"], true);
    assert_eq!(p1["data"]["page"]["totalCount"], 2);
    assert_eq!(p1["data"]["page"]["nextBefore"], 400);
    assert_eq!(p1["data"]["page"]["nextBeforeId"], "c-new");

    // Strong ETag revalidation returns 304.
    let list_304 = send(
        server.addr,
        "GET",
        "/api/v4/conversations?limit=1&folderId=work",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-None-Match", &list_etag),
        ],
    )
    .await;
    assert_eq!(list_304.status, 304);

    // Cursor page 2 returns `c-old` with private keys stripped.
    let page2 = send(
        server.addr,
        "GET",
        "/api/v4/conversations?limit=1&folderId=work&before=400&before_id=c-new",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(page2.status, 200);
    let p2 = page2.json();
    assert_eq!(p2["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(p2["data"]["items"][0]["id"], "c-old");
    assert!(p2["data"]["items"][0].get("busy").is_none());
    assert_eq!(
        p2["data"]["items"][0]["settings"],
        json!({"folderId": "work"})
    );
    assert_eq!(p2["data"]["page"]["hasMore"], false);

    // 5. GET single conversation: owner 1 sees full settings minus private keys.
    let conv_get = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-old",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "get-1"),
        ],
    )
    .await;
    assert_eq!(conv_get.status, 200);
    assert_eq!(
        conv_get.headers.get("cache-control").map(String::as_str),
        Some("private, no-cache")
    );
    let g1 = conv_get.json();
    assert_eq!(g1["data"]["id"], "c-old");
    assert_eq!(g1["data"]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        g1["data"]["settings"],
        json!({"folderId": "work", "model": "m1"})
    );

    // 6. Owner isolation: owner 1 CANNOT read owner 2's conversation -> 404 RFC 7807.
    let cross_owner = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-other-owner",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "cross-1"),
        ],
    )
    .await;
    assert_eq!(cross_owner.status, 404);
    assert_eq!(
        cross_owner.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(cross_owner.json()["code"], "not_found");
    assert_eq!(cross_owner.json()["detail"], "Conversation not found");
    assert_eq!(
        cross_owner.json()["instance"],
        "/api/v4/conversations/c-other-owner"
    );

    // Owner 2 CAN read their own conversation.
    let own2 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-other-owner",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(own2.status, 200);
    assert_eq!(own2.json()["data"]["title"], "Tenant 2 secret");

    // 7. Complete-read fallback on `database_resource_exhausted` stitches windows.
    store.push_override(
        "conversation.get",
        Err(RouteStorageError::new(
            "database_resource_exhausted",
            "frame too big",
            false,
            None,
            Some("conversation.get".to_owned()),
        )),
    );
    let stitched = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-old",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(stitched.status, 200);
    assert_eq!(
        stitched.json()["data"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // All of the above served natively with ZERO upstream hits!
}

#[tokio::test]
async fn turn_rounds_history_and_legacy_single_turn_use_the_native_projection() {
    let store = MockApiStore::new();
    store.seed_turn(
        1,
        "conv-1",
        "turn-1",
        json!({
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "laneId": "main",
            "ordinal": 0,
            "actor": "human",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {
                "content": "hello world",
                "lastRoundUsage": {
                    "inputTokens": 5,
                    "subscriptionProvider": "strip-me"
                }
            }
        }),
    );
    store.seed_turn(
        1,
        "conv-1",
        "turn-legacy",
        json!({
            "turnId": "turn-legacy",
            "conversationId": "conv-1",
            "laneId": "main",
            "ordinal": 1,
            "actor": "assistant",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {
                "content": "legacy",
                "_legacyOverlayKey": "legacy-overlay"
            }
        }),
    );
    // Round directory: first response stale at head 6, second succeeds at head 6.
    // Storage omits `ok`, which the HTTP handler synthesizes (`ok: true`) to
    // match `packages/tofu-front-rs/host/src/routes/envelopes.rs`.
    store.push_round_directory(
        1,
        "conv-1",
        Ok(json!({
            "conversationId": "conv-1",
            "laneId": "main",
            "syncSeq": 6,
            "stale": true,
            "totalRounds": 1,
            "offset": 0,
            "entries": []
        })),
    );
    store.push_round_directory(
        1,
        "conv-1",
        Ok(json!({
            "conversationId": "conv-1",
            "laneId": "main",
            "syncSeq": 6,
            "stale": false,
            "totalRounds": 1,
            "offset": 0,
            "entries": [{"turnId": "turn-1", "actor": "human", "ordinal": 0, "roundNumber": 1}]
        })),
    );
    // Both representations must agree on the authority's page and lineage.
    let page = json!({
        "conversationRevision": 3,
        "syncSequence": 6,
        "authorityEpoch": EPOCH_A,
        "headDigest": DIGEST_6,
        "anchorDigest": DIGEST_5,
        "laneId": "main",
        "beforeOrdinal": 1,
        "nextBeforeOrdinal": null,
        "hasMore": false,
        "totalTurns": 1,
        "turns": [{
            "turnId": "turn-1",
            "actor": "human",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {"content": "hello world"}
        }],
        "attempts": []
    });
    store.push_turn_page(1, "conv-1", Ok(page.clone()));
    store.push_turn_page(1, "conv-1", Ok(page));

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations", "chat"]),
    );
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. GET single turn (`turn-1`) serves natively with `Cache-Control: private, no-store`.
    let turn_ok = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/turn-1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "turn-ok"),
        ],
    )
    .await;
    assert_eq!(turn_ok.status, 200);
    assert_eq!(
        turn_ok.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
    let tb = turn_ok.json();
    assert_eq!(tb["ok"], true);
    assert_eq!(tb["contract"], "tofu.conversation-sync.turn-read/v1");
    assert_eq!(tb["turn"]["presentationId"], "turn-1");
    assert_eq!(
        tb["turn"]["projection"]["segments"][0]["blockId"],
        "text:terminal"
    );
    assert!(tb["turn"]["projection"]["lastRoundUsage"]
        .get("subscriptionProvider")
        .is_none());

    // Wrong owner gets 404 native JSON (not RFC 7807).
    let turn_404 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/turn-1",
        &[
            ("Authorization", "Bearer tofu_live_owner2"),
            ("X-Request-ID", "turn-nf"),
        ],
    )
    .await;
    assert_eq!(turn_404.status, 404);
    assert_eq!(
        turn_404.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(turn_404.json()["ok"], false);
    assert_eq!(turn_404.json()["error"], "Conversation Turn not found");

    // 2. GET turns/rounds retries stale head and answers natively.
    let rounds = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/rounds?laneId=main&syncSeq=5",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(rounds.status, 200);
    assert_eq!(
        rounds.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
    assert_eq!(rounds.json()["ok"], true);
    assert_eq!(rounds.json()["syncSeq"], 6);
    assert_eq!(rounds.json()["entries"][0]["turnId"], "turn-1");

    // 3. GET turns/history verifies lineage cursor and returns `c2` cursor natively.
    let cursor = encode_cursor(
        "conv-1",
        1,
        &ReplayPosition {
            sequence: 5,
            epoch: EPOCH_A.to_owned(),
            digest: DIGEST_5.to_owned(),
        },
    )
    .unwrap();
    let history = send(
        server.addr,
        "GET",
        &format!(
            "/api/v4/conversations/conv-1/turns/history?laneId=main&syncSeq=5&cursor={cursor}"
        ),
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(history.status, 200);
    assert_eq!(
        history.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
    let hb = history.json();
    assert_eq!(hb["contract"], "tofu.conversation-sync.turn-page/v1");
    assert_eq!(hb["syncSeq"], 6);
    assert_eq!(
        hb["turns"][0]["projection"]["segments"][0]["blockId"],
        "text:terminal"
    );
    assert!(hb["cursor"].as_str().unwrap().starts_with("c2."));
    let reference_history = send(
        server.addr,
        "GET",
        &format!(
            "/api/v4/conversations/conv-1/turns/history?laneId=main&syncSeq=5&cursor={cursor}&segmentPayload=refs&toolPayload=lazy&providerReplayPayload=none"
        ),
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(reference_history.status, 200);
    assert_eq!(
        reference_history
            .headers
            .get("cache-control")
            .map(String::as_str),
        Some("private, no-store")
    );
    assert_eq!(reference_history.json()["cursor"], hb["cursor"]);
    assert_eq!(
        reference_history.json()["turns"][0]["projection"]["content"],
        hb["turns"][0]["projection"]["content"]
    );

    // 4. GET /api/v4/conversations/conv-1/turns is 405 (only POST exists in contract).
    let method_405 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(method_405.status, 405);
    assert_eq!(method_405.json()["code"], "method_not_allowed");

    // 5. The single-Turn route normalizes retained legacy projections in Rust.
    let legacy = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/turn-legacy",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(legacy.status, 200);
    assert_eq!(legacy.headers.get("x-proxied-by"), None);
    let legacy_body = legacy.json();
    assert_eq!(
        legacy_body["contract"],
        "tofu.conversation-sync.turn-read/v1"
    );
    assert_eq!(legacy_body["turn"]["presentationId"], "turn-legacy");
    assert_eq!(legacy_body["turn"]["projection"]["content"], "legacy");
    assert_eq!(
        legacy_body["turn"]["projection"]["segments"][0]["blockId"],
        "text:terminal"
    );

    // Verify every storage query carried an explicit owner_user_id.
    let queries = store.recorded_queries();
    assert!(!queries.is_empty());
    for q in queries {
        if q.operation != "credential.exists" {
            let uid = q
                .payload
                .get("user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            assert!(uid > 0, "missing explicit user_id on {}", q.operation);
        }
    }
}

#[tokio::test]
async fn conversation_sync_snapshot_emits_private_no_store_cache_control() {
    let store = MockApiStore::new();
    store.push_override(
        "turn.sync.snapshot",
        Ok(json!({
            "conversation": {
                "id": "conv-1",
                "title": "Private transcript",
                "settings": {}
            },
            "settings": {},
            "syncSequence": 6,
            "authorityEpoch": EPOCH_A,
            "headDigest": DIGEST_6,
            "turns": [],
            "lanes": [{"laneId": "main", "label": "Main"}],
            "queuedMessages": [],
            "hasMoreTurns": false,
            "totalTurns": 0
        })),
    );
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat"]),
    );
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    let sync = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/sync",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(sync.status, 200);
    assert_eq!(
        sync.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
    assert_eq!(sync.json()["heartbeatIntervalMs"], 15000);
}

#[tokio::test]
async fn conversation_error_responses_emit_private_no_store_cache_control() {
    let store = MockApiStore::new();
    store.push_turn_page(
        1,
        "conv-1",
        Ok(json!({
            "stale": true,
            "syncSequence": 5
        })),
    );
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat"]),
    );
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;
    let auth = &[("Authorization", "Bearer tofu_live_owner1")];

    for path in [
        "/api/v4/conversations/conv-1/turns/history",
        "/api/v4/conversations/conv-1/turns/rounds",
    ] {
        let bad = send(server.addr, "GET", path, auth).await;
        assert_eq!(bad.status, 400, "path={path}");
        assert_eq!(
            bad.headers.get("cache-control").map(String::as_str),
            Some("private, no-store"),
            "path={path}"
        );
    }

    let stale = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/history?laneId=main&syncSeq=10",
        auth,
    )
    .await;
    assert_eq!(stale.status, 409);
    assert_eq!(
        stale.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
}

fn unique_scratch_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-native-routes-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn users_and_ui_language_routes_enforce_cas_validation_and_isolation() {
    let store = MockApiStore::new();
    store.seed_tenant_user(
        "usr_alice",
        json!({
            "id": "usr_alice",
            "owner_user_id": 11,
            "email": "alice@example.test",
            "display_name": "Alice",
            "role": "user",
            "status": "active",
            "created_at": 1_700_000_000,
            "last_login_at": 1_700_000_100,
            "email_verified": true,
            "metadata": {}
        }),
    );

    let mut alice_ctx = auth_ctx(11, &["conversations"]);
    alice_ctx.account_user_id = "usr_alice".to_owned();
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations"]),
    );
    tokens.insert("tofu_live_alice".to_owned(), alice_ctx);
    tokens.insert("tofu_admin_root".to_owned(), auth_ctx(1, &["admin"]));

    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. GET /api/v4/users/me unauthenticated -> {authenticated: false, ownerId: null, user: null}.
    let anon = send(
        server.addr,
        "GET",
        "/api/v4/users/me",
        &[("X-Request-ID", "me-anon")],
    )
    .await;
    assert_eq!(anon.status, 200);
    assert_eq!(anon.json()["data"]["authenticated"], false);
    assert_eq!(anon.json()["data"]["ownerId"], Value::Null);
    assert_eq!(anon.json()["data"]["user"], Value::Null);
    let etag = anon.headers.get("etag").unwrap().clone();
    let anon_304 = send(
        server.addr,
        "GET",
        "/api/v4/users/me",
        &[("If-None-Match", &etag)],
    )
    .await;
    assert_eq!(anon_304.status, 304);
    let anon_head = send(server.addr, "HEAD", "/api/v4/users/me", &[]).await;
    assert_eq!(anon_head.status, 200);
    assert!(anon_head.body.is_empty());

    // 2. GET /api/v4/users/me with tenant account resolves tenant.user.get.
    let alice_me = send(
        server.addr,
        "GET",
        "/api/v4/users/me",
        &[("Authorization", "Bearer tofu_live_alice")],
    )
    .await;
    assert_eq!(alice_me.status, 200);
    let ab = alice_me.json();
    assert_eq!(ab["data"]["authenticated"], true);
    assert_eq!(ab["data"]["ownerId"], 11);
    assert_eq!(ab["data"]["user"]["id"], "usr_alice");
    assert_eq!(ab["data"]["user"]["owner_id"], 11);
    assert_eq!(ab["data"]["user"]["email"], "alice@example.test");

    // 3. UI language read -> init (POST) -> idempotent init -> CAS update (PUT) -> conflict (409).
    let read0 = send(
        server.addr,
        "GET",
        "/api/v4/users/me/ui-language",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(read0.status, 200);
    assert_eq!(
        read0.json()["data"],
        json!({"language": null, "ownerId": 1, "revision": 0})
    );

    let init1 = send_body(
        server.addr,
        "POST",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":1,"language":"zh"}"#,
    )
    .await;
    assert_eq!(init1.status, 200);
    assert_eq!(
        init1.json()["data"],
        json!({"language": "zh", "ownerId": 1, "revision": 1})
    );
    assert!(!init1.headers.contains_key("etag"));

    // Second POST wins existing value without bumping revision.
    let init2 = send_body(
        server.addr,
        "POST",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":1,"language":"en"}"#,
    )
    .await;
    assert_eq!(init2.status, 200);
    assert_eq!(
        init2.json()["data"],
        json!({"language": "zh", "ownerId": 1, "revision": 1})
    );

    // Owner 2 isolation: sees its own empty mirror.
    let owner2_read = send(
        server.addr,
        "GET",
        "/api/v4/users/me/ui-language",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(owner2_read.status, 200);
    assert_eq!(
        owner2_read.json()["data"],
        json!({"language": null, "ownerId": 2, "revision": 0})
    );

    // PUT CAS update revision 1 -> 2.
    let put_ok = send_body(
        server.addr,
        "PUT",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":1,"language":"en","expectedRevision":1}"#,
    )
    .await;
    assert_eq!(put_ok.status, 200);
    assert_eq!(
        put_ok.json()["data"],
        json!({"language": "en", "ownerId": 1, "revision": 2})
    );

    // Stale revision -> 409 RFC 7807 conflict.
    let put_conflict = send_body(
        server.addr,
        "PUT",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":1,"language":"zh","expectedRevision":1}"#,
    )
    .await;
    assert_eq!(put_conflict.status, 409);
    assert_eq!(
        put_conflict.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(put_conflict.json()["code"], "conflict");
    assert_eq!(put_conflict.json()["detail"], "database_conflict");

    // Validation failures: mismatched owner -> 403, invalid language -> 400, unknown field -> 400.
    let wrong_owner = send_body(
        server.addr,
        "POST",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":2,"language":"en"}"#,
    )
    .await;
    assert_eq!(wrong_owner.status, 403);
    assert_eq!(wrong_owner.json()["detail"], "Authenticated owner changed");

    let bad_lang = send_body(
        server.addr,
        "POST",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":1,"language":"zz"}"#,
    )
    .await;
    assert_eq!(bad_lang.status, 400);
    assert_eq!(bad_lang.json()["detail"], "Unsupported UI language");

    let extra_field = send_body(
        server.addr,
        "POST",
        "/api/v4/users/me/ui-language",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"expectedOwnerId":1,"language":"en","bogus":true}"#,
    )
    .await;
    assert_eq!(extra_field.status, 400);
    assert_eq!(extra_field.json()["detail"], "Unexpected field(s): bogus");

    // 4. Admin users list / get / patch + 403 non-admin + 404 missing.
    let non_admin_list = send(
        server.addr,
        "GET",
        "/api/v4/users",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(non_admin_list.status, 403);

    let list_ok = send(
        server.addr,
        "GET",
        "/api/v4/users?limit=10&offset=0&status=active",
        &[("Authorization", "Bearer tofu_admin_root")],
    )
    .await;
    assert_eq!(list_ok.status, 200);
    assert_eq!(list_ok.json()["data"]["users"].as_array().unwrap().len(), 1);

    let bad_status = send(
        server.addr,
        "GET",
        "/api/v4/users?status=bogus",
        &[("Authorization", "Bearer tofu_admin_root")],
    )
    .await;
    assert_eq!(bad_status.status, 400);

    let get_missing = send(
        server.addr,
        "GET",
        "/api/v4/users/usr_missing",
        &[("Authorization", "Bearer tofu_admin_root")],
    )
    .await;
    assert_eq!(get_missing.status, 404);

    let patch_ok = send_body(
        server.addr,
        "PATCH",
        "/api/v4/users/usr_alice",
        &[
            ("Authorization", "Bearer tofu_admin_root"),
            ("Content-Type", "application/json"),
        ],
        br#"{"role":"admin","status":"suspended"}"#,
    )
    .await;
    assert_eq!(patch_ok.status, 200);
    assert_eq!(patch_ok.json()["data"]["role"], "admin");
    assert_eq!(patch_ok.json()["data"]["status"], "suspended");

    // 5. Login/signup/logout/create-user are now native in Wave 6 (`users.rs` 12/12);
    // verify `POST /api/v4/users/login` validates natively without touching upstream.
    let login_native = send_body(
        server.addr,
        "POST",
        "/api/v4/users/login",
        &[("Content-Type", "application/json")],
        br#"{"email":"","password":""}"#,
    )
    .await;
    assert_eq!(login_native.status, 400);
}

#[tokio::test]
async fn credentials_api_keys_full_crud_and_owner_isolation() {
    let store = MockApiStore::new();
    let mut tokens = HashMap::new();
    tokens.insert("tofu_admin_owner1".to_owned(), auth_ctx(1, &["admin"]));
    tokens.insert("tofu_admin_owner2".to_owned(), auth_ctx(2, &["admin"]));
    tokens.insert("tofu_live_chat".to_owned(), auth_ctx(1, &["chat"]));

    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. GET /api/v4/keys/whoami unauthenticated & authenticated.
    let who_anon = send(server.addr, "GET", "/api/v4/keys/whoami", &[]).await;
    assert_eq!(who_anon.status, 200);
    assert_eq!(who_anon.json()["data"], json!({"authenticated": false}));

    let who_auth = send(
        server.addr,
        "GET",
        "/api/v4/keys/whoami",
        &[("Authorization", "Bearer tofu_live_chat")],
    )
    .await;
    assert_eq!(who_auth.status, 200);
    assert_eq!(who_auth.json()["data"]["authenticated"], true);
    assert_eq!(who_auth.json()["data"]["owner_id"], 1);
    assert_eq!(who_auth.json()["data"]["scopes"], json!(["chat"]));

    // Non-admin rejected by AuthGate on /api/v4/keys.
    let forbidden = send(
        server.addr,
        "GET",
        "/api/v4/keys",
        &[("Authorization", "Bearer tofu_live_chat")],
    )
    .await;
    assert_eq!(forbidden.status, 403);

    // 2. POST /api/v4/keys mints `tofu_live_` key with SHA-256 hash stored.
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/keys",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"name":"CI runner","scopes":["chat","conversations"],"rate_limit_rpm":120}"#,
    )
    .await;
    assert_eq!(created.status, 201);
    let cb = created.json();
    let token = cb["data"]["token"].as_str().unwrap().to_owned();
    let key_id = cb["data"]["key"]["id"].as_str().unwrap().to_owned();
    assert!(token.starts_with("tofu_live_"));
    assert_eq!(token.len(), "tofu_live_".len() + 32);
    assert!(key_id.starts_with("k_"));
    assert_eq!(cb["data"]["key"]["prefix"].as_str().unwrap(), &token[..16]);

    // Verify stored command carried SHA-256 hash and NEVER plaintext.
    let cmds = store.recorded_commands();
    let create_cmd = cmds
        .iter()
        .find(|c| c.operation == "credential.create")
        .unwrap();
    let stored_hash = create_cmd.payload["secret_hash"].as_str().unwrap();
    assert_eq!(stored_hash.len(), 64);
    assert_ne!(stored_hash, token);
    assert!(!serde_json::to_string(&create_cmd.payload)
        .unwrap()
        .contains(&token));

    // Mint an admin key (`tofu_admin_` prefix).
    let created_admin = send_body(
        server.addr,
        "POST",
        "/api/v4/keys",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"name":"Ops admin","scopes":[],"admin":true}"#,
    )
    .await;
    assert_eq!(created_admin.status, 201);
    assert!(created_admin.json()["data"]["token"]
        .as_str()
        .unwrap()
        .starts_with("tofu_admin_"));

    // Validation errors: unknown scope, empty scopes without admin, unknown field.
    let bad_scope = send_body(
        server.addr,
        "POST",
        "/api/v4/keys",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"name":"Bad","scopes":["nope"]}"#,
    )
    .await;
    assert_eq!(bad_scope.status, 400);
    assert_eq!(bad_scope.json()["detail"], "Unknown scopes: nope");

    let no_scope = send_body(
        server.addr,
        "POST",
        "/api/v4/keys",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"name":"Empty","scopes":[]}"#,
    )
    .await;
    assert_eq!(no_scope.status, 400);

    // 3. GET list + GET single + HEAD + 304 + cross-owner 404 isolation.
    let list1 = send(
        server.addr,
        "GET",
        "/api/v4/keys",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(list1.status, 200);
    assert_eq!(list1.json()["data"]["keys"].as_array().unwrap().len(), 2);

    let list2 = send(
        server.addr,
        "GET",
        "/api/v4/keys",
        &[("Authorization", "Bearer tofu_admin_owner2")],
    )
    .await;
    assert_eq!(list2.status, 200);
    assert_eq!(list2.json()["data"]["keys"].as_array().unwrap().len(), 0);

    let get_own = send(
        server.addr,
        "GET",
        &format!("/api/v4/keys/{key_id}"),
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(get_own.status, 200);
    assert_eq!(get_own.json()["data"]["key"]["id"], key_id);

    let get_other = send(
        server.addr,
        "GET",
        &format!("/api/v4/keys/{key_id}"),
        &[("Authorization", "Bearer tofu_admin_owner2")],
    )
    .await;
    assert_eq!(get_other.status, 404);
    assert_eq!(get_other.json()["detail"], "Key not found");

    // 4. PATCH update (cannot escalate non-admin key to admin; empty patch -> 400).
    let empty_patch = send_body(
        server.addr,
        "PATCH",
        &format!("/api/v4/keys/{key_id}"),
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        b"{}",
    )
    .await;
    assert_eq!(empty_patch.status, 400);

    let patched = send_body(
        server.addr,
        "PATCH",
        &format!("/api/v4/keys/{key_id}"),
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"name":"CI renamed","scopes":["chat","admin"],"disabled":true}"#,
    )
    .await;
    assert_eq!(patched.status, 200);
    assert_eq!(patched.json()["data"]["key"]["name"], "CI renamed");
    assert_eq!(patched.json()["data"]["key"]["disabled"], true);
    // Non-admin key cannot gain `admin` via PATCH!
    assert_eq!(patched.json()["data"]["key"]["scopes"], json!(["chat"]));

    // 5. DELETE revoke + repeat DELETE 404.
    let del1 = send(
        server.addr,
        "DELETE",
        &format!("/api/v4/keys/{key_id}"),
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(del1.status, 200);
    assert_eq!(del1.json()["data"]["revoked"], key_id);

    let del2 = send(
        server.addr,
        "DELETE",
        &format!("/api/v4/keys/{key_id}"),
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(del2.status, 404);

    // 6. Local Fernet credential vault writes (`POST /api/v4/credentials`) are now
    // native in Wave 6 and validate required fields without hitting upstream.
    let vault_native = send_body(
        server.addr,
        "POST",
        "/api/v4/credentials",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        b"{}",
    )
    .await;
    assert_eq!(vault_native.status, 400);
}

#[tokio::test]
async fn vault_list_reads_encrypted_entries_with_legacy_files_present() {
    let root = unique_scratch_dir("legacy-vault");
    let data_dir = root.join("checkout").join("data");
    let secrets = root.join(".secrets");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&secrets).unwrap();
    let github = "github-fixture-token-for-legacy-import";
    let pypi = "pypi-fixture-token-for-legacy-import";
    std::fs::write(secrets.join("github_token"), format!("  {github}\n")).unwrap();
    std::fs::write(
        secrets.join("pypirc"),
        format!("[pypi]\npassword = {pypi}\n"),
    )
    .unwrap();
    let tokens = HashMap::from([("tofu_admin_owner1".into(), auth_ctx(1, &["admin"]))]);
    let server = spawn_host_with_dirs(
        MockApiStore::new(),
        AuthMode::Private,
        tokens,
        Some(data_dir.clone()),
        None,
    )
    .await;
    let headers = [("Authorization", "Bearer tofu_admin_owner1")];
    let listed = send(server.addr, "GET", "/api/v4/credentials", &headers).await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.json()["data"]["credentials"], json!([]));
    let vault = data_dir.join("config").join("credentials_vault.json");
    assert!(!vault.exists());
    let explicit = "github-fixture-token-saved-explicitly";
    let request = json!({"name":"github_token","value":explicit}).to_string();
    let saved = send_body(
        server.addr,
        "POST",
        "/api/v4/credentials",
        &[headers[0], ("Content-Type", "application/json")],
        request.as_bytes(),
    )
    .await;
    assert_eq!(saved.status, 200);
    let stored = std::fs::read_to_string(&vault).unwrap();
    assert!(!stored.contains(explicit));
    std::fs::write(secrets.join("github_token"), "new-source-value").unwrap();
    let repeated = send(server.addr, "GET", "/api/v4/credentials", &headers).await;
    assert_eq!(repeated.status, 200);
    let list = repeated.json();
    let entries = list["data"]["credentials"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "github_token");
    assert!(!list.to_string().contains(explicit));
    assert_eq!(std::fs::read_to_string(vault).unwrap(), stored);
    let revealed = send_body(
        server.addr,
        "POST",
        "/api/v4/credentials/github_token/reveal",
        &headers,
        b"",
    )
    .await;
    assert_eq!(revealed.status, 200);
    assert_eq!(revealed.json()["data"]["value"], explicit);
}

#[tokio::test]
async fn folders_read_enforces_owner_isolation_and_normalizes_view() {
    let store = MockApiStore::new();
    let data_dir = unique_scratch_dir("folders");
    let config_dir = data_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let folders_json = json!([
        {
            "id": "f_legacy",
            "name": "Legacy Personal",
            "color": "#123456",
            "collapsed": false,
            "order": 0,
            "projectPath": "/legacy/root"
        },
        {
            "id": "f_owner1",
            "name": "Project A",
            "color": "javascript:bad",
            "collapsed": true,
            "order": 1,
            "projectPaths": ["/repo/a", "/repo/b", "/repo/a"],
            "readOnlyPaths": ["/repo/b", "/not-in-roots"],
            "revision": 3,
            "ownerUserId": 1
        },
        {
            "id": "f_owner2",
            "name": "Tenant Two Secret",
            "color": "#fff",
            "collapsed": false,
            "order": 0,
            "projectPaths": ["/tenant2"],
            "readOnlyPaths": [],
            "revision": 1,
            "ownerUserId": 2
        }
    ]);
    std::fs::write(
        config_dir.join("folders.json"),
        serde_json::to_vec(&folders_json).unwrap(),
    )
    .unwrap();

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations"]),
    );
    let server = spawn_host_with_dirs(
        Arc::clone(&store),
        AuthMode::Private,
        tokens,
        Some(data_dir.clone()),
        None,
    )
    .await;

    let res1 = send(
        server.addr,
        "GET",
        "/api/v4/folders",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(res1.status, 200);
    let items1 = res1.json()["data"]["items"].as_array().unwrap().clone();
    assert_eq!(items1.len(), 2);
    assert_eq!(items1[0]["id"], "f_legacy");
    assert_eq!(items1[0]["projectPaths"], json!(["/legacy/root"]));
    assert_eq!(items1[0]["revision"], 0);
    assert_eq!(items1[1]["id"], "f_owner1");
    assert_eq!(items1[1]["color"], "");
    assert_eq!(items1[1]["projectPaths"], json!(["/repo/a", "/repo/b"]));
    assert_eq!(items1[1]["readOnlyPaths"], json!(["/repo/b"]));
    assert!(items1[1].get("ownerUserId").is_none());

    // Conditional 304 + HEAD.
    let etag = res1.headers.get("etag").unwrap().clone();
    let r304 = send(
        server.addr,
        "GET",
        "/api/v4/folders",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-None-Match", &etag),
        ],
    )
    .await;
    assert_eq!(r304.status, 304);
    let head = send(
        server.addr,
        "HEAD",
        "/api/v4/folders",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());

    // Owner 2 isolation.
    let res2 = send(
        server.addr,
        "GET",
        "/api/v4/folders",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(res2.status, 200);
    let items2 = res2.json()["data"]["items"].as_array().unwrap().clone();
    assert_eq!(items2.len(), 1);
    assert_eq!(items2[0]["id"], "f_owner2");

    // Folder mutations with a non-empty projectPath are native; the router is
    // provisioned separately by the project lifecycle.
    let created = send_body(
        server.addr,
        "POST",
        "/api/v4/folders",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"name":"Proj","projectPath":"/tmp/proj-a"}"#,
    )
    .await;
    assert_eq!(
        created.status,
        201,
        "POST /api/v4/folders: {}",
        String::from_utf8_lossy(&created.body)
    );
    assert_eq!(created.headers.get("x-proxied-by"), None);
    let created_data = created.json()["data"].clone();
    let created_id = created_data["id"]
        .as_str()
        .expect("created folder id")
        .to_owned();
    assert!(created_id.starts_with("f_"), "id={created_id}");
    assert_eq!(created_data["name"], "Proj");
    assert_eq!(created_data["projectPath"], "/tmp/proj-a");
    assert_eq!(created_data["projectPaths"], json!(["/tmp/proj-a"]));
    assert_eq!(created_data["revision"], 1);

    let updated = send_body(
        server.addr,
        "PUT",
        "/api/v4/folders/f_owner1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"projectPath":"/tmp/proj-b"}"#,
    )
    .await;
    assert_eq!(
        updated.status,
        200,
        "PUT /api/v4/folders/f_owner1: {}",
        String::from_utf8_lossy(&updated.body)
    );
    assert_eq!(updated.headers.get("x-proxied-by"), None);
    let updated_data = updated.json()["data"].clone();
    assert_eq!(updated_data["id"], "f_owner1");
    assert_eq!(updated_data["projectPath"], "/tmp/proj-b");
    assert_eq!(updated_data["projectPaths"], json!(["/tmp/proj-b"]));

    // Subsequent GET read-back verifies both mutations persisted and Owner 2 stays isolated.
    let after1 = send(
        server.addr,
        "GET",
        "/api/v4/folders",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(after1.status, 200);
    let after_items1 = after1.json()["data"]["items"].as_array().unwrap().clone();
    assert_eq!(after_items1.len(), 3);
    let persisted_new = after_items1
        .iter()
        .find(|f| f["id"] == created_id)
        .expect("created folder must persist in GET /api/v4/folders");
    assert_eq!(persisted_new["name"], "Proj");
    assert_eq!(persisted_new["projectPath"], "/tmp/proj-a");
    assert_eq!(persisted_new["projectPaths"], json!(["/tmp/proj-a"]));
    let persisted_updated = after_items1
        .iter()
        .find(|f| f["id"] == "f_owner1")
        .expect("updated folder must persist in GET /api/v4/folders");
    assert_eq!(persisted_updated["projectPath"], "/tmp/proj-b");
    assert_eq!(persisted_updated["projectPaths"], json!(["/tmp/proj-b"]));

    let after2 = send(
        server.addr,
        "GET",
        "/api/v4/folders",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(after2.status, 200);
    let after_items2 = after2.json()["data"]["items"].as_array().unwrap().clone();
    assert_eq!(after_items2.len(), 1);
    assert_eq!(after_items2[0]["id"], "f_owner2");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn memory_reads_and_working_facts_enforce_parity_and_isolation() {
    let store = MockApiStore::new();
    let data_dir = unique_scratch_dir("memory-data");
    let project_root = unique_scratch_dir("memory-proj");
    std::fs::create_dir_all(data_dir.join("memories").join("global")).unwrap();
    std::fs::create_dir_all(project_root.join(".tofu").join("memories")).unwrap();

    std::fs::write(
        data_dir.join("memories").join("global").join("global_note.md"),
        "---\nname: Global Note\ndescription: Global description\nenabled: true\ntags: [ops, rust]\n---\n\nGlobal markdown body.\n",
    )
    .unwrap();
    std::fs::write(
        project_root.join(".tofu").join("memories").join("proj_note.md"),
        "---\nname: Project Note\ndescription: Project description\nenabled: true\ntags: [local]\n---\n\nProject markdown body.\n",
    )
    .unwrap();

    store.seed_conversation(
        1,
        "conv-wf",
        json!({"metadata": {"id": "conv-wf", "title": "WF"}, "messages": []}),
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["chat", "agents:memory"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["chat", "agents:memory"]),
    );
    let server = spawn_host_with_dirs(
        Arc::clone(&store),
        AuthMode::Private,
        tokens,
        Some(data_dir.clone()),
        Some(project_root.clone()),
    )
    .await;

    // 1. GET /api/v4/memory (all, scope=global, scope=project, summary=1).
    let list_all = send(
        server.addr,
        "GET",
        "/api/v4/memory",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(list_all.status, 200);
    let mems = list_all.json()["data"]["memories"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(mems.len(), 2);
    assert_eq!(mems[0]["id"], "global_note");
    assert_eq!(mems[0]["scope"], "global");
    assert_eq!(mems[0]["body"], "Global markdown body.");
    assert!(mems[0].get("filepath").is_none());
    assert_eq!(mems[1]["id"], "proj_note");
    assert_eq!(mems[1]["scope"], "project");

    let list_summary = send(
        server.addr,
        "GET",
        "/api/v4/memory?scope=global&summary=1",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(list_summary.status, 200);
    let smems = list_summary.json()["data"]["memories"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(smems.len(), 1);
    assert!(smems[0].get("body").is_none());

    // 2. GET /api/v4/memory/{id} found + 404.
    let get_one = send(
        server.addr,
        "GET",
        "/api/v4/memory/proj_note",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(get_one.status, 200);
    assert_eq!(get_one.json()["data"]["name"], "Project Note");
    assert_eq!(get_one.json()["data"]["body"], "Project markdown body.");

    let get_missing = send(
        server.addr,
        "GET",
        "/api/v4/memory/does-not-exist",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(get_missing.status, 404);
    assert_eq!(get_missing.json()["detail"], "Memory not found");

    // 3. GET /api/v4/conversations/{id}/working-facts: empty -> populated -> cross-owner 404.
    let wf_empty = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-wf/working-facts",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(wf_empty.status, 200);
    assert_eq!(wf_empty.json()["data"]["revision"], 0);
    assert_eq!(wf_empty.json()["data"]["facts"], json!([]));

    let wf_foreign = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-wf/working-facts",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(wf_foreign.status, 404);
    assert_eq!(wf_foreign.json()["detail"], "not_found");

    // Seed a working-facts record with a fact-only dependency chain.
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"[1,null,\"conv-wf\"]");
    let wf_key = hex::encode(hasher.finalize());
    store.seed_record(
        "working_facts_v1",
        &wf_key,
        json!({
            "owner": 1,
            "tenant": null,
            "conversationId": "conv-wf",
            "facts": {
                "wf_1": {
                    "id": "wf_1",
                    "revision": 1,
                    "text": "Owner rule",
                    "kind": "owner_assertion",
                    "sources": [],
                    "active": true,
                    "actor": "owner"
                },
                "wf_2": {
                    "id": "wf_2",
                    "revision": 1,
                    "text": "Derived claim",
                    "kind": "derived",
                    "sources": [{"kind": "fact", "id": "wf_1", "version": 1}],
                    "active": true,
                    "actor": "agent"
                }
            }
        }),
        2,
    );
    let wf_pop = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-wf/working-facts",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(wf_pop.status, 200);
    assert_eq!(wf_pop.json()["data"]["revision"], 2);
    let facts = wf_pop.json()["data"]["facts"].as_array().unwrap().clone();
    assert_eq!(facts.len(), 2);
    let wf1 = facts.iter().find(|f| f["id"] == "wf_1").unwrap();
    let wf2 = facts.iter().find(|f| f["id"] == "wf_2").unwrap();
    assert_eq!(wf1["status"], "owner_asserted");
    assert_eq!(wf2["status"], "needs_review");
    assert_eq!(wf2["sourceStates"], json!(["owner_asserted"]));

    // 4. Turn-provenance owner-memory lookup: missing item -> RFC 7807 404; present item -> 200.
    let missing_mem = send(
        server.addr,
        "GET",
        "/api/v4/owner-memory/any_item?conversation_id=conv-1",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(
        missing_mem.status,
        404,
        "body={}",
        String::from_utf8_lossy(&missing_mem.body)
    );
    assert_eq!(missing_mem.headers.get("x-proxied-by"), None);
    assert_eq!(
        missing_mem.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    let missing_body = missing_mem.json();
    assert_eq!(missing_body["status"], 404);
    assert_eq!(missing_body["code"], "not_found");
    assert_eq!(missing_body["detail"], "Owner-memory item not found");
    assert!(missing_body["requestId"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));

    let present_mem = send(
        server.addr,
        "GET",
        "/api/v4/owner-memory/global_note?conversation_id=conv-1",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(
        present_mem.status,
        200,
        "body={}",
        String::from_utf8_lossy(&present_mem.body)
    );
    assert_eq!(present_mem.headers.get("x-proxied-by"), None);
    let present_data = present_mem.json()["data"].clone();
    assert_eq!(present_data["item"]["id"], "global_note");
    assert_eq!(present_data["item"]["kind"], "lesson");
    assert_eq!(present_data["chain"], json!([]));
    assert_eq!(present_data["supersedes"], json!([]));

    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&project_root);
}

#[tokio::test]
async fn scheduler_and_timer_routes_cover_reads_controls_and_isolation() {
    let store = MockApiStore::new();
    store.seed_scheduled_task(
        1,
        "task_agent",
        json!({
            "id": "task_agent",
            "user_id": 1,
            "name": "Watch CI",
            "schedule": "*/15 * * * *",
            "command": "check status",
            "task_type": "agent",
            "enabled": true,
            "tools_config": {"search": true},
            "poll_count": 4,
            "execution_count": 1,
            "last_poll_decision": "skip",
            "last_poll_reason": "quiet",
            "last_poll_at": "2026-12-01T10:00:00",
            "last_execution_at": "2026-12-01T09:00:00",
            "last_execution_status": "running",
            "last_execution_task_id": "exec-99",
            "target_conv_id": "conv-1",
            "max_executions": 5
        }),
    );
    store.seed_scheduled_task(
        1,
        "task_disabled",
        json!({
            "id": "task_disabled",
            "user_id": 1,
            "name": "Paused job",
            "schedule": "once:2027-01-01 00:00",
            "command": "echo hi",
            "task_type": "prompt",
            "enabled": false,
            "tools_config": "{}"
        }),
    );
    store.seed_scheduled_task(
        2,
        "task_other",
        json!({
            "id": "task_other",
            "user_id": 2,
            "name": "Owner 2 task",
            "schedule": "0 9 * * *",
            "command": "hi",
            "task_type": "prompt",
            "enabled": true,
            "tools_config": "{}"
        }),
    );
    store.seed_poll_log(
        1,
        "task_agent",
        vec![
            json!({"decision": "skip", "reason": "r1"}),
            json!({"decision": "act", "reason": "r2"}),
        ],
    );
    store.seed_timer(
        1,
        "tmr_1",
        json!({"id": "tmr_1", "user_id": 1, "status": "active", "conv_id": "conv-1", "tools_config": {"model": "ignored-timer-model"}}),
    );
    store.seed_conversation(
        1,
        "conv-1",
        json!({"metadata": {"rev": 42, "settings": {
            "model": "gpt-4.1", "planMode": true
        }}}),
    );
    store.push_override("timer.update", Ok(json!({"outcome": "busy"})));
    store.push_override(
        "timer.update",
        Ok(json!({"outcome": "started", "execution_task_id": "timer-job"})),
    );
    store.seed_timer_poll_log(1, "tmr_1", vec![json!({"decision": "wait"})]);

    let mut tokens = HashMap::new();
    tokens.insert("tofu_admin_owner1".to_owned(), auth_ctx(1, &["admin"]));
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations", "tasks"]),
    );
    let data_dir = unique_scratch_dir("timer-default");
    std::fs::create_dir(data_dir.join("config")).unwrap();
    std::fs::write(
        data_dir.join("config/server_config.json"),
        r#"{"model_defaults":{"default_model":"configured-default"}}"#,
    )
    .unwrap();
    let server = spawn_host_with_dirs(
        Arc::clone(&store),
        AuthMode::Private,
        tokens,
        Some(data_dir.clone()),
        None,
    )
    .await;

    // 1. List enabled-only vs include_disabled=true.
    let list_en = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/tasks",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(list_en.status, 200);
    let tasks = list_en.json()["data"]["tasks"].as_array().unwrap().clone();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], "task_agent");
    assert_eq!(tasks[0]["schedule_human"], "every 15 minutes");
    assert!(tasks[0]["next_run"].as_str().is_some());
    assert_eq!(tasks[0]["tools_config"], "{\"search\": true}");

    let list_all = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/tasks?include_disabled=true",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(list_all.status, 200);
    let tasks_all = list_all.json()["data"]["tasks"].as_array().unwrap().clone();
    assert_eq!(tasks_all.len(), 2);
    let paused = tasks_all
        .iter()
        .find(|t| t["id"] == "task_disabled")
        .unwrap();
    assert_eq!(paused["next_run"], Value::Null);
    assert_eq!(paused["schedule_human"], "once at 2027-01-01 00:00");

    // 2. Get task + cross-owner 404.
    let get_ok = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/tasks/task_agent",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(get_ok.status, 200);
    assert_eq!(get_ok.json()["data"]["task"]["id"], "task_agent");

    let get_foreign = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/tasks/task_agent",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(get_foreign.status, 404);
    assert_eq!(get_foreign.json()["detail"], "Task not found");

    // 3. Poll log & proactive status.
    let plog = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/tasks/task_agent/poll-log?limit=1",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(plog.status, 200);
    assert_eq!(plog.json()["data"]["poll_log"].as_array().unwrap().len(), 1);

    let pstat = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/proactive/status",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(pstat.status, 200);
    assert_eq!(pstat.json()["data"]["proactive"]["total"], 1);
    assert_eq!(pstat.json()["data"]["proactive"]["active"], 1);
    assert_eq!(pstat.json()["data"]["proactive"]["executing"], 1);

    // 4. Pause / resume / delete task (admin scope + 404).
    let pause = send(
        server.addr,
        "POST",
        "/api/v4/scheduler/tasks/task_agent/pause",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(pause.status, 200);

    let resume = send(
        server.addr,
        "POST",
        "/api/v4/scheduler/tasks/task_agent/resume",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(resume.status, 200);

    let del = send(
        server.addr,
        "DELETE",
        "/api/v4/scheduler/tasks/task_disabled",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(del.status, 200);

    let del_again = send(
        server.addr,
        "DELETE",
        "/api/v4/scheduler/tasks/task_disabled",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(del_again.status, 404);

    // 5. Timers list (summary + full) & status (+ cross-owner 404).
    let tsum = send(
        server.addr,
        "GET",
        "/api/v4/timer/list?summary=1",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(tsum.status, 200);
    assert_eq!(
        tsum.json()["data"],
        json!({"active_count": 1, "has_timers": true})
    );

    let tlist = send(
        server.addr,
        "GET",
        "/api/v4/timer/list",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(tlist.status, 200);
    assert_eq!(tlist.json()["data"]["timers"].as_array().unwrap().len(), 1);

    let tstat = send(
        server.addr,
        "GET",
        "/api/v4/timer/tmr_1/status",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(tstat.status, 200);
    assert_eq!(tstat.json()["data"]["timer"]["id"], "tmr_1");
    assert_eq!(
        tstat.json()["data"]["poll_log"].as_array().unwrap().len(),
        1
    );

    let tstat_other = send(
        server.addr,
        "GET",
        "/api/v4/timer/tmr_1/status",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(tstat_other.status, 404);

    let history = send(
        server.addr,
        "GET",
        "/api/v4/scheduler/tasks/task_agent/history",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(history.status, 200);
    assert_eq!(history.headers.get("x-proxied-by"), None);
    assert_eq!(
        history.json()["data"]["history"][0]["execution_task_id"],
        "exec-99"
    );
    let trigger = send(
        server.addr,
        "POST",
        "/api/v4/scheduler/tasks/task_agent/trigger",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(trigger.status, 409);
    assert_eq!(trigger.json()["code"], "scheduler_trigger_unavailable");
    for (status, task) in [(409, Value::Null), (200, json!("timer-job"))] {
        if status == 200 {
            store.seed_conversation(
                1,
                "conv-1",
                json!({"metadata": {"rev": 43, "settings": {}}}),
            );
        }
        let triggered = send(
            server.addr,
            "POST",
            "/api/v4/timer/tmr_1/trigger",
            &[("Authorization", "Bearer tofu_admin_owner1")],
        )
        .await;
        assert_eq!(triggered.status, status, "{}", triggered.json());
        assert_eq!(triggered.headers.get("x-proxied-by"), None);
        if status == 409 {
            assert_eq!(triggered.json()["code"], "timer_delivery_retry");
        } else {
            assert_eq!(triggered.json()["data"]["execution_task_id"], task);
        }
    }
    let commands = store.recorded_commands();
    let delivery = commands
        .iter()
        .find(|command| command.operation == "timer.update")
        .unwrap();
    assert_eq!(delivery.payload["user_id"], 1);
    assert_eq!(delivery.payload["delivery"]["config"]["model"], "gpt-4.1");
    assert_eq!(delivery.payload["delivery"]["config"]["planMode"], true);
    assert_eq!(delivery.payload["delivery"]["expected_revision"], 42);
    let fallback = commands
        .iter()
        .filter(|command| command.operation == "timer.update")
        .nth(1)
        .unwrap();
    assert_eq!(
        fallback.payload["delivery"]["config"]["model"],
        "configured-default"
    );
    assert_eq!(fallback.payload["delivery"]["expected_revision"], 43);
    let cancelled = send(
        server.addr,
        "POST",
        "/api/v4/timer/tmr_1/cancel",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(cancelled.status, 200);
    assert_eq!(cancelled.headers.get("x-proxied-by"), None);
    std::fs::remove_dir_all(data_dir).unwrap();
}

#[tokio::test]
async fn model_routing_and_conversation_diagnostic_routes_enforce_parity_and_isolation() {
    let store = MockApiStore::new();
    // Owner 1 has a seeded model-routing aggregate with providers and models;
    // every read (including the populated authority projection) is native.
    store.seed_model_routing(
        1,
        "",
        json!({
            "revision": 4,
            "updated_at": 1700000000.0,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 4,
                "creators": [],
                "models": [{"creator_id": "openai", "model_id": "gpt-5"}],
                "providers": [{"provider_id": "openai", "display_name": "OpenAI"}],
                "provider_accesses": [{"provider_access_id": "pa_1", "provider_id": "openai"}],
                "connections": [{"connection_id": "c_1", "provider_access_id": "pa_1", "base_url": "https://api.openai.com/v1"}],
                "credentials": [{"credential_id": "cr_1", "provider_access_id": "pa_1", "key_hint": "sk-****1234"}],
                "offerings": [{"offering_id": "o_1", "provider_access_id": "pa_1"}],
                "deployments": [{"deployment_id": "d_1", "offering_id": "o_1", "connection_id": "c_1"}]
            }
        }),
    );
    store.seed_diagnostic(
        1,
        "conv-diag",
        json!({"kind": "header", "conversationId": "conv-diag", "revision": 5, "turnCount": 2}),
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["providers", "conversations"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["providers", "conversations"]),
    );
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. Owner 2 (unconfigured) gets empty model-routing v2 authority natively!
    let mr2 = send(
        server.addr,
        "GET",
        "/api/v4/model-routing",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(mr2.status, 200);
    assert_eq!(mr2.json()["data"]["revision"], 0);
    assert_eq!(mr2.json()["data"]["metadata_inheritance_supported"], true);
    assert_eq!(
        mr2.json()["data"]["model_routing"]["contract_version"],
        "tofu.model-routing/v2"
    );
    assert_eq!(mr2.json()["data"]["reasoning_controls"], json!([]));

    // 2. Owner 1 lists providers & fetches single provider natively!
    let provs1 = send(
        server.addr,
        "GET",
        "/api/v4/providers",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(provs1.status, 200);
    assert_eq!(provs1.json()["data"]["revision"], 4);
    assert_eq!(
        provs1.json()["data"]["providers"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        provs1.json()["data"]["providers"][0]["provider"]["provider_id"],
        "openai"
    );

    let prov_one = send(
        server.addr,
        "GET",
        "/api/v4/providers/openai",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(prov_one.status, 200);
    assert_eq!(
        prov_one.json()["data"]["provider"]["connections"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(prov_one.json()["data"]["revision"], 4);

    // Cross-owner isolation: owner 2 gets 404 on owner 1's provider.
    let prov_other = send(
        server.addr,
        "GET",
        "/api/v4/providers/openai",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(prov_other.status, 404);
    assert_eq!(prov_other.json()["detail"], "Provider not found");

    // 3. Conversation diagnostic read: happy path, validation errors, 404, 503.
    let diag_ok = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-diag/diagnostic?kind=header",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(diag_ok.status, 200);
    assert_eq!(diag_ok.json()["data"]["revision"], 5);

    let diag_bad = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-diag/diagnostic?kind=turn",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(diag_bad.status, 400);
    assert_eq!(
        diag_bad.json()["detail"],
        "revision and index are required for turn/chunk reads"
    );

    let diag_other = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-diag/diagnostic",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(diag_other.status, 404);
    assert_eq!(
        diag_other.json()["code"],
        "diagnostic_conversation_not_found"
    );

    store.push_override(
        "conversation.diagnostic",
        Err(RouteStorageError::new(
            "unknown_operation",
            "unsupported",
            false,
            None,
            None,
        )),
    );
    let diag_503 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-diag/diagnostic",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(diag_503.status, 503);
    assert_eq!(diag_503.json()["code"], "diagnostic_upgrade_required");

    // 4. Populated `/api/v4/model-routing` is projected natively;
    // `/providers/templates` is native too. No route reaches the upstream.
    let templates = send(
        server.addr,
        "GET",
        "/api/v4/providers/templates",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(templates.status, 200);
    assert_eq!(templates.headers.get("x-proxied-by"), None);

    let resp = send_body(
        server.addr,
        "GET",
        "/api/v4/model-routing",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        b"{}",
    )
    .await;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.headers.get("x-proxied-by"),
        None,
        "GET /api/v4/model-routing must be native"
    );
    assert_eq!(resp.json()["data"]["revision"], 4);
    assert_eq!(
        resp.json()["data"]["model_routing"]["models"][0]["model_id"],
        "gpt-5"
    );
    assert!(resp.json()["data"]["reasoning_controls"].is_array());
    assert_eq!(
        resp.json()["data"]["model_routing"].get("subscription_accounts"),
        None
    );
}

#[tokio::test]
async fn personal_owner_signup_creates_the_password_login_and_locks_setup() {
    let store = MockApiStore::new();
    let data = tempfile::tempdir().unwrap();
    let server = spawn_host_with_dirs(
        Arc::clone(&store),
        AuthMode::Open,
        HashMap::new(),
        Some(data.path().to_path_buf()),
        None,
    )
    .await;

    let before = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("Accept", "application/json")],
    )
    .await;
    assert_eq!(before.status, 200);
    assert_eq!(before.json()["data"]["owner_password_configured"], false);
    assert_eq!(before.json()["data"]["owner_setup_available"], true);

    let signup = send_body(
        server.addr,
        "POST",
        "/api/v4/users/signup",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        br#"{"email":"owner@example.com","password":"correct horse","display_name":"Owner"}"#,
    )
    .await;
    assert_eq!(
        signup.status,
        201,
        "{}",
        String::from_utf8_lossy(&signup.body)
    );
    assert!(signup.json()["data"]["token"]
        .as_str()
        .unwrap()
        .starts_with("tofu_admin_"));
    let cookie = signup.headers.get("set-cookie").expect("session cookie");
    assert!(cookie.starts_with("tofu_session=tofu_admin_"));
    assert!(cookie.contains("HttpOnly"));

    let config = data.path().join("config/owner_auth.json");
    assert!(config.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("pbkdf2$"));
    assert!(!saved.contains("correct horse"));

    let after = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("Accept", "application/json")],
    )
    .await;
    assert_eq!(after.json()["data"]["owner_password_configured"], true);
    assert_eq!(after.json()["data"]["owner_setup_available"], false);

    let denied = send_body(
        server.addr,
        "POST",
        "/api/v4/users/login",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        br#"{"email":"owner@example.com","password":"wrong password"}"#,
    )
    .await;
    assert_eq!(denied.status, 401);

    let login = send_body(
        server.addr,
        "POST",
        "/api/v4/users/login",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        br#"{"email":"OWNER@example.com","password":"correct horse"}"#,
    )
    .await;
    assert_eq!(
        login.status,
        200,
        "{}",
        String::from_utf8_lossy(&login.body)
    );
    assert!(login
        .headers
        .get("set-cookie")
        .unwrap()
        .starts_with("tofu_session=tofu_admin_"));

    let second_setup = send_body(
        server.addr,
        "POST",
        "/api/v4/users/signup",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        br#"{"email":"other@example.com","password":"correct horse"}"#,
    )
    .await;
    assert_eq!(second_setup.status, 403);
}

#[tokio::test]
async fn owner_credentials_endpoint_exposes_email_to_owner_only_and_supports_reset_with_fail_closed_authz(
) {
    let store = MockApiStore::new();
    let data = tempfile::tempdir().unwrap();
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_admin_owner1".to_owned(),
        AuthContext {
            key_id: "k_owner1".to_owned(),
            name: "owner-admin".to_owned(),
            scopes: ["admin".to_owned(), "chat".to_owned()]
                .into_iter()
                .collect(),
            owner_user_id: Some(1),
            tenant_id: Some(String::new()),
            account_user_id: String::new(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
        },
    );
    tokens.insert(
        "tofu_live_chatonly".to_owned(),
        AuthContext {
            key_id: "k_chat".to_owned(),
            name: "chat-only".to_owned(),
            scopes: ["chat".to_owned()].into_iter().collect(),
            owner_user_id: Some(1),
            tenant_id: Some(String::new()),
            account_user_id: String::new(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
        },
    );
    tokens.insert(
        "tofu_admin_other_user".to_owned(),
        AuthContext {
            key_id: "k_other".to_owned(),
            name: "other-owner".to_owned(),
            scopes: ["admin".to_owned()].into_iter().collect(),
            owner_user_id: Some(2),
            tenant_id: Some("tenant-2".to_owned()),
            account_user_id: "u_2".to_owned(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
        },
    );
    let server = spawn_host_with_dirs(
        Arc::clone(&store),
        AuthMode::Private,
        tokens,
        Some(data.path().to_path_buf()),
        None,
    )
    .await;

    // 1. Unauthenticated callers fail closed (401) on POST /api/v4/auth/owner-credentials
    //    and never see owner_email on GET /api/v4/auth/mode.
    let unauth_post = send_body(
        server.addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        &[("Content-Type", "application/json")],
        br#"{"email":"attacker@evil.example","password":"password1234"}"#,
    )
    .await;
    assert_eq!(unauth_post.status, 401);

    let chat_post = send_body(
        server.addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        &[
            ("Authorization", "Bearer tofu_live_chatonly"),
            ("Content-Type", "application/json"),
        ],
        br#"{"email":"chat@example.com","password":"password1234"}"#,
    )
    .await;
    assert_eq!(chat_post.status, 403);

    let foreign_post = send_body(
        server.addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        &[
            ("Authorization", "Bearer tofu_admin_other_user"),
            ("Content-Type", "application/json"),
        ],
        br#"{"email":"foreign@example.com","password":"password1234"}"#,
    )
    .await;
    assert_eq!(foreign_post.status, 403);

    // 2. Authenticated owner sets credentials in 1 step (mode 0600, PBKDF2-SHA256, never returns password_hash).
    let set_resp = send_body(
        server.addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"email":"Owner@Tofu.Local","password":"initial-secret-1"}"#,
    )
    .await;
    assert_eq!(
        set_resp.status,
        200,
        "{}",
        String::from_utf8_lossy(&set_resp.body)
    );
    let set_json = set_resp.json();
    assert_eq!(set_json["data"]["owner_email"], "owner@tofu.local");
    assert_eq!(set_json["data"]["owner_password_configured"], true);
    assert_eq!(set_json["data"]["owner_password_invalid"], false);
    assert!(!serde_json::to_string(&set_json)
        .unwrap()
        .contains("pbkdf2$"));
    assert!(!serde_json::to_string(&set_json)
        .unwrap()
        .contains("initial-secret-1"));

    let config_path = data.path().join("config/owner_auth.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 3. Authenticated owner reads owner_email (never password_hash); unauthenticated caller does NOT.
    let auth_mode = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("Authorization", "Bearer tofu_admin_owner1")],
    )
    .await;
    assert_eq!(auth_mode.status, 200);
    let auth_mode_json = auth_mode.json();
    assert_eq!(auth_mode_json["data"]["owner_email"], "owner@tofu.local");
    assert_eq!(auth_mode_json["data"]["owner_password_configured"], true);
    assert_eq!(auth_mode_json["data"]["owner_credentials_manageable"], true);
    assert!(!serde_json::to_string(&auth_mode_json)
        .unwrap()
        .contains("pbkdf2$"));

    let unauth_mode = send(server.addr, "GET", "/api/v4/auth/mode", &[]).await;
    assert_eq!(unauth_mode.status, 200);
    let unauth_mode_json = unauth_mode.json();
    assert_eq!(unauth_mode_json["data"]["owner_password_configured"], true);
    assert!(unauth_mode_json["data"].get("owner_email").is_none());

    // 4. Resetting password alone reuses existing owner_email; login works with new password & rejects old.
    let reset_resp = send_body(
        server.addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        &[
            ("Authorization", "Bearer tofu_admin_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"password":"rotated-secret-2"}"#,
    )
    .await;
    assert_eq!(reset_resp.status, 200);
    assert_eq!(reset_resp.json()["data"]["owner_email"], "owner@tofu.local");

    let old_login = send_body(
        server.addr,
        "POST",
        "/api/v4/users/login",
        &[("Content-Type", "application/json")],
        br#"{"email":"owner@tofu.local","password":"initial-secret-1"}"#,
    )
    .await;
    assert_eq!(old_login.status, 401);

    let new_login = send_body(
        server.addr,
        "POST",
        "/api/v4/users/login",
        &[("Content-Type", "application/json")],
        br#"{"email":"owner@tofu.local","password":"rotated-secret-2"}"#,
    )
    .await;
    assert_eq!(
        new_login.status,
        200,
        "{}",
        String::from_utf8_lossy(&new_login.body)
    );
    assert!(new_login
        .headers
        .get("set-cookie")
        .unwrap()
        .starts_with("tofu_session=tofu_admin_"));
}

#[tokio::test]
async fn cloudflare_tunnel_magic_login_link_redeems_into_authenticated_session() {
    struct StoreBackedValidator {
        store: Arc<MockApiStore>,
    }
    impl CredentialValidator for StoreBackedValidator {
        fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
            let expected_hash = tofu_bytes_util::sha256_hex(token.trim().as_bytes());
            let cmds = self.store.recorded_commands();
            for cmd in cmds.iter().rev() {
                if cmd.operation == "credential.create"
                    && cmd.payload.get("secret_hash").and_then(Value::as_str)
                        == Some(expected_hash.as_str())
                {
                    let scopes = cmd
                        .payload
                        .get("scopes")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    return Ok(Some(AuthContext {
                        key_id: cmd
                            .payload
                            .get("credential_id")
                            .and_then(Value::as_str)
                            .unwrap_or("k_magic")
                            .to_owned(),
                        name: cmd
                            .payload
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("magic")
                            .to_owned(),
                        scopes,
                        owner_user_id: cmd.payload.get("owner_user_id").and_then(Value::as_i64),
                        tenant_id: Some(
                            cmd.payload
                                .get("tenant_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                        account_user_id: cmd
                            .payload
                            .get("account_user_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        rate_limit_rpm: 0,
                        rate_limit_tpd: 0,
                        via_open_mode: false,
                    }));
                }
            }
            Ok(None)
        }
    }

    async fn send_with_host(
        addr: SocketAddr,
        method: &str,
        target: &str,
        host: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> HttpReply {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut raw =
            format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for (k, v) in headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() {
            raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        raw.push_str("\r\n");
        stream.write_all(raw.as_bytes()).await.unwrap();
        if !body.is_empty() {
            stream.write_all(body).await.unwrap();
        }
        let mut bytes = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_end(&mut bytes),
        )
        .await
        .expect("response timeout")
        .unwrap();
        let split = bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("missing header separator");
        let head = String::from_utf8_lossy(&bytes[..split]);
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
        HttpReply {
            status,
            headers: resp_headers,
            body: bytes[split + 4..].to_vec(),
        }
    }

    let store = MockApiStore::new();
    let data = tempfile::tempdir().unwrap();
    let protected = tofu_front_host::storage_auth::ProtectedHosts::default();
    let supervisor = Arc::new(
        tofu_front_host::routes::remote_access::RemoteAccessSupervisor::new(
            15000,
            protected.clone(),
        ),
    );
    let validator = Arc::new(StoreBackedValidator {
        store: Arc::clone(&store),
    });
    let gate = Arc::new(
        AuthGate::with_policy(validator, AuthMode::Open, false).with_protected_hosts(protected),
    );
    let store_port: Arc<dyn ApiStoragePort> = store.clone();
    let routes = NativeRoutes::with_store(store_port)
        .with_auth_mode_provider(Arc::new(|| AuthModeState {
            mode: AuthMode::Open,
            since: 0.0,
            set_by: "default".to_owned(),
            source: "default",
        }))
        .with_data_dir(data.path().to_path_buf())
        .with_remote_access_supervisor(supervisor);
    let host = FrontHost::new(Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, shutdown_rx).await;
    });

    // 1. Local owner on loopback sets credentials and mints a Cloudflare magic login link.
    let cred = send_with_host(
        addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        "127.0.0.1:15000",
        &[("Content-Type", "application/json")],
        br#"{"email":"cf-owner@example.com","password":"cf-password-123"}"#,
    )
    .await;
    assert_eq!(cred.status, 200);

    let configured = send_with_host(
        addr,
        "PUT",
        "/api/v4/resources/remote-access/config",
        "127.0.0.1:15000",
        &[("Content-Type", "application/json")],
        br#"{"custom_public_url":"https://demo-tunnel.trycloudflare.com"}"#,
    )
    .await;
    assert_eq!(configured.status, 200);

    let minted = send_with_host(
        addr,
        "POST",
        "/api/v4/resources/remote-access/mobile-link",
        "127.0.0.1:15000",
        &[("Content-Type", "application/json")],
        br#"{"url":"https://demo-tunnel.trycloudflare.com","label":"Laptop"}"#,
    )
    .await;
    assert_eq!(
        minted.status,
        201,
        "{}",
        String::from_utf8_lossy(&minted.body)
    );
    let login_url = minted.json()["data"]["login_url"]
        .as_str()
        .unwrap()
        .to_owned();
    let token_query = login_url
        .strip_prefix("https://demo-tunnel.trycloudflare.com")
        .expect("magic login link prefix");
    assert!(token_query.starts_with("/?token=tofu_admin_"));

    // 2. Unauthenticated public Cloudflare visitor cannot access owner_email or reset credentials.
    let cf_headers = [
        ("CF-Connecting-IP", "203.0.113.42"),
        ("X-Forwarded-Proto", "https"),
    ];
    let cf_mode_unauth = send_with_host(
        addr,
        "GET",
        "/api/v4/auth/mode",
        "demo-tunnel.trycloudflare.com",
        &cf_headers,
        b"",
    )
    .await;
    assert_eq!(cf_mode_unauth.status, 200);
    assert!(cf_mode_unauth.json()["data"].get("owner_email").is_none());

    let cf_cred_unauth = send_with_host(
        addr,
        "POST",
        "/api/v4/auth/owner-credentials",
        "demo-tunnel.trycloudflare.com",
        &[
            ("CF-Connecting-IP", "203.0.113.42"),
            ("X-Forwarded-Proto", "https"),
            ("Content-Type", "application/json"),
        ],
        br#"{"email":"evil@example.com","password":"password1234"}"#,
    )
    .await;
    assert_eq!(cf_cred_unauth.status, 401);

    // 3. Redeeming the Cloudflare magic login link sets the session cookie and redirects to `/`.
    let redeem = send_with_host(
        addr,
        "GET",
        token_query,
        "demo-tunnel.trycloudflare.com",
        &cf_headers,
        b"",
    )
    .await;
    assert_eq!(redeem.status, 303);
    assert_eq!(
        redeem.headers.get("location").map(String::as_str),
        Some("/")
    );
    let set_cookie = redeem
        .headers
        .get("set-cookie")
        .expect("magic link sets session cookie");
    assert!(set_cookie.starts_with("tofu_session=tofu_admin_"));
    assert!(set_cookie.contains("HttpOnly"));
    let cookie_pair = set_cookie.split(';').next().unwrap().trim().to_owned();

    // 4. Subsequent Cloudflare request carrying the redeemed session cookie is fully authenticated!
    let cf_authed_mode = send_with_host(
        addr,
        "GET",
        "/api/v4/auth/mode",
        "demo-tunnel.trycloudflare.com",
        &[
            ("CF-Connecting-IP", "203.0.113.42"),
            ("X-Forwarded-Proto", "https"),
            ("Cookie", &cookie_pair),
        ],
        b"",
    )
    .await;
    assert_eq!(cf_authed_mode.status, 200);
    assert_eq!(
        cf_authed_mode.json()["data"]["owner_email"],
        "cf-owner@example.com"
    );

    let cf_remote_status = send_with_host(
        addr,
        "GET",
        "/api/v4/resources/remote-access",
        "demo-tunnel.trycloudflare.com",
        &[
            ("CF-Connecting-IP", "203.0.113.42"),
            ("X-Forwarded-Proto", "https"),
            ("Cookie", &cookie_pair),
        ],
        b"",
    )
    .await;
    assert_eq!(cf_remote_status.status, 200);
    assert_eq!(
        cf_remote_status.json()["data"]["owner_email"],
        "cf-owner@example.com"
    );
    assert_eq!(
        cf_remote_status.json()["data"]["owner_password_configured"],
        true
    );

    let _ = shutdown_tx.send(());
}

#[tokio::test]
async fn conversations_preview_artifacts_and_complete_get_use_bounded_windowed_reads() {
    let store = MockApiStore::new();
    store.seed_conversation(
        1,
        "c-small",
        json!({
            "metadata": {"id": "c-small", "title": "Small", "msg_count": 3, "created_at": 1, "updated_at": 2, "rev": 1, "settings": {}},
            "messages": [
                {"role": "user", "content": "m0"},
                {"role": "assistant", "content": "m1"},
                {"role": "user", "content": "m2"},
            ]
        }),
    );
    store.seed_conversation(
        1,
        "c-empty",
        json!({
            "metadata": {"id": "c-empty", "title": "Empty", "msg_count": 0, "created_at": 1, "updated_at": 2, "rev": 1, "settings": {}},
            "messages": []
        }),
    );
    let mut large_msgs = Vec::with_capacity(505);
    large_msgs.push(json!({"role": "assistant", "content": "greeting"}));
    large_msgs.push(json!({"role": "user", "content": "hello first"}));
    for i in 2..505 {
        large_msgs.push(json!({"role": "assistant", "content": format!("msg-{i}")}));
    }
    store.seed_conversation(
        1,
        "c-large",
        json!({
            "metadata": {"id": "c-large", "title": "Large", "msg_count": 505, "created_at": 1, "updated_at": 2, "rev": 4, "settings": {}},
            "messages": large_msgs
        }),
    );
    let html_filler = "<p>Bounded artifact scan paragraph.</p>\n".repeat(70);
    store.seed_conversation(
        1,
        "c-art",
        json!({
            "metadata": {"id": "c-art", "title": "Art", "msg_count": 2, "created_at": 1, "updated_at": 2, "rev": 2, "settings": {}},
            "messages": [
                {"role": "user", "content": "make report"},
                {
                    "role": "assistant",
                    "_msgId": "m-art",
                    "content": format!("```html\n<!DOCTYPE html><html><head><title>Report</title></head><body><h1>Hi</h1>\n{html_filler}</body></html>\n```")
                }
            ]
        }),
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat", "artifacts"]),
    );
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;
    let auth = &[("Authorization", "Bearer tofu_live_owner1")];

    // 1. Small complete read: 1 bounded RPC with message_window=500, no `windowed: true`.
    let small = send(server.addr, "GET", "/api/v4/conversations/c-small", auth).await;
    assert_eq!(small.status, 200);
    let small_json = small.json();
    assert_eq!(small_json["data"]["messages"].as_array().unwrap().len(), 3);
    assert!(small_json["data"].get("windowed").is_none());
    let q_small: Vec<_> = store
        .recorded_queries()
        .into_iter()
        .filter(|q| q.operation == "conversation.get" && q.payload["conv_id"] == "c-small")
        .collect();
    assert_eq!(q_small.len(), 1);
    assert_eq!(q_small[0].payload["message_window"], 500);

    // 2. Large complete read (>500): stitches 500 then 5, never unwindowed.
    let large = send(server.addr, "GET", "/api/v4/conversations/c-large", auth).await;
    assert_eq!(large.status, 200);
    let large_msgs = large.json()["data"]["messages"].as_array().unwrap().clone();
    assert_eq!(large_msgs.len(), 505);
    assert_eq!(large_msgs[0]["content"], "greeting");
    assert_eq!(large_msgs[504]["content"], "msg-504");
    let q_large: Vec<_> = store
        .recorded_queries()
        .into_iter()
        .filter(|q| q.operation == "conversation.get" && q.payload["conv_id"] == "c-large")
        .collect();
    assert_eq!(q_large.len(), 2);
    assert_eq!(q_large[0].payload["message_window"], 500);
    assert_eq!(q_large[1].payload["message_window"], 5);
    assert_eq!(q_large[1].payload["before_sequence"], 5);

    // 3. Preview scans only the head (window=1 then window=2), returning total_count=505.
    let before_preview = store.recorded_queries().len();
    let prev = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-large/preview",
        auth,
    )
    .await;
    assert_eq!(prev.status, 200);
    let prev_data = prev.json()["data"].clone();
    assert_eq!(prev_data["firstUserMessage"], "hello first");
    assert_eq!(prev_data["msgCount"], 505);
    let q_prev: Vec<_> = store.recorded_queries()[before_preview..]
        .iter()
        .filter(|q| q.operation == "conversation.get")
        .cloned()
        .collect();
    assert_eq!(q_prev.len(), 2);
    assert_eq!(q_prev[0].payload["message_window"], 1);
    assert_eq!(q_prev[0].payload["before_sequence"], 1);
    assert_eq!(q_prev[1].payload["message_window"], 2);
    assert_eq!(q_prev[1].payload["before_sequence"], 3);

    // Empty conversation preview completes in 1 bounded RPC.
    let empty_prev = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-empty/preview",
        auth,
    )
    .await;
    assert_eq!(empty_prev.status, 200);
    assert_eq!(empty_prev.json()["data"]["firstUserMessage"], "");
    assert_eq!(empty_prev.json()["data"]["msgCount"], 0);

    // 4. Artifacts scan uses bounded `get_document` and recovers from resource_bound refusal.
    store.push_override(
        "conversation.get",
        Err(RouteStorageError::new(
            "database_resource_exhausted",
            "turn list exceeds its bounded streamed payload",
            false,
            None,
            Some("conversation.get".to_owned()),
        )),
    );
    let scan = send_body(
        server.addr,
        "POST",
        "/api/v4/artifacts/scan",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("Content-Type", "application/json"),
        ],
        br#"{"conv_id":"c-art"}"#,
    )
    .await;
    assert_eq!(
        scan.status,
        200,
        "scan failed: {}",
        String::from_utf8_lossy(&scan.body)
    );
    assert_eq!(scan.json()["data"]["scanned"], 1);
    assert_eq!(scan.json()["data"]["created"], 1);

    // Every single `conversation.get` emitted above carried no `include_messages`
    // and either `derive_messages: false` or `message_window > 0`.
    for q in store
        .recorded_queries()
        .into_iter()
        .filter(|q| q.operation == "conversation.get")
    {
        assert!(
            q.payload.get("include_messages").is_none(),
            "{:?}",
            q.payload
        );
        let meta_only = q.payload.get("derive_messages") == Some(&json!(false));
        let windowed = q
            .payload
            .get("message_window")
            .and_then(Value::as_i64)
            .is_some_and(|w| w > 0);
        assert!(
            meta_only || windowed,
            "unbounded conversation.get: {:?}",
            q.payload
        );
    }
}
