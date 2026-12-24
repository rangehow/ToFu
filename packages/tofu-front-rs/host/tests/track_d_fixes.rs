//! Behavioral integration tests for Track D native routes, OAuth usage batching,
//! project coordination routes, and mobile/remote access fixes.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::{normalise_scopes, AuthContext, ALL_SCOPES};
use tofu_front_host::auth_mode::{AuthMode, AuthModeState};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const AUTH_OWNER: (&str, &str) = ("Authorization", "Bearer tofu_live_owner1");
const AUTH_ADMIN: (&str, &str) = ("Authorization", "Bearer tofu_admin_root");
const JSON_CT: (&str, &str) = ("Content-Type", "application/json");

use tofu_bytes_util::sha256_hex;

#[derive(Default)]
struct TrackDStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    attempts: Mutex<HashMap<(i64, String), Value>>,
    dispatch_docs: Mutex<BTreeMap<(i64, String, String, String), (Value, u64)>>,
    scheduled_tasks: Mutex<HashMap<String, Value>>,
    active_workers: Mutex<Vec<Value>>,
    credentials: Mutex<HashMap<String, Value>>,
    model_routing: Mutex<HashMap<i64, Value>>,
    turn_usage_batch_sizes: Mutex<Vec<usize>>,
    fail_turn_usage_after_batches: Mutex<Option<usize>>,
    turn_create_pair_payloads: Mutex<Vec<Value>>,
}

impl TrackDStore {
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

    fn seed_model_routing(&self, owner: i64, models: &[&str]) {
        let model_rows: Vec<Value> = models
            .iter()
            .map(|id| json!({"model_id": id, "id": id, "enabled": true}))
            .collect();
        self.model_routing.lock().unwrap().insert(
            owner,
            json!({
                "revision": 1,
                "updated_at": 1_700_000_000.0,
                "document": {
                    "models": model_rows,
                    "providers": [{
                        "provider_id": "test-provider",
                        "enabled": true,
                        "api_key": "sk-test",
                        "models": model_rows,
                    }],
                    "default_model": models.first().copied().unwrap_or(""),
                }
            }),
        );
    }
}

impl ApiStoragePort for TrackDStore {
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
            "system.schema_version" => Ok(json!({
                "version": 43,
                "projectConsultationDispatch": 1,
                "projectConsultationTextDependencies": 1,
                "projectConsultationLinkedRework": 1,
                "projectConsultationSegmentedGrants": 1,
                "projectFileGrantDispatch": 1,
                "projectFileGrantDependencies": 1,
            })),
            "record.get" => {
                let ns = payload["namespace"].as_str().unwrap_or("");
                let key = payload["key"].as_str().unwrap_or("");
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map(|(v, ver)| json!({"key": key, "value": v, "version": ver}))
                    .unwrap_or(Value::Null))
            }
            "record.list" => {
                let ns = payload["namespace"].as_str().unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                let rows: Vec<Value> = self
                    .records
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((rns, rkey), _)| {
                        rns == ns
                            && rkey.starts_with(prefix)
                            && (after.is_empty() || rkey.as_str() > after)
                    })
                    .take(limit)
                    .map(|((_, rkey), (v, ver))| json!({"key": rkey, "value": v, "version": ver}))
                    .collect();
                Ok(Value::Array(rows))
            }
            "conversation.get" => {
                let id = payload["conv_id"].as_str().unwrap_or("");
                match self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(owner, id.to_owned()))
                {
                    Some(conv) => Ok(json!({
                        "metadata": conv,
                        "settings": conv["settings"],
                        "messages": [],
                    })),
                    None => Err(RouteStorageError::new(
                        "database_not_found",
                        "conversation not found",
                        false,
                        None,
                        None,
                    )),
                }
            }
            "conversation.list" => {
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                let mut rows: Vec<Value> = self
                    .conversations
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, _), _)| *u == owner)
                    .map(|(_, c)| c.clone())
                    .collect();
                rows.sort_by(|a, b| {
                    let ta = a["updated_at"].as_i64().unwrap_or(0);
                    let tb = b["updated_at"].as_i64().unwrap_or(0);
                    tb.cmp(&ta).then_with(|| {
                        a["id"]
                            .as_str()
                            .unwrap_or("")
                            .cmp(b["id"].as_str().unwrap_or(""))
                    })
                });
                rows.truncate(limit);
                if payload.get("catalog_page").and_then(Value::as_bool) == Some(true) {
                    Ok(json!({"items": rows, "has_more": false}))
                } else {
                    Ok(Value::Array(rows))
                }
            }
            "turn.get" => {
                let conv = payload["conversation_id"].as_str().unwrap_or("");
                let tid = payload["turn_id"].as_str().unwrap_or("");
                Ok(self
                    .turns
                    .lock()
                    .unwrap()
                    .get(&(owner, conv.to_owned(), tid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.list" => {
                let conv = payload["conversation_id"].as_str().unwrap_or("");
                let rows: Vec<Value> = self
                    .turns
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, c, _), _)| *u == owner && c == conv)
                    .map(|(_, t)| t.clone())
                    .collect();
                Ok(Value::Array(rows))
            }
            "turn.attempt.get" => {
                let aid = payload["attempt_id"].as_str().unwrap_or("");
                Ok(self
                    .attempts
                    .lock()
                    .unwrap()
                    .get(&(owner, aid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "worker_job.active.list" => {
                let kinds: Vec<&str> = payload
                    .get("task_kinds")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let jobs: Vec<Value> = self
                    .active_workers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|job| {
                        let job_owner = job.get("user_id").and_then(Value::as_i64).unwrap_or(owner);
                        let kind_ok = kinds.is_empty()
                            || job
                                .get("task_kind")
                                .and_then(Value::as_str)
                                .is_none_or(|k| kinds.contains(&k));
                        job_owner == owner && kind_ok
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(jobs))
            }
            "project.dispatch.get" => {
                let proj = payload["project_path"].as_str().unwrap_or("");
                let col = payload["collection"].as_str().unwrap_or("");
                let id = payload["id"].as_str().unwrap_or("");
                Ok(self
                    .dispatch_docs
                    .lock()
                    .unwrap()
                    .get(&(owner, proj.to_owned(), col.to_owned(), id.to_owned()))
                    .map(|(v, ver)| json!({"id": id, "value": v, "version": ver}))
                    .unwrap_or(Value::Null))
            }
            "project.dispatch.list" => {
                let proj = payload["project_path"].as_str().unwrap_or("");
                let col = payload["collection"].as_str().unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let reverse = payload
                    .get("reverse")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let mut entries: Vec<(String, Value, u64)> = self
                    .dispatch_docs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((u, p, c, id), _)| {
                        *u == owner && p == proj && c == col && id.starts_with(prefix)
                    })
                    .map(|((_, _, _, id), (v, ver))| (id.clone(), v.clone(), *ver))
                    .collect();
                if reverse {
                    entries.reverse();
                }
                let out: Vec<Value> = entries
                    .into_iter()
                    .take(limit)
                    .map(|(id, v, ver)| json!({"key": id, "value": v, "version": ver}))
                    .collect();
                Ok(Value::Array(out))
            }
            "scheduled_task.get" | "scheduler.task.get" => {
                let id = payload["task_id"].as_str().unwrap_or("");
                Ok(self
                    .scheduled_tasks
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "scheduled_task.list" | "scheduler.task.list" => {
                let rows: Vec<Value> = self
                    .scheduled_tasks
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|t| t["user_id"].as_i64() == Some(owner))
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "model_routing.get" => Ok(self
                .model_routing
                .lock()
                .unwrap()
                .get(&owner)
                .cloned()
                .unwrap_or_else(|| json!({"revision": 0, "document": {}}))),
            "credential.list" => {
                let rows: Vec<Value> = self
                    .credentials
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|c| c["owner_user_id"].as_i64() == Some(owner))
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "hybrid_index.search" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("owner_memory_v1");
                let q = payload
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                let guard = self.records.lock().unwrap();
                let mut hits = Vec::new();
                for ((rns, rkey), (val, ver)) in guard.iter() {
                    if rns != ns {
                        continue;
                    }
                    let hay = val.to_string().to_lowercase();
                    if q.is_empty() || hay.contains(&q) {
                        let doc_id = val
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or(rkey)
                            .to_owned();
                        hits.push(json!({
                            "doc_id": doc_id,
                            "key": rkey,
                            "score": 0.9,
                            "rrf_score": 0.03,
                            "bm25_score": 2.5,
                            "matched_terms": [q],
                            "record": val,
                            "version": ver,
                        }));
                    }
                }
                Ok(json!({ "mode": "bm25", "count": hits.len(), "hits": hits }))
            }
            "conversation.turn_usage" => {
                let conv_id = payload["conv_id"].as_str().unwrap_or("");
                Ok(json!({
                    "conversation_id": conv_id,
                    "turns": [{
                        "turn_id": format!("t_{conv_id}"),
                        "timestamp": 1_700_000_000_000i64,
                        "provider": "openai",
                        "model": "gpt-5",
                        "input_tokens": 100,
                        "output_tokens": 50,
                    }]
                }))
            }
            other => Err(RouteStorageError::new(
                "database_not_found",
                format!("unhandled query: {other}"),
                false,
                None,
                None,
            )),
        }
    }

    fn query_many(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        if operation == "conversation.turn_usage" {
            let batch_num = {
                let mut sizes = self.turn_usage_batch_sizes.lock().unwrap();
                sizes.push(payloads.len());
                sizes.len()
            };
            if let Some(fail_after) = *self.fail_turn_usage_after_batches.lock().unwrap() {
                if batch_num > fail_after {
                    return Err(RouteStorageError::new(
                        "deadline_elapsed",
                        "simulated tofu-db deadline_elapsed on batch",
                        true,
                        None,
                        None,
                    ));
                }
            }
        }
        payloads.iter().map(|p| self.query(operation, p)).collect()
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
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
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
                if payload.contains_key("expected_version") && cur != expected {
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
            "conversation.create" => {
                let conv_id = payload["conv_id"].as_str().unwrap_or("").to_owned();
                let mut guard = self.conversations.lock().unwrap();
                if let Some(existing) = guard.get(&(owner, conv_id.clone())) {
                    return Ok(existing.clone());
                }
                let row = json!({
                    "id": conv_id,
                    "title": payload.get("title").and_then(Value::as_str).unwrap_or(""),
                    "settings": payload.get("settings").cloned().unwrap_or_else(|| json!({})),
                    "settingsVersion": 1,
                    "rev": 1,
                    "created_at": payload.get("created_at").and_then(Value::as_i64).unwrap_or(1_700_000_000_000),
                    "updated_at": payload.get("created_at").and_then(Value::as_i64).unwrap_or(1_700_000_000_000),
                    "msg_count": 0,
                });
                guard.insert((owner, conv_id), row.clone());
                Ok(row)
            }
            "conversation.settings.update" => {
                let conv_id = payload["conv_id"].as_str().unwrap_or("").to_owned();
                let mut guard = self.conversations.lock().unwrap();
                let Some(conv) = guard.get_mut(&(owner, conv_id.clone())) else {
                    return Err(RouteStorageError::new(
                        "database_not_found",
                        "conversation not found",
                        false,
                        None,
                        None,
                    ));
                };
                if let Some(updates) = payload.get("updates").and_then(Value::as_object) {
                    if payload.get("replace").and_then(Value::as_bool) == Some(true) {
                        conv["settings"] = Value::Object(updates.clone());
                    } else if let Some(settings) =
                        conv.get_mut("settings").and_then(Value::as_object_mut)
                    {
                        for (k, v) in updates {
                            if v.is_null() {
                                settings.remove(k);
                            } else {
                                settings.insert(k.clone(), v.clone());
                            }
                        }
                    }
                } else if let Some(patch) = payload.get("settings_patch").and_then(Value::as_object)
                {
                    if let Some(settings) = conv.get_mut("settings").and_then(Value::as_object_mut)
                    {
                        for (k, v) in patch {
                            if v.is_null() {
                                settings.remove(k);
                            } else {
                                settings.insert(k.clone(), v.clone());
                            }
                        }
                    }
                } else if let Some(new_settings) = payload.get("settings") {
                    conv["settings"] = new_settings.clone();
                }
                let ver = conv["settingsVersion"].as_i64().unwrap_or(1) + 1;
                conv["settingsVersion"] = json!(ver);
                Ok(json!({
                    "applied": true,
                    "settings": conv["settings"].clone(),
                    "settingsVersion": ver,
                }))
            }
            "scheduled_task.create" | "scheduler.task.ensure" => {
                let id = payload
                    .get("id")
                    .or_else(|| payload.get("task_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut guard = self.scheduled_tasks.lock().unwrap();
                if let Some(existing) = guard.get(&id) {
                    if operation == "scheduler.task.ensure" {
                        return Ok(existing.clone());
                    }
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "scheduled task already exists",
                        false,
                        None,
                        None,
                    ));
                }
                let mut row = Value::Object(payload.clone());
                row["id"] = json!(id);
                guard.insert(id, row.clone());
                Ok(row)
            }
            "project.dispatch.commit" => {
                let proj = payload["project_path"].as_str().unwrap_or("").to_owned();
                let mut docs = self.dispatch_docs.lock().unwrap();
                let head_key = (owner, proj.clone(), "head".to_owned(), "root".to_owned());
                let cur_head_ver = docs.get(&head_key).map(|(_, v)| *v).unwrap_or(0);
                let mut ret_ver = cur_head_ver;
                if let Some(expected) = payload.get("expected_revision").and_then(Value::as_u64) {
                    if cur_head_ver != expected {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "dispatch head version conflict",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next_head_ver = cur_head_ver + 1;
                    let head_state = payload.get("head").cloned().unwrap_or_else(|| json!({}));
                    docs.insert(
                        head_key,
                        (
                            json!({
                                "format": tofu_contracts::project_dispatch::STORAGE_FORMAT,
                                "owner": owner,
                                "projectPath": proj,
                                "state": head_state,
                            }),
                            next_head_ver,
                        ),
                    );
                    ret_ver = next_head_ver;
                }
                if let Some(changes) = payload.get("changes").and_then(Value::as_array) {
                    for change in changes {
                        let col = change["collection"].as_str().unwrap_or("").to_owned();
                        let id = change["id"].as_str().unwrap_or("").to_owned();
                        let expected = change["expected_version"].as_u64().unwrap_or(0);
                        let key = (owner, proj.clone(), col, id);
                        let cur = docs.get(&key).map(|(_, v)| *v).unwrap_or(0);
                        if cur != expected {
                            return Err(RouteStorageError::new(
                                "database_conflict",
                                "dispatch doc version conflict",
                                false,
                                None,
                                None,
                            ));
                        }
                        let next = cur + 1;
                        docs.insert(key, (change["value"].clone(), next));
                        if !payload.contains_key("expected_revision") {
                            ret_ver = next;
                        }
                    }
                }
                Ok(json!({"version": ret_ver}))
            }
            "turn.create_pair" => {
                self.turn_create_pair_payloads
                    .lock()
                    .unwrap()
                    .push(Value::Object(payload.clone()));
                let conv_id = payload["conversation_id"].as_str().unwrap_or("").to_owned();
                let cmd = payload["command_id"].as_str().unwrap_or("cmd");
                let digest = &sha256_hex(cmd.as_bytes())[..12];
                let turn_id = format!("turn_{digest}");
                let attempt_id = format!("att_{digest}");
                let task_id = format!("conversation-attempt:{attempt_id}");
                let turn = json!({
                    "turnId": turn_id,
                    "conversationId": conv_id,
                    "actor": "assistant",
                    "kind": "reply",
                    "currentAttemptId": attempt_id,
                    "status": "pending",
                    "projectionRevision": 1,
                    "projection": {},
                    "createdAt": 1_700_000_000_000i64,
                    "updatedAt": 1_700_000_000_000i64,
                });
                let attempt = json!({
                    "attemptId": attempt_id,
                    "turnId": turn_id,
                    "conversationId": conv_id,
                    "taskId": task_id,
                    "status": "pending",
                    "config": payload.get("config").cloned().unwrap_or_else(|| json!({})),
                    "createdAt": 1_700_000_000_000i64,
                    "updatedAt": 1_700_000_000_000i64,
                });
                self.turns
                    .lock()
                    .unwrap()
                    .insert((owner, conv_id.clone(), turn_id.clone()), turn.clone());
                self.attempts
                    .lock()
                    .unwrap()
                    .insert((owner, attempt_id.clone()), attempt.clone());
                Ok(json!({
                    "turn": turn,
                    "attempt": attempt,
                    "aborted": false,
                }))
            }
            "credential.create" => {
                let key_id = payload
                    .get("credential_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RouteStorageError::new(
                            "database_protocol_error",
                            "credential_id is required",
                            false,
                            None,
                            None,
                        )
                    })?
                    .to_owned();
                if payload
                    .get("rate_limit_rpm")
                    .and_then(Value::as_i64)
                    .is_none()
                    || payload
                        .get("rate_limit_tpd")
                        .and_then(Value::as_i64)
                        .is_none()
                {
                    return Err(RouteStorageError::new(
                        "database_protocol_error",
                        "rate_limit_rpm and rate_limit_tpd are required",
                        false,
                        None,
                        None,
                    ));
                }
                let scopes = payload
                    .get("scopes")
                    .and_then(Value::as_array)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RouteStorageError::new(
                            "database_protocol_error",
                            "scopes must be non-empty",
                            false,
                            None,
                            None,
                        )
                    })?;
                let mut row = Value::Object(payload.clone());
                row["id"] = json!(key_id);
                row["scopes"] = Value::Array(scopes.clone());
                self.credentials.lock().unwrap().insert(key_id, row.clone());
                Ok(row)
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

struct DynamicValidator {
    static_tokens: HashMap<String, AuthContext>,
    store: Arc<TrackDStore>,
}

impl DynamicValidator {
    fn new(store: Arc<TrackDStore>) -> Arc<Self> {
        let mut static_tokens = HashMap::new();
        let all_member_scopes: BTreeSet<String> =
            ALL_SCOPES.iter().map(|s| (*s).to_owned()).collect();
        static_tokens.insert(
            "tofu_live_owner1".to_owned(),
            AuthContext {
                key_id: "key_owner1".to_owned(),
                name: "Owner 1".to_owned(),
                scopes: all_member_scopes,
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: "usr_1".to_owned(),
                tenant_id: None,
            },
        );
        let mut admin_scopes = BTreeSet::new();
        admin_scopes.insert("admin".to_owned());
        static_tokens.insert(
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
        Arc::new(Self {
            static_tokens,
            store,
        })
    }
}

impl CredentialValidator for DynamicValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        if let Some(ctx) = self.static_tokens.get(token) {
            return Ok(Some(ctx.clone()));
        }
        let hash = sha256_hex(token.as_bytes());
        let creds = self.store.credentials.lock().unwrap();
        for row in creds.values() {
            if row["secret_hash"].as_str() == Some(hash.as_str()) {
                let raw_scopes = row["scopes"].as_array().cloned().unwrap_or_default();
                let scopes = normalise_scopes(&raw_scopes);
                let tenant = row["tenant_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                return Ok(Some(AuthContext {
                    key_id: row["credential_id"]
                        .as_str()
                        .or_else(|| row["id"].as_str())
                        .unwrap_or("")
                        .to_owned(),
                    name: row["name"].as_str().unwrap_or("").to_owned(),
                    scopes,
                    rate_limit_rpm: 0,
                    rate_limit_tpd: 0,
                    via_open_mode: false,
                    owner_user_id: row["owner_user_id"].as_i64(),
                    account_user_id: row["account_user_id"].as_str().unwrap_or("").to_owned(),
                    tenant_id: tenant,
                }));
            }
        }
        Ok(None)
    }
}

struct TestHost {
    addr: SocketAddr,
    data_dir: PathBuf,
    project_root: PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    base_dir: PathBuf,
}

impl Drop for TestHost {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.base_dir);
    }
}

async fn start_host(store: Arc<TrackDStore>) -> TestHost {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let base_dir =
        std::env::temp_dir().join(format!("tofu-track-d-test-{}-{n}", std::process::id()));
    let data_dir = base_dir.join("data");
    let project_root = base_dir.join("repo");
    std::fs::create_dir_all(data_dir.join("config")).unwrap();
    std::fs::create_dir_all(&project_root).unwrap();

    let mode_provider = Arc::new(|| AuthModeState {
        mode: AuthMode::Private,
        since: 0.0,
        set_by: "test".to_owned(),
        source: "test",
    });
    let auth_gate = Arc::new(AuthGate::with_policy(
        DynamicValidator::new(store.clone()),
        AuthMode::Private,
        false,
    ));
    let routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(mode_provider)
        .with_data_dir(&data_dir)
        .with_project_root(&project_root);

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

    TestHost {
        addr,
        data_dir,
        project_root,
        shutdown: Some(tx),
        base_dir,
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
                "invalid json status={}: {e}\n{}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
        addr.port()
    );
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
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response separator");
    let head = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut hdrs = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    HttpResp {
        status,
        headers: hdrs,
        body: raw[sep + 4..].to_vec(),
    }
}

#[tokio::test]
async fn router_and_watchdog_native_provisioning_and_live_capabilities() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    // 1. Ensure Global Router natively (replaces 409 router_provisioning_unavailable stub)
    let first = send(
        host.addr,
        "POST",
        "/api/v4/router",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-router-1")],
        b"{}",
    )
    .await;
    assert_eq!(first.status, 200, "POST /api/v4/router: {}", first.text());
    let data = &first.json()["data"];
    assert_eq!(data["availability"], "available");
    let conv_id = data["conversationId"].as_str().unwrap().to_owned();
    assert!(conv_id.starts_with("coordinator-"), "conv_id={conv_id}");
    assert_eq!(
        data["capabilities"],
        json!({"assign": true, "sendMessage": true, "steerSubagent": true})
    );

    // Verify router home directory, git init, and write-once seed files exist
    let router_home = host.data_dir.join("router").join("1");
    assert!(router_home.join(".git").is_dir());
    assert!(router_home.join("HOPE_QUEUE_POLICY.json").is_file());
    assert!(router_home.join("AGENTS.md").is_file());
    assert!(router_home.join("README.md").is_file());
    assert!(router_home.join("RESOURCES.md").is_file());

    // Modify user file and re-run ensure: must be idempotent and NEVER overwrite user edits!
    std::fs::write(router_home.join("README.md"), "CUSTOM USER NOTES").unwrap();
    let second = send(
        host.addr,
        "POST",
        "/api/v4/router",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-router-2")],
        b"{}",
    )
    .await;
    assert_eq!(second.status, 200, "second ensure: {}", second.text());
    assert_eq!(second.json()["data"]["conversationId"], conv_id);
    assert_eq!(
        std::fs::read_to_string(router_home.join("README.md")).unwrap(),
        "CUSTOM USER NOTES"
    );

    // Verify default Watchdog & Portfolio review scheduler rows were ensured
    let tasks = store.scheduled_tasks.lock().unwrap().clone();
    assert!(tasks.contains_key("system-1-router-watchdog-review"));
    assert!(tasks.contains_key("system-1-router-portfolio-review"));

    // Verify GET /api/v4/router reports live capabilities
    let read = send(host.addr, "GET", "/api/v4/router", &[AUTH_OWNER], b"").await;
    assert_eq!(read.status, 200);
    assert_eq!(read.json()["data"]["capabilities"]["assign"], true);
    assert_eq!(read.json()["data"]["capabilities"]["sendMessage"], true);
    assert_eq!(read.json()["data"]["capabilities"]["steerSubagent"], true);

    // 2. Ensure Watchdog natively (replaces 409 watchdog_unavailable stub)
    let wd = send(
        host.addr,
        "POST",
        "/api/v4/router/watchdog",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-wd-1")],
        b"{}",
    )
    .await;
    assert_eq!(
        wd.status,
        200,
        "POST /api/v4/router/watchdog: {}",
        wd.text()
    );
    let wd_conv = wd.json()["data"]["conversationId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(wd_conv.starts_with("coordinator-"));
    assert_ne!(wd_conv, conv_id);
    assert!(router_home.join(".tofu-watchdog").join(".git").is_dir());

    // Idempotent retry reuses the same watchdog conversation
    let wd2 = send(
        host.addr,
        "POST",
        "/api/v4/router/watchdog",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-wd-2")],
        b"{}",
    )
    .await;
    assert_eq!(wd2.status, 200);
    assert_eq!(wd2.json()["data"]["conversationId"], wd_conv);
}

#[tokio::test]
async fn router_worker_model_accepts_xhigh_thinking_depth() {
    let store = TrackDStore::new();
    store.seed_model_routing(1, &["claude-opus", "claude-haiku", "claude-sonnet"]);
    let host = start_host(store.clone()).await;

    let ensured = send(
        host.addr,
        "POST",
        "/api/v4/router",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-wm-1")],
        b"{}",
    )
    .await;
    assert_eq!(ensured.status, 200);
    let home_path = ensured.json()["data"]["projectPath"]
        .as_str()
        .unwrap()
        .to_owned();

    let body = serde_json::to_vec(&json!({
        "path": home_path,
        "workerModel": "claude-opus",
        "fastWorkerModel": "claude-haiku",
        "reviewerModel": "claude-sonnet",
        "workerThinkingDepth": "xhigh",
    }))
    .unwrap();
    let resp = send(
        host.addr,
        "POST",
        "/api/v4/router/worker-model",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "wm-xhigh-1")],
        &body,
    )
    .await;
    assert_eq!(resp.status, 200, "worker-model xhigh: {}", resp.text());
    let data = &resp.json()["data"];
    assert_eq!(data["workerModel"], "claude-opus");
    assert_eq!(data["fastWorkerModel"], "claude-haiku");
    assert_eq!(data["reviewerModel"], "claude-sonnet");
    assert_eq!(data["workerThinkingDepth"], "xhigh");
}

#[tokio::test]
async fn router_office_returns_complete_coverage_and_real_facts() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    // Ensure router + watchdog so office has real home/watchdog bindings
    let ensured = send(
        host.addr,
        "POST",
        "/api/v4/router",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-off-1")],
        b"{}",
    )
    .await;
    assert_eq!(ensured.status, 200);
    let home_path = ensured.json()["data"]["projectPath"]
        .as_str()
        .unwrap()
        .to_owned();
    let router_conv = ensured.json()["data"]["conversationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let wd = send(
        host.addr,
        "POST",
        "/api/v4/router/watchdog",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-off-wd-1")],
        b"{}",
    )
    .await;
    assert_eq!(wd.status, 200);

    // Seed active worker job
    store.active_workers.lock().unwrap().push(json!({
        "user_id": 1,
        "task_id": "conversation-attempt:att_live_1",
        "task_kind": "conversation-attempt",
        "conversation_id": router_conv,
        "status": "running",
    }));
    // Seed pending proactive decision/question
    store.seed_record(
        "router.proactive.questions.v1",
        "1:q_ship_1",
        json!({
            "questionId": "q_ship_1",
            "status": "open",
            "question": "Approve release train?",
            "projectPath": home_path,
            "conversationId": router_conv,
            "createdAt": 1_700_000_001_000i64,
        }),
        1,
    );
    // Seed published worker deliverable/document
    store.seed_record(
        "project.worker.assignment.v1",
        "asgn_doc_1",
        json!({
            "assignment_id": "asgn_doc_1",
            "worker_conversation_id": "worker_conv_doc_1",
            "parent_conversation_id": router_conv,
            "project_path": home_path,
            "title": "Design Spec",
            "status": "completed",
            "accepted": true,
            "final_answer": "Spec published.",
            "updated_at_ms": 1_700_000_002_000i64,
        }),
        1,
    );
    // Seed open Watchdog signal
    store.seed_record(
        "watchdog.signals.v1",
        "sig:1:sig_stuck_1",
        json!({
            "signalId": "sig_stuck_1",
            "owner": 1,
            "status": "open",
            "severity": "warning",
            "kind": "stalled_worker",
            "summary": "Worker stalled for 15m",
            "projectPath": home_path,
            "updatedAt": 1_700_000_003_000i64,
        }),
        1,
    );

    let office = send(
        host.addr,
        "GET",
        "/api/v4/router/office",
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(
        office.status,
        200,
        "GET /api/v4/router/office: {}",
        office.text()
    );
    let data = &office.json()["data"];
    for section in [
        "busy",
        "reports",
        "decisions",
        "documents",
        "boards",
        "alarms",
    ] {
        assert_ne!(
            data["coverage"][section], "unsupported",
            "section {section} must not be unsupported: {data}"
        );
        assert_eq!(
            data["coverage"][section], "complete",
            "section {section} expected complete coverage: {data}"
        );
    }
    let facts = data["facts"].as_array().unwrap();
    for kind in ["busy", "decision", "document", "alarm"] {
        assert!(
            facts.iter().any(|f| f["fact"].as_str() == Some(kind)),
            "expected office fact kind '{kind}' in {facts:?}"
        );
    }
}

#[tokio::test]
async fn project_coordination_messages_accepts_contract_decision_enum() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    let project = "/tmp/track_d_mailbox_proj";
    let recipient = "conv_lead_mailbox";
    let binding_key = format!("1:{}", sha256_hex(project.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &binding_key,
        json!({
            "user_id": 1,
            "projectPath": project,
            "conversationId": recipient,
            "revision": 1,
            "availability": "available",
        }),
        1,
    );
    store.seed_conversation(
        1,
        recipient,
        json!({
            "id": recipient,
            "title": "Lead",
            "settings": {"projectPath": project},
            "rev": 1,
            "created_at": 1_700_000_000_000i64,
            "updated_at": 1_700_000_000_000i64,
        }),
    );

    let head_key = tofu_turn_lifecycle::project_domain::mailbox_binding_key(1, project, recipient);
    let messages: Vec<Value> = [
        (
            "00000000-0000-4000-8000-000000000001",
            "delivered",
            "accepted",
        ),
        (
            "00000000-0000-4000-8000-000000000002",
            "rejected",
            "rejected",
        ),
        (
            "00000000-0000-4000-8000-000000000003",
            "deferred",
            "deferred",
        ),
        (
            "00000000-0000-4000-8000-000000000004",
            "superseded",
            "conflict",
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (id, state, decision))| {
        json!({
            "id": id,
            "state": state,
            "content": format!("msg {id}"),
            "sender": "worker_1",
            "revision": (i as i64) + 1,
            "kind": "report",
            "decision": decision,
            "submittedAt": 1_700_000_000_000i64 + (i as i64),
        })
    })
    .collect();
    store.seed_record(
        "project.conversation_messages.v1",
        &head_key,
        json!({
            "binding": {"owner": 1, "project": project, "recipient": recipient},
            "revision": 4,
            "sealed": 0,
            "tickets": 0,
            "ticketBase": 1,
            "voided": [],
            "unlocated": 0,
            "messages": messages,
        }),
        1,
    );

    let enc_proj = project.replace('/', "%2F");
    let resp = send(
        host.addr,
        "GET",
        &format!(
            "/api/v4/project/coordination/messages?path={enc_proj}&conversation_id={recipient}"
        ),
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(
        resp.status,
        200,
        "GET coordination/messages: {}",
        resp.text()
    );
    let returned = resp.json()["data"]["messages"].as_array().unwrap().clone();
    assert_eq!(returned.len(), 4);
    let decisions: Vec<&str> = returned
        .iter()
        .filter_map(|m| m["decision"].as_str())
        .collect();
    assert_eq!(
        decisions,
        vec!["accepted", "rejected", "deferred", "conflict"]
    );
}

#[tokio::test]
async fn project_coordination_progress_populates_work_and_progress_evidence() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    let project = "/tmp/track_d_progress_proj";
    let coord = "conv_coord_prog";
    let binding_key = format!("1:{}", sha256_hex(project.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &binding_key,
        json!({
            "user_id": 1,
            "projectPath": project,
            "conversationId": coord,
            "revision": 1,
            "availability": "available",
        }),
        1,
    );
    store.seed_conversation(
        1,
        coord,
        json!({"id": coord, "rev": 1, "settings": {"projectPath": project}}),
    );

    let k_active = "0000000000000000000000000000000a";
    let k_unverified = "0000000000000000000000000000000b";
    let k_idle = "0000000000000000000000000000000c";
    let k_stalled = "0000000000000000000000000000000d";
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(1, project);
    store.seed_record(
        "project.coordinator.progress.v1",
        &progress_key,
        json!({
            "scope": {
                "owner": 1,
                "projectPath": project,
                "coordinatorId": coord,
                "bindingRevision": 1,
            },
            "taskKeys": [k_active, k_unverified, k_idle, k_stalled],
            "board": {
                "summary": "Build milestone",
                "revision": 3,
                "updatedAt": 1_700_000_010_000i64,
                "tasks": [
                    {"title": "Active task", "status": "in_progress"},
                    {"title": "Unverified task", "status": "in_progress"},
                    {"title": "Idle task", "status": "pending"},
                    {"title": "Stalled task", "status": "in_progress"},
                ],
            },
        }),
        1,
    );

    // Seed active worker assignment + live worker job for k_active
    store.seed_record(
        "project.worker.assignment.v1",
        "asgn_active_1",
        json!({
            "assignment_id": "asgn_active_1",
            "worker_conversation_id": "worker_conv_a",
            "parent_conversation_id": coord,
            "project_path": project,
            "request_id": "req_latest_1",
            "source_turn_id": "turn_src_1",
            "board_task_keys": [k_active],
            "task_id": "conversation-attempt:att_a",
            "status": "running",
            "updated_at_ms": 1_700_000_020_000i64,
        }),
        1,
    );
    store.active_workers.lock().unwrap().push(json!({
        "user_id": 1,
        "task_id": "conversation-attempt:att_a",
        "task_kind": "conversation-attempt",
        "conversation_id": "worker_conv_a",
        "status": "running",
    }));

    // Seed failed/ended worker assignment for k_stalled
    store.seed_record(
        "project.worker.assignment.v1",
        "asgn_ended_1",
        json!({
            "assignment_id": "asgn_ended_1",
            "worker_conversation_id": "worker_conv_d",
            "parent_conversation_id": coord,
            "project_path": project,
            "request_id": "req_latest_1",
            "source_turn_id": "turn_src_1",
            "board_task_keys": [k_stalled],
            "status": "failed",
            "updated_at_ms": 1_700_000_015_000i64,
        }),
        1,
    );

    let enc_proj = project.replace('/', "%2F");
    let resp = send(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress?path={enc_proj}"),
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(
        resp.status,
        200,
        "GET coordination/progress: {}",
        resp.text()
    );
    let data = &resp.json()["data"];

    // workEvidence populated so Coordinator UI does not say "Assignments unavailable"
    assert_eq!(data["workEvidence"]["scope"], "latest_request");
    assert_eq!(data["workEvidence"]["requestId"], "req_latest_1");
    assert_eq!(data["workEvidence"]["sourceTurnId"], "turn_src_1");
    let work_rows = data["workEvidence"]["rows"].as_array().unwrap();
    assert_eq!(work_rows.len(), 2);

    // progressEvidence rows in board order
    let pe = data["progressEvidence"].as_array().unwrap();
    assert_eq!(pe.len(), 4);
    assert_eq!(pe[0]["taskKey"], k_active);
    assert_eq!(pe[0]["phase"], "active");
    assert_eq!(pe[0]["assignmentId"], "asgn_active_1");
    assert_eq!(pe[0]["conversationId"], "worker_conv_a");
    assert_eq!(pe[0]["source"], "board_key");
    assert_eq!(pe[0]["lastEvidenceAt"], 1_700_000_020_000i64);

    assert_eq!(pe[1]["taskKey"], k_unverified);
    assert_eq!(pe[1]["phase"], "unverified");
    assert_eq!(pe[2]["taskKey"], k_idle);
    assert_eq!(pe[2]["phase"], "idle");
    assert_eq!(pe[3]["taskKey"], k_stalled);
    assert_eq!(pe[3]["phase"], "ended");

    assert_eq!(data["idleTaskKeys"], json!([k_idle]));
    assert_eq!(data["stalledTaskKeys"], json!([k_stalled]));
    assert_eq!(data["unverifiedTaskKeys"], json!([k_unverified]));
}

#[tokio::test]
async fn project_coordination_progress_classifies_pending_waits_and_dangling_decisions() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    let project = "/tmp/track_d_pending_waits_proj";
    let coord = "conv_coord_waits";
    let binding_key = format!("1:{}", sha256_hex(project.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &binding_key,
        json!({
            "user_id": 1,
            "projectPath": project,
            "conversationId": coord,
            "revision": 1,
            "availability": "available",
        }),
        1,
    );
    store.seed_conversation(
        1,
        coord,
        json!({"id": coord, "rev": 1, "settings": {"projectPath": project}}),
    );
    store.seed_record(
        "router.proactive.questions.v1",
        "1:q-live-open",
        json!({
            "owner": 1,
            "coordinatorId": coord,
            "guidanceId": "guid-live-1",
            "turnId": "turn-q-1",
            "ordinal": 4,
            "blocking": true,
            "question": "Approve canary?",
            "status": "open",
            "createdAt": 1_700_000_005_000i64,
        }),
        1,
    );

    let k_ready = "10000000000000000000000000000001";
    let k_live_q = "10000000000000000000000000000002";
    let k_dangling = "10000000000000000000000000000003";
    let k_ext = "10000000000000000000000000000004";
    let k_limit = "10000000000000000000000000000005";
    let k_zombie = "10000000000000000000000000000006";
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(1, project);
    store.seed_record(
        "project.coordinator.progress.v1",
        &progress_key,
        json!({
            "scope": {
                "owner": 1,
                "projectPath": project,
                "coordinatorId": coord,
                "bindingRevision": 1,
            },
            "taskKeys": [k_ready, k_live_q, k_dangling, k_ext, k_limit, k_zombie],
            "board": {
                "summary": "Pending transparency check",
                "revision": 2,
                "updatedAt": 1_700_000_010_000i64,
                "tasks": [
                    {"title": "Ready row", "status": "pending", "blocker": {"kind": "next_action", "action": "Dispatch suite"}},
                    {"title": "Live decision", "status": "pending", "blocker": {"kind": "needs_owner_decision", "questionId": "guid-live-1", "question": "Approve canary?"}},
                    {"title": "Dangling decision", "status": "pending", "blocker": {"kind": "needs_owner_decision", "questionId": "fabricated-2026", "question": "Ghost choice"}},
                    {"title": "GPU wait", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi"}},
                    {"title": "Hard limit", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "Old cluster", "check": "ssh", "unavailable": true, "limit": "Decommissioned"}},
                    {"title": "Zombie pending dispatch", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-ghost-1"}},
                ],
            },
        }),
        1,
    );

    let enc_proj = project.replace('/', "%2F");
    let resp = send(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress?path={enc_proj}"),
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(resp.status, 200, "GET progress: {}", resp.text());
    let data = &resp.json()["data"];

    let pe = data["progressEvidence"].as_array().unwrap();
    assert_eq!(pe.len(), 6);
    assert_eq!(pe[0]["phase"], "ready_to_dispatch");
    assert_eq!(pe[0]["waitKind"], "ready_to_dispatch");
    assert_eq!(pe[1]["phase"], "waiting");
    assert_eq!(pe[1]["waitKind"], "owner_decision");
    assert_eq!(pe[1]["questionId"], "guid-live-1");
    assert_eq!(pe[2]["phase"], "dangling_decision");
    assert_eq!(pe[2]["waitKind"], "dangling_decision");
    assert_eq!(pe[2]["questionId"], "fabricated-2026");
    assert_eq!(pe[3]["phase"], "waiting");
    assert_eq!(pe[3]["waitKind"], "external_resource");
    assert_eq!(pe[4]["phase"], "limit");
    assert_eq!(pe[4]["waitKind"], "terminal_limit");
    assert_eq!(pe[5]["phase"], "orphaned");
    assert_eq!(pe[5]["waitKind"], "orphaned_dispatch");

    assert_eq!(data["danglingDecisionTaskKeys"], json!([k_dangling]));
    assert_eq!(data["recheckableWaitTaskKeys"], json!([k_ext]));
    assert_eq!(data["terminalLimitTaskKeys"], json!([k_limit]));
    assert_eq!(data["orphanedTaskKeys"], json!([k_zombie]));
    assert_eq!(data["waitDiagnostics"]["danglingDecision"], 1);
    assert_eq!(data["waitDiagnostics"]["ownerDecision"], 1);
    assert_eq!(data["waitDiagnostics"]["externalResource"], 1);
    assert_eq!(data["waitDiagnostics"]["terminalLimit"], 1);
    assert_eq!(data["waitDiagnostics"]["orphanedDispatch"], 1);
    assert_eq!(data["waitDiagnostics"]["readyToDispatch"], 1);
    assert_eq!(data["waitDiagnostics"]["actionableReviveCount"], 4);
    assert_eq!(data["openQuestions"].as_array().unwrap().len(), 1);
    assert_eq!(data["openQuestions"][0]["guidanceId"], "guid-live-1");
}

#[tokio::test]
async fn project_coordination_progress_survives_binding_revision_advance_for_same_coordinator() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    let project = "/tmp/track_d_progress_revision_advance_proj";
    let coord = "conv_coord_rev_advance";
    let other_coord = "conv_coord_other_owner";
    let binding_key = format!("1:{}", sha256_hex(project.as_bytes()));
    // The binding record is at revision 2 while the stored head still carries
    // the bindingRevision (1) it was written under, for the same coordinator.
    store.seed_record(
        "project.coordination.binding.v1",
        &binding_key,
        json!({
            "user_id": 1,
            "projectPath": project,
            "conversationId": coord,
            "revision": 2,
            "availability": "available",
        }),
        2,
    );
    store.seed_conversation(
        1,
        coord,
        json!({"id": coord, "rev": 2, "settings": {"projectPath": project}}),
    );

    let k_ready = "20000000000000000000000000000001";
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(1, project);
    store.seed_record(
        "project.coordinator.progress.v1",
        &progress_key,
        json!({
            "scope": {
                "owner": 1,
                "projectPath": project,
                "coordinatorId": coord,
                "bindingRevision": 1,
            },
            "taskKeys": [k_ready],
            "board": {
                "summary": "Revision-advanced board",
                "revision": 2,
                "updatedAt": 1_700_000_010_000i64,
                "tasks": [{"title": "Still visible", "status": "pending"}],
            },
        }),
        1,
    );

    let enc_proj = project.replace('/', "%2F");
    let resp = send(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress?path={enc_proj}"),
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(resp.status, 200, "GET progress: {}", resp.text());
    let data = &resp.json()["data"];
    assert_eq!(data["projectPath"], json!(project));
    assert_eq!(data["conversationId"], json!(coord));
    // Response stays pinned to the live binding revision while the stored
    // head's older scope revision no longer hides the board.
    assert_eq!(data["bindingRevision"], json!(2));
    assert_eq!(data["board"]["summary"], json!("Revision-advanced board"));
    assert_eq!(data["board"]["tasks"][0]["title"], json!("Still visible"));
    assert_eq!(data["taskKeys"], json!([k_ready]));

    // Rebind to a different coordinator conversation: the old head must not
    // leak into the new coordinator's progress read.
    store.seed_record(
        "project.coordination.binding.v1",
        &binding_key,
        json!({
            "user_id": 1,
            "projectPath": project,
            "conversationId": other_coord,
            "revision": 3,
            "availability": "available",
        }),
        3,
    );
    store.seed_conversation(
        1,
        other_coord,
        json!({"id": other_coord, "rev": 3, "settings": {"projectPath": project}}),
    );
    let other_resp = send(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress?path={enc_proj}"),
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(
        other_resp.status,
        200,
        "GET progress: {}",
        other_resp.text()
    );
    let other_data = &other_resp.json()["data"];
    assert_eq!(other_data["conversationId"], json!(other_coord));
    assert_eq!(other_data["bindingRevision"], json!(3));
    assert_eq!(other_data["board"], Value::Null);

    // An unbound project still reports no board.
    let unbound_project = "/tmp/track_d_progress_unbound_proj";
    let unbound_enc = unbound_project.replace('/', "%2F");
    let unbound_resp = send(
        host.addr,
        "GET",
        &format!("/api/v4/project/coordination/progress?path={unbound_enc}"),
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(
        unbound_resp.status,
        200,
        "GET unbound progress: {}",
        unbound_resp.text()
    );
    assert_eq!(unbound_resp.json()["data"]["board"], Value::Null);
}

#[tokio::test]
async fn project_coordination_assignments_admits_project_coordinator_and_extended_fields() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    let project = "/tmp/track_d_dispatch_proj";
    let coord = "conv_coord_disp";
    let worker = "conv_worker_disp";
    let binding_key = format!("1:{}", sha256_hex(project.as_bytes()));
    store.seed_record(
        "project.coordination.binding.v1",
        &binding_key,
        json!({
            "user_id": 1,
            "projectPath": project,
            "conversationId": coord,
            "revision": 1,
            "availability": "available",
        }),
        1,
    );
    store.seed_conversation(
        1,
        coord,
        json!({"id": coord, "rev": 2, "settings": {"projectPath": project}}),
    );
    store.seed_conversation(
        1,
        worker,
        json!({"id": worker, "rev": 1, "settings": {"projectPath": project}}),
    );
    store.seed_turn(
        1,
        coord,
        "turn_coord_src",
        json!({
            "turnId": "turn_coord_src",
            "conversationId": coord,
            "currentAttemptId": "att_src_1",
            "projectionRevision": 3,
            "status": "completed",
        }),
    );

    let deadline = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64())
        + 3600.0;

    // 1. Project-mode worker assignment with delegation, attachments, acceptance, steerId, ownerDelegation, guidanceId
    let project_req = json!({
        "projectPath": project,
        "coordinatorId": coord,
        "recipientId": worker,
        "model": "claude-sonnet",
        "brief": "Implement extended assignment admission",
        "budget": {
            "maxTokens": 50_000,
            "maxModelRequests": 12,
            "deadline": deadline,
        },
        "profile": {
            "mode": "project",
            "tools": ["read_files", "edit_file"],
            "readPaths": ["src"],
            "writePaths": ["src"],
            "maxToolCalls": 30,
        },
        "delegation": {
            "policy": {"requestBudgetId": "req_budget_1"},
        },
        "attachments": [{"name": "spec.md", "path": "docs/spec.md"}],
        "acceptance": ["All route tests pass", "Zero 501 scope errors"],
        "authorizationSource": {
            "conversationId": coord,
            "turnId": "turn_coord_src",
            "projectionRevision": 3,
            "steerId": "steer_1",
            "ownerDelegation": {"id": "del_1"},
            "guidanceId": "guid_1",
        },
    });
    let resp = send(
        host.addr,
        "POST",
        "/api/v4/project/coordination/assignments",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "cmd-proj-ext-1")],
        &serde_json::to_vec(&project_req).unwrap(),
    )
    .await;
    assert_eq!(
        resp.status,
        200,
        "POST project assignment must return 200 (not 501): {}",
        resp.text()
    );
    let data = &resp.json()["data"];
    assert_eq!(data["dispatch"], "accepted");
    assert!(data["execution"]["turnId"].as_str().is_some());
    assert!(data["execution"]["attemptId"].as_str().is_some());

    // Verify worker turn was spawned with dispatch_worker: true & dispatch_mode: "conversation_executor"
    {
        let calls = store.turn_create_pair_payloads.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["dispatch_worker"], true);
        assert_eq!(calls[0]["dispatch_mode"], "conversation_executor");
        assert_eq!(calls[0]["conversation_id"], worker);
    }

    // Idempotent replay returns same assignment without spawning a duplicate turn
    let replay = send(
        host.addr,
        "POST",
        "/api/v4/project/coordination/assignments",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "cmd-proj-ext-1")],
        &serde_json::to_vec(&project_req).unwrap(),
    )
    .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.json()["data"]["assignmentId"], data["assignmentId"]);
    assert_eq!(store.turn_create_pair_payloads.lock().unwrap().len(), 1);

    // 2. Coordinator-mode assignment with coordinatorWake targeting coordinator itself
    let coord_req = json!({
        "projectPath": project,
        "coordinatorId": coord,
        "recipientId": coord,
        "model": "claude-opus",
        "brief": "Wake coordinator for milestone review",
        "budget": {
            "maxTokens": 20_000,
            "maxModelRequests": 4,
            "deadline": deadline,
        },
        "profile": {
            "mode": "coordinator",
            "tools": [],
            "readPaths": [],
            "writePaths": [],
        },
        "coordinatorWake": {"reason": "worker_settled"},
        "authorizationSource": {
            "conversationId": coord,
            "turnId": "turn_coord_src",
            "projectionRevision": 3,
        },
    });
    let wake_resp = send(
        host.addr,
        "POST",
        "/api/v4/project/coordination/assignments",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "cmd-coord-wake-1")],
        &serde_json::to_vec(&coord_req).unwrap(),
    )
    .await;
    assert_eq!(
        wake_resp.status,
        200,
        "POST coordinator wake assignment: {}",
        wake_resp.text()
    );
    assert_eq!(wake_resp.json()["data"]["dispatch"], "accepted");
    assert_eq!(store.turn_create_pair_payloads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn myday_uses_canonical_router_home_path() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    // Ensure router so canonical `data/router/1` directory & binding exist
    let ensured = send(
        host.addr,
        "POST",
        "/api/v4/router",
        &[AUTH_OWNER, JSON_CT, ("Idempotency-Key", "ensure-myday-1")],
        b"{}",
    )
    .await;
    assert_eq!(ensured.status, 200);
    let canonical_home = ensured.json()["data"]["projectPath"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        canonical_home.ends_with("/router/1"),
        "expected /router/1, got {canonical_home}"
    );
    assert!(!canonical_home.contains("router_homes"));

    let reqs = send(
        host.addr,
        "GET",
        "/api/v4/myday/requests",
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(
        reqs.status,
        200,
        "GET /api/v4/myday/requests: {}",
        reqs.text()
    );
}

#[tokio::test]
async fn oauth_usage_chunks_turn_usage_batches_and_handles_partial_deadline_elapsed() {
    let store = TrackDStore::new();
    // Seed 150 conversations (> 64 batch size)
    for i in 0..150 {
        store.seed_conversation(
            1,
            &format!("conv_usage_{i:03}"),
            json!({
                "id": format!("conv_usage_{i:03}"),
                "updated_at": 1_700_000_000_000i64 - i,
                "created_at": 1_700_000_000_000i64 - i,
                "settings": {},
            }),
        );
    }
    // Simulate deadline_elapsed on the 3rd batch (after 128 conversations scanned cleanly)
    *store.fail_turn_usage_after_batches.lock().unwrap() = Some(2);
    let host = start_host(store.clone()).await;

    let resp = send(host.addr, "GET", "/api/v4/oauth/usage", &[AUTH_OWNER], b"").await;
    assert_eq!(resp.status, 200, "GET /api/v4/oauth/usage: {}", resp.text());
    let data = &resp.json()["data"];
    assert_ne!(
        data["status"], "unavailable",
        "partial batch result should be returned: {data}"
    );
    assert_eq!(data["conversationsScanned"], 128);

    let batches = store.turn_usage_batch_sizes.lock().unwrap().clone();
    assert_eq!(
        batches,
        vec![64, 64, 22],
        "must chunk into fixed <=64 batches"
    );
}

#[tokio::test]
async fn health_mobile_apk_qr_token_and_remote_access_mobile_link() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    // Seed local APK + gradle versionName inside test project_root
    let apk_dir = host
        .project_root
        .join("android/app/build/outputs/apk/release");
    std::fs::create_dir_all(&apk_dir).unwrap();
    for invalid in [&b""[..], b"<html>bad gateway</html>"] {
        std::fs::write(apk_dir.join("app-release.apk"), invalid).unwrap();
        let health = send(host.addr, "GET", "/api/health", &[], b"").await.json();
        assert!(health["mobile_client_url"].is_null());
        assert!(health["mobile_client_version"].is_null());
        let result = send(
            host.addr,
            "GET",
            "/api/v4/mobile/android/link",
            &[AUTH_OWNER],
            b"",
        )
        .await
        .json();
        assert_eq!(result["data"]["available"], false);
        assert_eq!(result["data"]["tokenEmbedded"], false);
        assert!(result["data"]["qr"].is_null());
        let page = send(
            host.addr,
            "GET",
            "/api/v4/mobile/android",
            &[AUTH_OWNER],
            b"",
        )
        .await;
        assert!(!page.text().contains("mobile/android/link"));
        let apk = send(
            host.addr,
            "GET",
            "/api/v4/mobile/android/apk",
            &[AUTH_OWNER],
            b"",
        )
        .await;
        assert_eq!(apk.status, 404);
    }
    let apk_bytes = b"PK\x03\x04FAKE_TOFU_ANDROID_APK_BYTES";
    std::fs::write(apk_dir.join("app-release.apk"), apk_bytes).unwrap();
    std::fs::write(
        host.project_root.join("android/app/build.gradle.kts"),
        "android {\n    defaultConfig {\n        versionName = \"0.1.99\"\n    }\n}\n",
    )
    .unwrap();

    // 1. GET /api/health exposes bootProfile.booted_at + mobile_client_url + mobile_client_version
    let health = send(host.addr, "GET", "/api/health", &[], b"").await;
    assert_eq!(health.status, 200, "GET /api/health: {}", health.text());
    let hj = health.json();
    assert!(hj["bootProfile"]["booted_at"]
        .as_f64()
        .is_some_and(|t| t > 1_600_000_000.0));
    assert_eq!(hj["mobile_client_url"], "/api/v4/mobile/android");
    assert_eq!(hj["mobile_client_version"], "0.1.99");

    // 2. GET /api/v4/mobile/android/link embeds a narrowly scoped ephemeral download token
    let link_resp = send(
        host.addr,
        "GET",
        "/api/v4/mobile/android/link",
        &[AUTH_OWNER],
        b"",
    )
    .await;
    assert_eq!(link_resp.status, 200, "android/link: {}", link_resp.text());
    assert_eq!(
        link_resp.headers.get("referrer-policy").map(String::as_str),
        Some("no-referrer")
    );
    assert!(link_resp
        .headers
        .get("cache-control")
        .is_some_and(|v| v.contains("no-store")));
    let ld = &link_resp.json()["data"];
    assert_eq!(ld["available"], true);
    assert_eq!(ld["tokenEmbedded"], true);
    let url = ld["url"].as_str().unwrap();
    let token = url
        .split_once("?token=")
        .map(|(_, tok)| tok)
        .expect("embedded ?token= query param");
    assert!(token.starts_with("tofu_live_"));

    // 3. Unauthenticated phone scanning the QR downloads the APK with 200 OK (NOT 401!)
    let apk_resp = send(
        host.addr,
        "GET",
        &format!("/api/v4/mobile/android/apk?token={token}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        apk_resp.status,
        200,
        "APK download via QR token: {}",
        apk_resp.text()
    );
    assert_eq!(apk_resp.body, apk_bytes);

    // 4. Same ephemeral download token MUST be refused (403) on scoped API routes
    let scoped = send(
        host.addr,
        "GET",
        &format!("/api/v4/conversations?token={token}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        scoped.status, 403,
        "APK download token must not access scoped APIs"
    );

    // 5. POST /api/v4/resources/remote-access/mobile-link accepts explicit configured Tailscale URL
    let cfg_resp = send(
        host.addr,
        "PUT",
        "/api/v4/resources/remote-access/config",
        &[AUTH_ADMIN, JSON_CT],
        br#"{"provider":"tailscale","custom_public_url":"http://my-mac.tailnet.ts.net:15000"}"#,
    )
    .await;
    assert_eq!(
        cfg_resp.status,
        200,
        "PUT remote-access/config: {}",
        cfg_resp.text()
    );
    let mobile_link = send(
        host.addr,
        "POST",
        "/api/v4/resources/remote-access/mobile-link",
        &[AUTH_ADMIN, JSON_CT],
        br#"{"url":"http://my-mac.tailnet.ts.net:15000","label":"Pixel","ttl_days":7}"#,
    )
    .await;
    assert_eq!(
        mobile_link.status,
        201,
        "POST remote-access/mobile-link: {}",
        mobile_link.text()
    );
    let mld = &mobile_link.json()["data"];
    assert_eq!(mld["url"], "http://my-mac.tailnet.ts.net:15000");
    assert!(mld["login_url"]
        .as_str()
        .unwrap()
        .starts_with("http://my-mac.tailnet.ts.net:15000/?token=tofu_admin_"));
}

#[tokio::test]
async fn memory_search_and_3x_promote_to_skill_work_rule_and_project_rule() {
    let store = TrackDStore::new();
    let host = start_host(store.clone()).await;

    // 1. Seed a memory with recurrence_count = 2 (below 3x graduation gate) and one with 3.
    store.records.lock().unwrap().insert(
        ("owner_memory_v1".to_owned(), "1:mem-low".to_owned()),
        (
            json!({
                "id": "mem-low",
                "owner_user_id": 1,
                "name": "Early Pattern",
                "description": "Seen twice",
                "body": "Run cargo fmt before landing",
                "scope": "global",
                "tags": ["rust"],
                "enabled": true,
                "status": "active",
                "recurrence_count": 2,
            }),
            1,
        ),
    );
    store.records.lock().unwrap().insert(
        ("owner_memory_v1".to_owned(), "1:mem-grad".to_owned()),
        (
            json!({
                "id": "mem-grad",
                "owner_user_id": 1,
                "name": "Isolated Worktree Landing",
                "description": "Always use tofu-project-cli land",
                "body": "Never reset shared checkout; verify in isolated worktree then land.",
                "scope": "global",
                "tags": ["git", "workflow"],
                "enabled": true,
                "status": "active",
                "recurrence_count": 3,
                "graduation_proposal": "Recurred 3x",
            }),
            1,
        ),
    );

    // 2. GET /api/v4/memory/search with empty query returns clean 200.
    let empty_search = send(
        host.addr,
        "GET",
        "/api/v4/memory/search",
        &[AUTH_ADMIN],
        b"",
    )
    .await;
    assert_eq!(
        empty_search.status,
        200,
        "empty search: {}",
        empty_search.text()
    );
    assert_eq!(empty_search.json()["data"]["count"], 0);

    // 2b. GET /api/v4/memory/search?q=worktree returns matching memory via hybrid_index.search.
    let hit_search = send(
        host.addr,
        "GET",
        "/api/v4/memory/search?q=worktree",
        &[AUTH_ADMIN],
        b"",
    )
    .await;
    assert_eq!(hit_search.status, 200, "hit search: {}", hit_search.text());
    assert_eq!(hit_search.json()["data"]["count"], 1);
    assert_eq!(hit_search.json()["data"]["memories"][0]["id"], "mem-grad");

    // 3. POST promote with invalid target -> 400.
    let bad_target = send(
        host.addr,
        "POST",
        "/api/v4/memory/mem-grad/promote",
        &[AUTH_ADMIN, JSON_CT],
        br#"{"target":"invalid"}"#,
    )
    .await;
    assert_eq!(bad_target.status, 400);

    // 4. POST promote on recurrence_count=2 without force -> 409 Conflict.
    let too_early = send(
        host.addr,
        "POST",
        "/api/v4/memory/mem-low/promote",
        &[AUTH_ADMIN, JSON_CT],
        br#"{"target":"skill"}"#,
    )
    .await;
    assert_eq!(
        too_early.status,
        409,
        "expected 409 below 3x: {}",
        too_early.text()
    );

    // 5. POST promote on recurrence_count=3 -> skill (writes SKILL.md).
    let promo_skill = send(
        host.addr,
        "POST",
        "/api/v4/memory/mem-grad/promote",
        &[AUTH_ADMIN, JSON_CT],
        br#"{"target":"skill"}"#,
    )
    .await;
    assert_eq!(
        promo_skill.status,
        200,
        "promote skill: {}",
        promo_skill.text()
    );
    let skill_path = promo_skill.json()["data"]["artifact"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let skill_md = std::fs::read_to_string(&skill_path).expect("SKILL.md written");
    assert!(skill_md.contains("Isolated Worktree Landing"));
    assert!(skill_md.contains("tofu-project-cli land"));

    // 6. POST promote -> work_rule (writes durable My Context work_rule).
    let promo_rule = send(
        host.addr,
        "POST",
        "/api/v4/memory/mem-grad/promote",
        &[AUTH_ADMIN, JSON_CT],
        br#"{"target":"work_rule"}"#,
    )
    .await;
    assert_eq!(
        promo_rule.status,
        200,
        "promote work_rule: {}",
        promo_rule.text()
    );
    assert_eq!(promo_rule.json()["data"]["artifact"]["kind"], "work_rule");
    assert_eq!(
        promo_rule.json()["data"]["artifact"]["item"]["type"],
        "work_rule"
    );

    // 7. POST promote -> project_rule (writes .tofu/memory/RULES.md).
    let proj_dir = tempfile::tempdir().unwrap();
    let promo_proj = send(
        host.addr,
        "POST",
        "/api/v4/memory/mem-grad/promote",
        &[AUTH_ADMIN, JSON_CT],
        &serde_json::to_vec(&json!({
            "target": "project_rule",
            "project_path": proj_dir.path().to_string_lossy(),
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(
        promo_proj.status,
        200,
        "promote project_rule: {}",
        promo_proj.text()
    );
    assert!(proj_dir.path().join(".tofu/memory/RULES.md").is_file());
}
