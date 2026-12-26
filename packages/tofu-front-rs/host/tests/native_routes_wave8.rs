//! Indexed route registration and integration tests for the Rust front host.
//! Domain tests exercise streaming uploads, LLM/SSE, paper pipelines, external
//! services, conditional routes, and standalone zero-upstream behavior.

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[path = "support/strict_storage.rs"]
mod strict_storage;

static UPDATE_APPLY_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct Wave8MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    task_results: Mutex<HashMap<String, Value>>,
    task_events: Mutex<HashMap<String, Vec<Value>>>,
    knowledge_docs: Mutex<HashMap<(i64, String), Value>>,
    knowledge_by_digest: Mutex<HashMap<(i64, String), String>>,
    model_routing_doc: Mutex<Option<Value>>,
    artifacts: Mutex<HashMap<(i64, String), Value>>,
    oauth_tokens: Mutex<HashMap<(i64, String), Value>>,
    allow_census_fallback: bool,
}

impl Wave8MockStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn new_for_census() -> Arc<Self> {
        Arc::new(Self {
            allow_census_fallback: true,
            ..Self::default()
        })
    }

    fn set_mock_provider(&self, base_url: &str) {
        let doc = json!({
            "providers": [
                { "provider_id": "mock-openai", "protocol": "openai", "base_url": base_url }
            ],
            "connections": [
                { "connection_id": "conn-1", "provider_id": "mock-openai", "protocol": "openai", "base_url": base_url }
            ],
            "credentials": [],
            "offerings": [
                {
                    "offering_id": "off-chat",
                    "model_id": "mock-gpt",
                    "wire_model": "mock-gpt",
                    "provider_id": "mock-openai",
                    "connection_id": "conn-1",
                    "enabled": true,
                    "capabilities": ["chat"]
                },
                {
                    "offering_id": "off-img",
                    "model_id": "mock-img",
                    "wire_model": "mock-img",
                    "provider_id": "mock-openai",
                    "connection_id": "conn-1",
                    "enabled": true,
                    "capabilities": ["image_gen"]
                },
                {
                    "offering_id": "off-stt",
                    "model_id": "mock-whisper",
                    "wire_model": "mock-whisper",
                    "provider_id": "mock-openai",
                    "connection_id": "conn-1",
                    "enabled": true,
                    "capabilities": ["transcription"]
                },
                {
                    "offering_id": "off-emb",
                    "model_id": "mock-embed",
                    "wire_model": "mock-embed",
                    "provider_id": "mock-openai",
                    "connection_id": "conn-1",
                    "enabled": true,
                    "capabilities": ["embedding"]
                }
            ],
            "deployments": []
        });
        *self.model_routing_doc.lock().unwrap() = Some(doc);
    }

    fn seed_artifact(&self, owner: i64, id: &str, title: &str, kind: &str, content: &str) {
        self.artifacts.lock().unwrap().insert(
            (owner, id.to_owned()),
            json!({
                "id": id,
                "title": title,
                "source": "inline_fence",
                "format": kind,
                "conv_id": "wave8-artifact-conversation",
                "content": content,
            }),
        );
    }
}

impl ApiStoragePort for Wave8MockStore {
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
            .unwrap_or(1);
        match operation {
            "record.get" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let guard = self.records.lock().unwrap();
                match guard.get(&(ns.to_owned(), key.to_owned())) {
                    Some((v, ver)) => Ok(json!({ "value": v, "version": ver })),
                    None => Ok(Value::Null),
                }
            }
            "hybrid_index.search" => Ok(json!({ "mode": "bm25", "count": 0, "hits": [] })),
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let guard = self.records.lock().unwrap();
                let mut items = Vec::new();
                for ((rns, rkey), (val, ver)) in guard.iter() {
                    if rns == ns && rkey.starts_with(prefix) {
                        items.push(json!({ "key": rkey, "value": val, "version": ver }));
                    }
                }
                Ok(Value::Array(items))
            }
            "paper.library.get" => {
                let id = payload["id"].as_str().expect("paper library ID");
                let key = ("paper-library-fixture".to_owned(), format!("{owner}:{id}"));
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map_or(Value::Null, |(value, _)| value.clone()))
            }
            "paper.report.reopen" => {
                let hash = payload["paper_hash"].as_str().unwrap_or("");
                let lang = payload["preferred_lang"].as_str().unwrap_or("");
                let key = (
                    "paper-report-fixture".to_owned(),
                    format!("{owner}:{hash}:{lang}"),
                );
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map_or(Value::Null, |(value, _)| value.clone()))
            }
            "model_routing.get" => {
                let guard = self.model_routing_doc.lock().unwrap();
                match guard.as_ref() {
                    Some(doc) => Ok(json!({ "document": doc, "revision": 1 })),
                    None => Ok(Value::Null),
                }
            }
            "model_routing.secret.get" | "tenant_user.get" => Ok(Value::Null),
            "task_results.abort_requested" => {
                let tid = payload["task_id"].as_str().expect("task ID");
                let records = self.task_results.lock().unwrap();
                let requested = records.get(tid).is_some_and(|record| {
                    record["user_id"] == owner
                        && record["abort_requested_at"]
                            .as_u64()
                            .is_some_and(|at| at > 0)
                });
                Ok(json!({"requested": requested}))
            }
            "task_results.replay_get" => {
                let tid = payload["key"].as_str().unwrap_or("");
                let guard = self.task_results.lock().unwrap();
                Ok(guard
                    .get(tid)
                    .filter(|row| row["user_id"] == owner)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "event.bounds" => {
                let tid = payload["task_id"].as_str().unwrap_or("");
                let guard = self.task_events.lock().unwrap();
                let count = guard.get(tid).map_or(0, Vec::len);
                Ok(json!({"retained_count":count, "base_cursor":1, "next_cursor":count + 1}))
            }
            "event.list" => {
                let tid = payload["task_id"].as_str().unwrap_or("");
                let after = payload
                    .get("after_sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let guard = self.task_events.lock().unwrap();
                let items: Vec<Value> = guard
                    .get(tid)
                    .into_iter()
                    .flatten()
                    .filter(|row| row["sequence"].as_i64().unwrap_or(-1) > after)
                    .cloned()
                    .collect();
                Ok(Value::Array(items))
            }
            "knowledge.document.find_digest" => {
                let sha = payload.get("sha256").and_then(Value::as_str).unwrap_or("");
                let by_dig = self.knowledge_by_digest.lock().unwrap();
                if let Some(doc_id) = by_dig.get(&(owner, sha.to_owned())) {
                    let docs = self.knowledge_docs.lock().unwrap();
                    if let Some(doc) = docs.get(&(owner, doc_id.clone())) {
                        return Ok(doc.clone());
                    }
                }
                Ok(Value::Null)
            }
            "knowledge.document.metadata" | "knowledge.document.get" => {
                let id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let docs = self.knowledge_docs.lock().unwrap();
                Ok(docs
                    .get(&(owner, id.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "artifact.get" => {
                let id = payload
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let arts = self.artifacts.lock().unwrap();
                let Some(mut artifact) = arts.get(&(owner, id.to_owned())).cloned() else {
                    return Ok(Value::Null);
                };
                if payload.get("include_content").and_then(Value::as_bool) != Some(true) {
                    artifact.as_object_mut().unwrap().remove("content");
                }
                Ok(artifact)
            }
            "project.dispatch.get" if payload["collection"] == "head" => Ok(Value::Null),
            "conversation.get" => {
                if owner == 1 && payload["conv_id"] == "wave8-artifact-conversation" {
                    Ok(json!({"id": "wave8-artifact-conversation"}))
                } else {
                    Ok(Value::Null)
                }
            }
            "oauth_token.list" => {
                let guard = self.oauth_tokens.lock().unwrap();
                let list: Vec<Value> = guard
                    .iter()
                    .filter(|((o, _), _)| *o == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(Value::Array(list))
            }
            "worker_job.active.list" | "daily_report.list" => Ok(json!([])),
            "conversation.list" => Ok(json!({
                "items": [],
                "total_count": 0,
                "has_more": false,
                "next_before": null,
                "next_before_id": null
            })),
            "billing.wallet.get" => Ok(json!({
                "user_id": "1",
                "balance_micro": 5000,
                "currency": "USD",
                "low_balance_alert_micro": 0,
                "updated_at": 0
            })),
            "billing.ledger.list" => Ok(json!([])),
            "billing.payment.list" => Ok(json!([])),
            "billing.redeem_codes.list" => Ok(json!([])),
            "system.health" => Ok(json!({ "ready": true })),
            "system.metrics" => Ok(json!({})),
            "system.schema_version" => Ok(json!({ "version": 71 })),
            "tenant_user.list" => Ok(json!([])),
            "tenant.user.list" => Ok(json!([])),
            "tenant.user.get" => Ok(Value::Null),
            "credential.list" => Ok(json!([])),
            "credential.get" => Ok(Value::Null),
            "credential.exists" => Ok(json!({ "exists": false })),
            "provider.list" => Ok(json!([])),
            "model_routing.secret.list" => Ok(json!([])),
            "orchestration.definition.list" => Ok(json!([])),
            "orchestration.run.list" => Ok(json!([])),
            "research.directions.list" => Ok(json!([])),
            "scheduler.task.list" => Ok(json!([])),
            "scheduler.task.get" => Ok(Value::Null),
            "timer.get" => Ok(Value::Null),
            "timer.active.count" => Ok(json!(0)),
            "timer.history" => Ok(json!(false)),
            "turn.timing_trace.get" => Ok(Value::Null),
            "swarm.session.get" => Ok(Value::Null),
            "artifact.library" => Ok(json!([])),
            "artifact.versions" => Ok(json!([])),
            "queue.list" => Ok(json!([])),
            "compaction_archive.list" => Ok(json!([])),
            "compaction_archive.get" => Ok(Value::Null),
            "conversation.activity_dates" => Ok(json!([])),
            "conversation.diagnostic" => Ok(Value::Null),
            "knowledge.catalog" => Ok(json!([])),
            "knowledge.enrichment.activity" => Ok(json!([])),
            "knowledge.asset.get" => Ok(Value::Null),
            "knowledge.document.content" => Ok(Value::Null),
            "desktop.egress_agent.get" => Ok(Value::Null),
            "paper.library.list" => Ok(json!([])),
            "paper.library.summaries" => Ok(json!([])),
            "paper.library.reader" => Ok(Value::Null),
            "project.recent.list" => Ok(json!([])),
            "turn.sync.snapshot" => Ok(json!({
                "syncSequence": 0,
                "authorityEpoch": "0000000000000000",
                "headDigest": null,
                "turns": []
            })),
            "task_results.cost_experiment_scan" => Ok(json!({
                "records": [],
                "scanned": 0,
                "invalid": 0,
                "capped": false,
                "next_query": null
            })),
            "log_aggregate.query" => Ok(json!({ "rows": [], "total": 0 })),
            "turn.get"
            | "attempt.get"
            | "turn.attempt.get"
            | "task_result.get"
            | "orch_run.get"
            | "orchestration.run.get"
            | "orchestration.definition.get"
            | "paper.document.get"
            | "paper.podcast.get"
            | "daily_report.get" => Ok(Value::Null),
            other if self.allow_census_fallback => Ok(strict_storage::known_query_fallback(other)),
            other => panic!(
                "Wave8MockStore strict mode: unexpected storage query {other:?} (payload={payload:?}); \
                 handle explicitly in mock or use Wave8MockStore::new_for_census() only for full-index census audits"
            ),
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
            .unwrap_or(1);
        match operation {
            "credential.create" => Ok(json!({"id":payload["credential_id"]})),
            "paper.library.put" => {
                let id = payload["id"].as_str().expect("paper library ID");
                let read_json = |field: &str| {
                    serde_json::from_str::<Value>(payload[field].as_str().expect(field))
                        .expect(field)
                };
                let row = json!({
                    "id": id,
                    "title": payload["title"],
                    "paperHash": payload["paper_hash"],
                    "arxivId": payload["arxiv_id"],
                    "pdfFilename": payload["pdf_filename"],
                    "parsedText": payload["parsed_text"],
                    "pageCount": payload["page_count"],
                    "folderId": payload["folder_id"],
                    "createdAt": payload["created_at"],
                    "images": read_json("images"),
                    "qaHistory": read_json("qa_history"),
                    "babelCache": read_json("babel_cache"),
                });
                let key = ("paper-library-fixture".to_owned(), format!("{owner}:{id}"));
                self.records.lock().unwrap().insert(key, (row, 1));
                Ok(json!({"saved": true, "id": id}))
            }
            "timer.cancel" => Ok(json!({"changed": false})),
            "record.put" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ns == tofu_contracts::desktop_pairing::RECORDS
                    && payload.contains_key(tofu_contracts::desktop_pairing::DETACH)
                {
                    return Ok(json!({ "revoked": false }));
                }
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut guard = self.records.lock().unwrap();
                let next_ver = guard
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map_or(1, |(_, v)| v + 1);
                guard.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                Ok(json!({ "key": key, "version": next_ver }))
            }
            "record.delete" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                self.records
                    .lock()
                    .unwrap()
                    .remove(&(ns.to_owned(), key.to_owned()));
                Ok(json!({ "deleted": true }))
            }
            "task_results.checkpoint" => {
                let tid = payload["key"].as_str().expect("task key").to_owned();
                let version = payload["expected_version"]
                    .as_u64()
                    .expect("checkpoint version");
                assert_eq!(payload["value"]["task_id"], tid);
                assert_eq!(payload["value"]["user_id"], owner);
                assert_eq!(
                    payload["guard_contract"],
                    "tofu.task-results.checkpoint.guard/v1"
                );
                let event = &payload["headless_event"];
                assert_eq!(event["taskId"], tid);
                let mut records = self.task_results.lock().unwrap();
                let actual = records
                    .get(&tid)
                    .and_then(|record| record["version"].as_u64())
                    .unwrap_or(0);
                assert_eq!(actual, version);
                let mut events = self.task_events.lock().unwrap();
                let list = events.entry(tid.clone()).or_default();
                assert_eq!(event["seq"], list.len() + 1);
                list.push(json!({"sequence":event["seq"], "event":event}));
                let mut record = payload["value"].clone();
                record["version"] = json!(version + 1);
                records.insert(tid.clone(), record);
                Ok(json!({"owned":true, "key":tid, "version":version + 1}))
            }
            "task_results.delete" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                self.task_results.lock().unwrap().remove(tid);
                Ok(json!({ "deleted": true }))
            }
            "event.append" => {
                let tid = payload["task_id"].as_str().expect("task id").to_owned();
                let seq = payload["sequence"].as_u64().expect("event sequence");
                let mut guard = self.task_events.lock().unwrap();
                let list = guard.entry(tid.clone()).or_default();
                assert_eq!(seq, list.len() as u64 + 1);
                assert_eq!(payload["event"]["seq"], seq);
                list.push(json!({"sequence":seq, "event":payload["event"]}));
                Ok(json!({"inserted":true, "task_id":tid, "sequence":seq}))
            }
            "knowledge.document.create" => {
                let doc_id = payload
                    .get("document_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let doc = payload
                    .get("document")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let sha = doc
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut by_dig = self.knowledge_by_digest.lock().unwrap();
                if let Some(existing_id) = by_dig.get(&(owner, sha.clone())) {
                    let docs = self.knowledge_docs.lock().unwrap();
                    let existing = docs
                        .get(&(owner, existing_id.clone()))
                        .cloned()
                        .unwrap_or(doc);
                    return Ok(json!({ "inserted": false, "document": existing }));
                }
                by_dig.insert((owner, sha), doc_id.clone());
                self.knowledge_docs
                    .lock()
                    .unwrap()
                    .insert((owner, doc_id), doc.clone());
                Ok(json!({ "inserted": true, "document": doc }))
            }
            "oauth_token.put" => {
                let prov = payload
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.oauth_tokens
                    .lock()
                    .unwrap()
                    .insert((owner, prov), Value::Object(payload.clone()));
                Ok(json!({ "ok": true }))
            }
            "oauth_token.delete" => {
                let prov = payload
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.oauth_tokens
                    .lock()
                    .unwrap()
                    .remove(&(owner, prov.to_owned()));
                Ok(json!({ "deleted": true }))
            }
            "system.backup" => Ok(json!({ "ok": true, "path": payload.get("destination_dir") })),
            "system.reclaim" => Ok(json!({ "ok": true })),
            "conversation.delete"
            | "conversation.restore"
            | "conversation.settings.update"
            | "turn.queue.cancel"
            | "turn.branch.delete"
            | "credential.revoke"
            | "desktop.egress_agent.set"
            | "paper.library.delete"
            | "paper.note.delete"
            | "paper.podcast.upsert"
            | "project.recent.clear"
            | "scheduler.task.delete"
            | "scheduler.task.update"
            | "scheduler.poll.log" => Ok(json!({ "ok": true })),
            other if self.allow_census_fallback => {
                Ok(strict_storage::known_command_fallback(other))
            }
            other => panic!(
                "Wave8MockStore strict mode: unexpected storage command {other:?} (payload={payload:?}); \
                 handle explicitly in mock or use Wave8MockStore::new_for_census() only for full-index census audits"
            ),
        }
    }
}

struct MapValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for MapValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

#[test]
fn event_fixture_accepts_an_omitted_after_sequence() {
    let store = Wave8MockStore::new();
    let events = vec![json!({"sequence":1,"event":{"type":"done"}})];
    store
        .task_events
        .lock()
        .unwrap()
        .insert("task".into(), events.clone());
    let mut payload = Map::from_iter([("task_id".to_owned(), json!("task"))]);
    assert_eq!(store.query("event.list", &payload).unwrap(), json!(events));
    payload.insert("after_sequence".to_owned(), json!(1));
    assert_eq!(store.query("event.list", &payload).unwrap(), json!([]));
}

fn make_principal(user_id: i64, key_id: &str, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: key_id.to_owned(),
        name: format!("user-{user_id}"),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(user_id),
        account_user_id: user_id.to_string(),
        tenant_id: Some("default".to_owned()),
    }
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_temp_dir(tag: &str) -> TempDirGuard {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("tofu-w8-test-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDirGuard(dir)
}

fn init_isolated_git_project(root: &std::path::Path, bare_origin: &std::path::Path) {
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args([
                "-c",
                "user.name=Wave8 Fixture",
                "-c",
                "user.email=wave8@example.test",
            ])
            .args(args)
            .output()
            .expect("spawn git fixture");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    std::fs::create_dir_all(bare_origin).unwrap();
    run_git(bare_origin, &["init", "--bare"]);
    std::fs::create_dir_all(root).unwrap();
    run_git(root, &["init", "-b", "main"]);
    std::fs::write(root.join("VERSION"), "0.0.0-wave8\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "fixture"]);
    let origin_str = bare_origin.to_string_lossy().into_owned();
    run_git(root, &["remote", "add", "origin", &origin_str]);
    run_git(root, &["push", "-u", "origin", "main"]);
}

fn fill_path_params(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let param = &rest[start + 1..start + end];
        if param.starts_with("int:") {
            if param.contains("year") {
                out.push_str("2026");
            } else if param.contains("month") {
                out.push_str("12");
            } else {
                out.push('1');
            }
        } else if param.contains("date") {
            out.push_str("2026-12-02");
        } else if param.contains("domain") {
            out.push_str("example.com");
        } else if param.contains("filename") || param.contains("name") {
            out.push_str("sample.pdf");
        } else {
            out.push_str("test-id-1");
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

async fn send_http_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        for chunk in body.chunks(32 * 1024) {
            stream.write_all(chunk).await.unwrap();
        }
    }
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response delimiter");
    let hdr_str = String::from_utf8_lossy(&buf[..split]);
    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let raw_body = &buf[split + 4..];
    let decoded = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    (status, headers, decoded)
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let len_str = String::from_utf8_lossy(&data[..pos]);
        let size =
            usize::from_str_radix(len_str.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        let take = size.min(data.len());
        out.extend_from_slice(&data[..take]);
        data = &data[take..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    out
}

/// Minimal valid 1x1 PNG bytes for mock image generation & upload tests.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0xd7, 0x63, 0xf8, 0xcf, 0xc0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];

const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR412P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";

const SAMPLE_PDF: &[u8] =
    b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n4 0 obj << /Length 44 >> stream\nBT (Attention Is All You Need Wave8 Test) Tj ET\nendstream endobj\n%%EOF\n";

#[derive(Default)]
struct ChatExchange {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicUsize,
    request: Mutex<Option<Value>>,
}

async fn spawn_mock_external_http_server(
    chat_reply: &'static str,
    exchange: Option<Arc<ChatExchange>>,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let exchange = exchange.clone();
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 64 * 1024];
                let n = s.read(&mut req_buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body_part = req_text.split("\r\n\r\n").nth(1).unwrap_or("");

                if target == "/responses" {
                    let length = req_text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    let mut body = body_part.as_bytes().to_vec();
                    if body.len() < length {
                        let offset = body.len();
                        body.resize(length, 0);
                        s.read_exact(&mut body[offset..]).await.unwrap();
                    }
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["model"], "mock-gpt");
                    assert_eq!(body["store"], false);
                    assert_eq!(body["stream"], false);
                    assert_eq!(body["max_output_tokens"], 2048);
                    assert!(body.get("messages").is_none());
                    assert_eq!(body["input"][0]["role"], "developer");
                    assert!(body["input"][1]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("Publish the release"));
                    if let Some(exchange) = exchange.as_ref() {
                        let previous = exchange.calls.fetch_add(1, Ordering::SeqCst);
                        if previous == 0 {
                            exchange.started.notify_one();
                            exchange.release.notified().await;
                        }
                    }
                    let incomplete = chat_reply == "No structured suggestions";
                    let (status, text) = if incomplete {
                        (
                            "incomplete",
                            r#"{"items":[{"text":"Do not publish partial output"}]}"#,
                        )
                    } else {
                        ("completed", chat_reply)
                    };
                    let response = json!({"id":"resp-mock-1", "model":"mock-gpt", "status":status, "output":[
                        {"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":text}]}
                    ]}).to_string();
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len());
                    s.write_all(response.as_bytes()).await.unwrap();
                } else if target.starts_with("/chat/completions") {
                    if let Some(exchange) = exchange.as_ref() {
                        let length = req_text
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        let mut body = body_part.as_bytes().to_vec();
                        if body.len() < length {
                            let offset = body.len();
                            body.resize(length, 0);
                            s.read_exact(&mut body[offset..]).await.unwrap();
                        }
                        *exchange.request.lock().unwrap() =
                            Some(serde_json::from_slice(&body).unwrap());
                        let previous = exchange.calls.fetch_add(1, Ordering::SeqCst);
                        if previous == 0 {
                            exchange.started.notify_one();
                            exchange.release.notified().await;
                        }
                    }
                    if body_part.contains("\"stream\":true") {
                        let sse = concat!(
                            "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Wave8!\"},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                            sse.len()
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    } else {
                        let json_body = json!({
                            "id": "cmpl-mock-1",
                            "object": "chat.completion",
                            "created": 1700000000,
                            "model": "mock-gpt",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": chat_reply },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                            json_body.len()
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    }
                } else if target.starts_with("/images/generations") {
                    let json_body = json!({
                        "created": 1700000000,
                        "data": [{ "b64_json": TINY_PNG_B64, "revised_prompt": "a tofu cube" }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if target.starts_with("/audio/transcriptions") {
                    let json_body =
                        json!({ "text": "hello wave eight voice", "duration": 1.25 }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if target.starts_with("/embeddings") {
                    let json_body = json!({
                        "object": "list",
                        "data": [{ "object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3] }],
                        "model": "mock-embed",
                        "usage": { "prompt_tokens": 3, "total_tokens": 3 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if target.starts_with("/arxiv/api") {
                    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>http://arxiv.org/abs/2303.08774v1</id>
    <title>Attention Is All You Need Wave8</title>
    <summary>A fast native Rust paper pipeline test entry.</summary>
    <published>2023-03-15T00:00:00Z</published>
    <updated>2023-03-15T00:00:00Z</updated>
    <author><name>Ada Lovelace</name></author>
    <category term="cs.CL"/>
  </entry>
</feed>"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                        xml.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if target.starts_with("/arxiv/pdf") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        SAMPLE_PDF.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(SAMPLE_PDF).await;
                } else if target.starts_with("/openreview/notes") {
                    let json_body = json!({
                        "notes": [{
                            "content": {
                                "title": { "value": "OpenReview Wave8 Paper" },
                                "abstract": { "value": "Autofill verified in native Rust." },
                                "authors": { "value": ["Grace Hopper"] },
                                "keywords": { "value": ["rust", "migration"] },
                                "venue": { "value": "ICLR 2026" }
                            }
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else {
                    let _ = s
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            });
        }
    });
    addr
}

/// Route registration audit over the endpoint index. The fixture uses an
/// empty JSON request and mock state, bypassing the production request gate.
#[tokio::test]
async fn audit_wave8_100pct_endpoint_coverage_v4_and_total() {
    #[cfg(debug_assertions)]
    let _registration_guard = tofu_front_host::routes::registration_guard();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let idx_path = repo_root.join("contracts/api_endpoint_index_v1.json");
    let raw = std::fs::read_to_string(&idx_path).unwrap();
    let idx: Value = serde_json::from_str(&raw).unwrap();
    let endpoints = idx["endpoints"].as_array().unwrap();

    let tmp = new_temp_dir("audit8");
    // The coverage audit asserts the native handlers, not what optional
    // checkout-built helpers the developer happens to have (for example
    // `target/debug/tofu-fabric`, whose presence makes the fabric route proxy
    // populated evidence). An isolated project root keeps the audit
    // deterministic across machines.
    let isolated_project_root = tmp.0.join("project");
    std::fs::create_dir_all(&isolated_project_root).unwrap();
    // The readiness probe checks the checkout shell, not only the request
    // router. Give the isolated root a minimal, valid Vite shell so a missing
    // build is the only thing that can make these endpoints unhealthy.
    std::fs::write(
        isolated_project_root.join("index.html"),
        "<!doctype html><html><head><!-- TOFU_APP_ASSETS --></head><body></body></html>",
    )
    .unwrap();
    let static_vite = isolated_project_root.join("static/vite");
    std::fs::create_dir_all(static_vite.join("assets")).unwrap();
    std::fs::write(
        isolated_project_root.join("static/admin.html"),
        "<!doctype html><html><head><!-- TOFU_ADMIN_ASSETS --></head><body></body></html>",
    )
    .unwrap();
    std::fs::write(
        static_vite.join("manifest.json"),
        r#"{
            "frontend/src/main.ts": {"file": "assets/main.js", "isEntry": true},
            "frontend/src/admin.ts": {"file": "assets/admin.js", "isEntry": true}
        }"#,
    )
    .unwrap();
    std::fs::write(static_vite.join("assets/main.js"), "console.log('audit');").unwrap();
    std::fs::write(
        static_vite.join("assets/admin.js"),
        "console.log('audit-admin');",
    )
    .unwrap();
    // Keep `/api/v4/update/check` deterministic and offline: a local bare
    // `origin` answers `git ls-remote` in milliseconds instead of waiting on
    // GitHub's network timeout.
    init_isolated_git_project(&isolated_project_root, &tmp.0.join("audit8-origin.git"));
    let routes = NativeRoutes::with_store(Wave8MockStore::new_for_census())
        .with_data_dir(tmp.0.join("data"))
        .with_logs_dir(tmp.0.join("logs"))
        .with_uploads_dir(tmp.0.join("uploads"))
        .with_project_root(isolated_project_root);

    let bridge_secret = "workspace-bridge-fixture";
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(MapValidator {
            tokens: HashMap::from([(
                bridge_secret.to_owned(),
                make_principal(1, "workspace-key", &["agents:bridge"]),
            )]),
        }),
        AuthMode::MultiUser,
        false,
    ));
    let index_file = tmp.0.join("index.html");
    std::fs::write(
        &index_file,
        "<!doctype html><html><body><main id=\"tofu-audit-shell\"></main></body></html>",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: front,
        static_root: repo_root.clone(),
        index_file,
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes.clone());
    let (shutdown, receiver) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move { serve(listener, host, receiver).await });

    let admin = make_principal(1, "audit-key", &["admin", "chat", "agents:run"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let peer = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let mut total_v4 = 0usize;
    let mut native_v4 = 0usize;
    let mut total_non_v4 = 0usize;
    let mut native_non_v4 = 0usize;
    let mut claimed_none = 0usize;
    let mut missing: Vec<String> = Vec::new();
    let mut response_statuses = BTreeMap::new();
    let mut server_errors = Vec::new();
    let mut accepted_unavailable = Vec::new();

    for ep in endpoints {
        let path = ep["path"].as_str().unwrap();
        let method_str = ep["method"].as_str().unwrap();
        let method: Method = method_str.parse().unwrap();
        let concrete = fill_path_params(path);
        let is_v4 = path.starts_with("/api/v4/");
        if is_v4 {
            total_v4 += 1;
        } else {
            total_non_v4 += 1;
        }

        // Conversation SSE and workspace terminal WS endpoints are owned natively by `FrontHost`.
        if method == Method::GET
            && (path == "/api/v4/conversation-events"
                || path == "/api/v4/conversations/<conversation_id>/events"
                || path == "/api/v4/conversations/<conv_id>/terminal/ws")
        {
            native_v4 += 1;
            continue;
        }

        // The browser and paired-desktop bridge WebSockets are upgraded by `FrontHost`
        // before the JSON router (each with its own agents:bridge secret check).
        if method == Method::GET && (path == "/api/browser/ws" || path == "/api/desktop/ws") {
            native_non_v4 += 1;
            continue;
        }

        if path == "/api/desktop/workspace-stream/<transfer_id>" {
            // Workspace streams own the raw body before JSON dispatch.
            let transfer = path.replace("<transfer_id>", "00000000000000000000000000000000");
            let (without_bridge, _, _) =
                send_http_raw(front, method_str, &transfer, &[], b"").await;
            assert_eq!(without_bridge, 401);
            let (status, _, body) = send_http_raw(
                front,
                method_str,
                &transfer,
                &[("X-Bridge-Secret", bridge_secret)],
                b"",
            )
            .await;
            assert_eq!(
                status, 404,
                "the bridge credential has no active transfer offer"
            );
            assert!(body.is_empty());
            *response_statuses.entry(status).or_insert(0usize) += 1;
            native_non_v4 += 1;
            continue;
        }

        let _update_guard = if method == Method::POST && path == "/api/v4/update/apply" {
            Some(UPDATE_APPLY_GATE.lock().await)
        } else {
            None
        };
        let response = if method == Method::GET {
            routes
                .handle_with_peer(
                    &method,
                    &concrete,
                    None,
                    &headers,
                    Bytes::new(),
                    peer,
                    Some(&admin),
                    "audit8-req",
                )
                .await
        } else {
            let claimed = routes.claims_mutation(&method, &concrete);
            if claimed {
                let resp = routes
                    .handle_with_peer(
                        &method,
                        &concrete,
                        None,
                        &headers,
                        Bytes::from_static(b"{}"),
                        peer,
                        Some(&admin),
                        "audit8-req",
                    )
                    .await;
                if resp.is_none() {
                    claimed_none += 1;
                }
                resp
            } else {
                None
            }
        };
        if _update_guard.is_some()
            && response
                .as_ref()
                .is_some_and(|r| r.status() == StatusCode::OK)
        {
            wait_for_update_apply_idle(&routes, &headers, &admin).await;
        }

        if let Some(response) = response {
            let status = response.status();
            *response_statuses.entry(status.as_u16()).or_insert(0usize) += 1;
            if status.is_server_error() {
                let body = response
                    .into_body()
                    .collect()
                    .await
                    .map(|collected| collected.to_bytes())
                    .unwrap_or_default();
                let text = String::from_utf8_lossy(&body).into_owned();
                let entry = format!("{status} {method_str:6} {path} body={text}");
                if strict_storage::expected_environment_refusal(status.as_u16(), path) {
                    accepted_unavailable.push(entry);
                } else {
                    server_errors.push(entry);
                }
            }
            if is_v4 {
                native_v4 += 1;
            } else {
                native_non_v4 += 1;
            }
        } else {
            missing.push(format!("{method_str:6} {path}"));
        }
    }

    let total_all = total_v4 + total_non_v4;
    let native_all = native_v4 + native_non_v4;
    eprintln!(
        "\n=== ROUTE REGISTRATION: v4={native_v4}/{total_v4} ({:.2}%) | non_v4={native_non_v4}/{total_non_v4} ({:.2}%) | TOTAL={native_all}/{total_all} ({:.2}%) | claimed_none={claimed_none} ===",
        (native_v4 as f64 / total_v4 as f64) * 100.0,
        (native_non_v4 as f64 / total_non_v4 as f64) * 100.0,
        (native_all as f64 / total_all as f64) * 100.0,
    );
    eprintln!("Mock response statuses: {response_statuses:?}");
    eprintln!(
        "Accepted environment-owned refusals ({}):",
        accepted_unavailable.len()
    );
    for endpoint in &accepted_unavailable {
        eprintln!("  {endpoint}");
    }
    eprintln!("Mock 5xx responses ({}):", server_errors.len());
    for endpoint in &server_errors {
        eprintln!("  {endpoint}");
    }
    assert!(
        missing.is_empty(),
        "Expected 100.0% coverage (0 missing), still missing: {missing:#?}"
    );
    assert!(
        server_errors.is_empty(),
        "Endpoint registration must not answer 5xx with the contract fixture: {server_errors:#?}"
    );
    assert_eq!(
        claimed_none, 0,
        "Zero claimed-none conditional fallthroughs allowed"
    );
    assert_eq!(native_v4, total_v4);
    assert_eq!(native_all, total_all);
    shutdown.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn wave8_streaming_video_upload_bounded_memory_and_validation() {
    let tmp = new_temp_dir("vidstream");
    let store = Wave8MockStore::new();
    let data_dir = tmp.0.join("data");
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(&data_dir)
        .with_uploads_dir(tmp.0.join("uploads"));

    let token = "tofu_admin_wave8_video_token_0123456789";
    let mut tokens = HashMap::new();
    tokens.insert(token.to_owned(), make_principal(1, "k-vid", &["admin"]));
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(MapValidator { tokens }),
        AuthMode::Private,
        false,
    ));

    let host = FrontHost::new(Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: tmp.0.join("static"),
        index_file: tmp.0.join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let srv = tokio::spawn(async move {
        let _ = serve(listener, host, shutdown_rx).await;
    });

    // Build a 6 MiB valid MP4 payload (exceeding the 2 MiB JSON cap to prove true streaming!).
    let boundary = "----Wave8VideoStreamBoundary";
    let mut mp4_bytes = vec![0u8; 6 * 1024 * 1024];
    mp4_bytes[0..12].copy_from_slice(b"\x00\x00\x00\x18ftypisom");
    for (idx, b) in mp4_bytes[12..].iter_mut().enumerate() {
        *b = (idx % 251) as u8;
    }

    let mut mp_body = Vec::with_capacity(mp4_bytes.len() + 512);
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"demo_clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&mp4_bytes);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let auth_hdr = format!("Bearer {token}");
    let ct_hdr = format!("multipart/form-data; boundary={boundary}");
    let (st, _, raw) = send_http_raw(
        front_addr,
        "POST",
        "/api/v4/videos/upload",
        &[("Authorization", &auth_hdr), ("Content-Type", &ct_hdr)],
        &mp_body,
    )
    .await;
    assert_eq!(
        st,
        200,
        "6 MiB streaming MP4 upload failed: {}",
        String::from_utf8_lossy(&raw)
    );
    let parsed: Value = serde_json::from_slice(&raw).unwrap();
    let video_id = parsed["data"]["video_id"].as_str().unwrap().to_owned();
    assert!(!video_id.is_empty());
    assert_eq!(parsed["data"]["status"], json!("ready"));
    assert_eq!(parsed["data"]["duplicate"], json!(false));

    // Re-uploading identical bytes deduplicates by SHA-256!
    let (st2, _, raw2) = send_http_raw(
        front_addr,
        "POST",
        "/api/v4/videos/upload",
        &[("Authorization", &auth_hdr), ("Content-Type", &ct_hdr)],
        &mp_body,
    )
    .await;
    assert_eq!(st2, 200);
    let parsed2: Value = serde_json::from_slice(&raw2).unwrap();
    assert_eq!(parsed2["data"]["video_id"], json!(video_id));
    assert_eq!(parsed2["data"]["duplicate"], json!(true));

    // Poll GET /api/v4/videos/{video_id} natively.
    let (st3, _, raw3) = send_http_raw(
        front_addr,
        "GET",
        &format!("/api/v4/videos/{video_id}"),
        &[("Authorization", &auth_hdr)],
        b"",
    )
    .await;
    assert_eq!(st3, 200);
    let parsed3: Value = serde_json::from_slice(&raw3).unwrap();
    assert_eq!(parsed3["data"]["status"], json!("ready"));

    // Spoofed extension (.mp4 carrying PNG bytes >= 1024 B) is rejected 400.
    let mut spoof = vec![0u8; 2048];
    spoof[..TINY_PNG.len()].copy_from_slice(TINY_PNG);
    let mut bad_mp = Vec::new();
    bad_mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"fake.mp4\"\r\n\r\n"
        )
        .as_bytes(),
    );
    bad_mp.extend_from_slice(&spoof);
    bad_mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let (st_bad, _, _) = send_http_raw(
        front_addr,
        "POST",
        "/api/v4/videos/upload",
        &[("Authorization", &auth_hdr), ("Content-Type", &ct_hdr)],
        &bad_mp,
    )
    .await;
    assert_eq!(st_bad, 400);

    // Scratch dir must be empty after both success and error paths!
    let scratch_root = data_dir.join("video_scratch");
    if scratch_root.is_dir() {
        let remaining: Vec<_> = std::fs::read_dir(&scratch_root)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            remaining.is_empty(),
            "video_scratch leaked temp dirs: {remaining:?}"
        );
    }

    let _ = shutdown_tx.send(());
    srv.abort();
}

#[tokio::test]
async fn myday_decomposition_persists_pending_suggestions_for_the_owned_goal() {
    verify_myday_decomposition("local", false).await;
}

#[tokio::test]
async fn myday_decomposition_accepts_responses_provider() {
    verify_myday_decomposition("openai_responses", false).await;
}

#[tokio::test]
async fn myday_decomposition_keeps_the_exact_linked_worker_history() {
    verify_myday_decomposition("local", true).await;
}

async fn verify_myday_decomposition(protocol: &str, linked: bool) {
    use http_body_util::BodyExt;

    let tmp = new_temp_dir("myday-decompose");
    let exchange = Arc::new(ChatExchange::default());
    let mock_provider = spawn_mock_external_http_server(
        r#"{"items":[{"text":"Draft the release checklist"}]}"#,
        Some(Arc::clone(&exchange)),
    )
    .await;
    let store = Wave8MockStore::new();
    let set_myday_provider = |address| {
        *store.model_routing_doc.lock().unwrap() = Some(json!({
            "contract_version":"tofu.model-routing/v2", "revision":1,
            "creators":[{"creator_id":"local","name":"Local"}],
            "models":[{"creator_id":"local","model_id":"mock-gpt","display_name":"Mock","capabilities":["text"],"context_window":8192}],
            "providers":[{"provider_id":"mock-openai","name":"Mock","scope":"local"}],
            "provider_accesses":[{"provider_access_id":"myday-local","provider_id":"mock-openai","enabled":true,"quota_policy":{}}],
            "connections":[{"connection_id":"myday-local","provider_access_id":"myday-local","base_url":format!("http://{address}"),"protocol":protocol,"priority":1,"enabled":true}],
            "credentials":[{"credential_id":"myday-key","provider_access_id":"myday-local","kind":"local_identity","enabled":true,"secret_reference":"","authorization":{"connection_ids":["myday-local"],"models":[{"creator_id":"local","model_id":"mock-gpt"}]},"quota_policy":{}}],
            "offerings":[{"offering_id":"myday-local","provider_access_id":"myday-local","identity_state":"confirmed","model":{"creator_id":"local","model_id":"mock-gpt"},"capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":1}],
            "deployments":[{"deployment_id":"myday-local","offering_id":"myday-local","connection_id":"myday-local","wire_model_id":"mock-gpt","priority":1,"max_output_tokens":2048,"identity_confidence":"high","probe_status":"passed"}],
            "revocation_history":[]
        }));
    };
    set_myday_provider(mock_provider);
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.0.join("data"))
        .with_task_execution(Arc::new(LoopbackHeadlessExecutionPort));
    let owner = make_principal(1, "myday-owner", &["admin"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let created = routes
        .handle(
            &Method::POST,
            "/api/v4/myday/goals",
            None,
            &headers,
            Bytes::from_static(br#"{"text":"Publish the release"}"#),
            Some(&owner),
            "create-goal",
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value =
        serde_json::from_slice(&created.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let id = created["data"]["goal"]["id"].as_str().unwrap();
    if linked {
        let project = "/test/workspace";
        let mut records = store.records.lock().unwrap();
        let (goal, _) = records
            .get_mut(&("myday.goal.v1".into(), format!("1:{id}")))
            .unwrap();
        goal["link"] = json!({
            "projectPath":project,"sourceAttemptId":"source-old",
            "coordinatorId":"owned-coordinator","requestTurnId":"owned-turn",
        });
        let worker = |id: &str, source: &str, coordinator: &str, brief: &str| {
            json!({
                "id":id,
                "request":{"delegation":{"attemptId":source},"coordinatorId":coordinator,
                    "recipientId":format!("conversation-{id}"),"brief":brief},
                "grant":{"createdAt":1,"revoked":false},
                "execution":{"attemptId":"attempt-worker"},
                "review":{"decision":"accept"},
            })
        };
        let mut assignments = vec![
            worker(
                "linked-old",
                "source-old",
                "owned-coordinator",
                "Verified earlier worker",
            ),
            worker(
                "other-coordinator",
                "source-old",
                "different-coordinator",
                "Unrelated coordinator work",
            ),
        ];
        for index in 0..tofu_contracts::project_dispatch::HISTORY_PAGE_ROWS {
            assignments.push(worker(
                &format!("new-{index}"),
                "source-new",
                "owned-coordinator",
                "Unrelated new work",
            ));
        }
        let key = tofu_project::dispatch_repo_ext::seg_key(project);
        records.insert(
            ("project.dispatch.v1".into(), format!("1:{key}")),
            (
                json!({
                    "assignments":assignments,
                    "coordinatorSettlements":[{"sourceAttemptId":"source-old"}],
                }),
                1,
            ),
        );
    }
    let route = format!("/api/v4/myday/goals/{id}/decompose");
    let foreign = make_principal(2, "other-owner", &["admin"]);
    let refused = routes
        .handle(
            &Method::POST,
            &route,
            None,
            &headers,
            Bytes::new(),
            Some(&foreign),
            "foreign-decompose",
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let first = {
        let routes = Arc::clone(&routes);
        let route = route.clone();
        let headers = headers.clone();
        let owner = owner.clone();
        tokio::spawn(async move {
            routes
                .handle(
                    &Method::POST,
                    &route,
                    None,
                    &headers,
                    Bytes::new(),
                    Some(&owner),
                    "decompose-first",
                )
                .await
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        exchange.started.notified(),
    )
    .await
    .unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let active = routes
        .handle(
            &Method::GET,
            "/api/v4/myday/goals",
            None,
            &headers,
            Bytes::new(),
            Some(&owner),
            "active-goals",
        )
        .await
        .unwrap();
    assert_eq!(active.status(), StatusCode::OK);
    let active: Value =
        serde_json::from_slice(&active.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(active["data"]["goals"][0]["decomposing"], true);
    let edited = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/myday/goals/{id}/items"),
            None,
            &headers,
            Bytes::from_static(br#"{"text":"Confirm rollout owner"}"#),
            Some(&owner),
            "keep-owner-edit",
        )
        .await
        .unwrap();
    assert_eq!(edited.status(), StatusCode::OK);

    let follower = routes.handle(
        &Method::POST,
        &route,
        None,
        &headers,
        Bytes::new(),
        Some(&owner),
        "decompose-join",
    );
    tokio::pin!(follower);
    tokio::select! {
        biased;
        _ = &mut follower => panic!("joined decomposition returned while the provider was paused"),
        _ = tokio::task::yield_now() => {},
    }
    exchange.release.notify_one();
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), follower)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(exchange.calls.load(Ordering::SeqCst), 1);
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"]["goal"]["items"].as_array().unwrap();
    let item = items.iter().find(|item| item["origin"] == "agent").unwrap();
    assert_eq!(item["text"], "Draft the release checklist");
    assert_eq!(item["proposal"], "pending");
    assert!(items
        .iter()
        .any(|item| item["text"] == "Confirm rollout owner"));
    if linked {
        let request = exchange.request.lock().unwrap();
        let prompt = request.as_ref().unwrap()["messages"][1]["content"]
            .as_str()
            .unwrap();
        assert!(prompt.contains("Verified earlier worker"), "{prompt}");
        assert!(!prompt.contains("Unrelated coordinator work"), "{prompt}");
        assert!(!prompt.contains("Unrelated new work"), "{prompt}");
        let view = &body["data"]["goal"];
        assert_eq!(
            view["request"],
            json!({"available":true,"settled":true,"workers":1,"reason":null})
        );
        assert!(items
            .iter()
            .any(|item| item["origin"] == "evidence" && item["text"] == "Verified earlier worker"));
        assert_eq!(view["progress"]["percent"], 50);
    }
    let key = ("myday.goal.v1".to_owned(), format!("1:{id}"));
    let before = store.records.lock().unwrap()[&key].clone();
    assert!(before.0["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|stored| stored["id"] == item["id"]));
    assert!(before.0["decomposedAt"].is_number());

    let config = tmp.0.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("key_stats.json"), json!({
        "stats":{"owner:1:mock-openai::myday-key":{"exhausted_models":{"mock-gpt":"credit exhausted"}}},
        "overrides":{"owner:1:mock-openai::myday-key":true}
    }).to_string()).unwrap();
    let stopped = routes
        .handle(
            &Method::POST,
            &route,
            None,
            &headers,
            Bytes::new(),
            Some(&owner),
            "billing-stop",
        )
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::PAYMENT_REQUIRED);
    assert_eq!(exchange.calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.records.lock().unwrap()[&key], before);

    let invalid_provider = spawn_mock_external_http_server("No structured suggestions", None).await;
    std::fs::remove_file(config.join("key_stats.json")).unwrap();
    set_myday_provider(invalid_provider);
    let failed = routes
        .handle(
            &Method::POST,
            &route,
            None,
            &headers,
            Bytes::new(),
            Some(&owner),
            "invalid-suggestions",
        )
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(store.records.lock().unwrap()[&key], before);
}

#[tokio::test]
async fn direct_chat_reports_upstream_refusal_and_truncated_streams() {
    let tmp = new_temp_dir("direct-provider-errors");
    let admin = make_principal(1, "direct-chat-key", &["chat"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    for (protocol, status, upstream_body, expected) in [
        (
            "openai",
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
            Some("Provider stream closed before its completion frame."),
        ),
        (
            "openai", "503 Service Unavailable", "temporarily unavailable",
            Some("Upstream provider returned HTTP 503"),
        ),
        (
            "anthropic",
            "200 OK",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"partial\"}}\n\n",
            Some("Provider stream closed before its completion frame."),
        ),
        (
            "anthropic",
            "200 OK",
            concat!(
                "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"anthropic complete\"}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
            None,
        ),
    ] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = provider.local_addr().unwrap();
        let response = tokio::spawn(async move {
            let (mut socket, _) = provider.accept().await.unwrap();
            let mut request = [0; 4096];
            let count = socket.read(&mut request).await.unwrap();
            let path = if protocol == "anthropic" { "/messages" } else { "/chat/completions" };
            assert!(request[..count].starts_with(format!("POST {path} HTTP/1.1\r\n").as_bytes()));
            let fixture = format!("HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{upstream_body}", upstream_body.len());
            socket.write_all(fixture.as_bytes()).await.unwrap();
        });
        let store = Wave8MockStore::new();
        store.set_mock_provider(&format!("http://{address}"));
        if protocol == "anthropic" {
            let mut config = store.model_routing_doc.lock().unwrap();
            let document = config.as_mut().unwrap();
            document["providers"][0]["protocol"] = json!(protocol);
            document["connections"][0]["protocol"] = json!(protocol);
        }
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.0.join("data"));
        let reply = routes.handle(&Method::POST, "/api/v4/chat/stream-direct", None, &headers,
            Bytes::from_static(br#"{"model":"mock-gpt","messages":[{"role":"user","content":"stream"}]}"#),
            Some(&admin), "direct-provider-errors").await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        assert!(!reply.headers().contains_key("x-tofu-task-id"));
        let wire = tokio::time::timeout(std::time::Duration::from_secs(5),
            http_body_util::BodyExt::collect(reply.into_body()))
            .await.unwrap().unwrap().to_bytes();
        let stream = String::from_utf8_lossy(&wire);
        if let Some(expected) = expected {
            assert!(stream.contains(expected), "{protocol} {status}: {stream}");
        } else {
            assert!(stream.contains("anthropic complete"), "{stream}");
            assert!(!stream.contains("\"error\":"), "{stream}");
        }
        assert_eq!(stream.matches("data: [DONE]").count(), 1, "{stream}");
        assert!(!stream.contains("\"finish_reason\":\"stop\""), "{stream}");
        response.await.unwrap();
    }
}

#[tokio::test]
async fn direct_chat_uses_the_owned_wire_model_for_names_objects_and_defaults() {
    use http_body_util::BodyExt;

    let tmp = new_temp_dir("direct-canonical-selection");
    let exchange = Arc::new(ChatExchange::default());
    exchange.release.notify_one();
    let provider = spawn_mock_external_http_server("unused", Some(exchange.clone())).await;
    let store = Wave8MockStore::new();
    *store.model_routing_doc.lock().unwrap() = Some(json!({
        "contract_version":"tofu.model-routing/v2", "revision":1,
        "creators":[{"creator_id":"local","name":"Local"}],
        "models":[{"creator_id":"local","model_id":"mock-gpt","display_name":"Mock","capabilities":["text"],"context_window":8192}],
        "providers":[{"provider_id":"mock-openai","name":"Mock","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"local-access","provider_id":"mock-openai","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"local-connection","provider_access_id":"local-access","base_url":format!("http://{provider}"),"protocol":"openai","priority":1,"enabled":true}],
        "credentials":[{"credential_id":"local-key","provider_access_id":"local-access","kind":"local_identity","enabled":true,"secret_reference":"","authorization":{"connection_ids":["local-connection"],"models":[{"creator_id":"local","model_id":"mock-gpt"}]},"quota_policy":{}}],
        "offerings":[{"offering_id":"local-offering","provider_access_id":"local-access","identity_state":"confirmed","model":{"creator_id":"local","model_id":"mock-gpt"},"capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":1,
            "actual_pricing":{"currency":"USD","unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":0}}],
        "deployments":[{"deployment_id":"local-deployment","offering_id":"local-offering","connection_id":"local-connection","wire_model_id":"wire-mock-gpt","priority":1,"max_output_tokens":2048,"identity_confidence":"high","probe_status":"passed"}],
        "revocation_history":[]
    }));
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.0.join("data"));
    let owner = make_principal(1, "direct-structured-key", &["chat"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let requests = [
        Bytes::from_static(br#"{"model":{"creator_id":"local","model_id":"mock-gpt"},"messages":[{"role":"user","content":"stream"}]}"#),
        Bytes::from_static(br#"{"model":"mock-gpt","messages":[{"role":"user","content":"stream"}]}"#),
        Bytes::from_static(br#"{"messages":[{"role":"user","content":"stream"}]}"#),
    ];
    for request in &requests {
        let reply = routes
            .handle(
                &Method::POST,
                "/api/v4/chat/stream-direct",
                None,
                &headers,
                request.clone(),
                Some(&owner),
                "direct-free-canonical",
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK, "{request:?}");
        assert!(!reply.headers().contains_key("x-tofu-task-id"));
        let wire = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reply.into_body().collect(),
        )
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
        let stream = String::from_utf8_lossy(&wire);
        assert_eq!(
            exchange.request.lock().unwrap().as_ref().unwrap()["model"],
            "wire-mock-gpt"
        );
        assert!(stream.contains("Wave8!"), "{stream}");
        assert_eq!(stream.matches("data: [DONE]").count(), 1, "{stream}");
    }

    for billable_field in ["input", "cache_read"] {
        {
            let mut catalog = store.model_routing_doc.lock().unwrap();
            let price = &mut catalog.as_mut().unwrap()["offerings"][0]["actual_pricing"];
            price["input"] = json!(0);
            price[billable_field] = json!(1);
        }
        for request in &requests {
            let refused = routes
                .handle(
                    &Method::POST,
                    "/api/v4/chat/stream-direct",
                    None,
                    &headers,
                    request.clone(),
                    Some(&owner),
                    "direct-paid-canonical",
                )
                .await
                .unwrap();
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(exchange.calls.load(Ordering::SeqCst), requests.len());
        }
    }
}

#[tokio::test]
async fn wave8_live_llm_agent_sse_images_audio_and_compat_zero_upstream() {
    let tmp = new_temp_dir("llm");
    let mock_provider_addr =
        spawn_mock_external_http_server("Hello from mock provider!", None).await;
    let store = Wave8MockStore::new();
    store.set_mock_provider(&format!("http://{mock_provider_addr}"));

    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.0.join("data"))
        .with_uploads_dir(tmp.0.join("uploads"));
    let admin = make_principal(1, "k-llm", &["admin", "chat", "agents:run"]);
    let mut json_hdr = HeaderMap::new();
    json_hdr.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    // 1. POST /api/v4/chat/completions (blocking JSON)
    let resp = routes
        .handle(
            &Method::POST,
            "/api/v4/chat/completions",
            None,
            &json_hdr,
            Bytes::from_static(
                br#"{"model":"mock-gpt","messages":[{"role":"user","content":"hi"}]}"#,
            ),
            Some(&admin),
            "r1",
        )
        .await
        .expect("chat completions");
    assert_eq!(resp.status(), StatusCode::OK);
    let task_id = resp
        .headers()
        .get("x-tofu-task-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        parsed["data"]["choices"][0]["message"]["content"],
        json!("Hello from mock provider!")
    );

    // 2. GET /api/v4/tasks/{task_id}/stream, /proof, /trace all succeed natively!
    let stream_resp = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/tasks/{task_id}/stream"),
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&admin),
            "r2",
        )
        .await
        .expect("task stream");
    assert_eq!(stream_resp.status(), StatusCode::OK);
    assert!(stream_resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/event-stream")));

    let payload = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        http_body_util::BodyExt::collect(stream_resp.into_body()),
    )
    .await
    .expect("terminal replay closes")
    .unwrap()
    .to_bytes();
    let payload = String::from_utf8_lossy(&payload);
    assert!(payload.contains("Hello from mock provider!"));
    assert!(payload.contains("\"type\":\"done\""));

    let proof_resp = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/tasks/{task_id}/proof"),
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&admin),
            "r3",
        )
        .await
        .expect("task proof");
    assert_eq!(proof_resp.status(), StatusCode::OK);

    let trace_resp = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/tasks/{task_id}/trace"),
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&admin),
            "r4",
        )
        .await
        .expect("task trace");
    assert_eq!(trace_resp.status(), StatusCode::OK);

    // 3. POST /api/v4/chat/stream-direct (stateless SSE streaming)
    let direct_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/chat/stream-direct",
            None,
            &json_hdr,
            Bytes::from_static(
                br#"{"model":"mock-gpt","messages":[{"role":"user","content":"stream"}]}"#,
            ),
            Some(&admin),
            "r5",
        )
        .await
        .expect("stream-direct");
    assert_eq!(direct_resp.status(), StatusCode::OK);
    let direct_bytes = http_body_util::BodyExt::collect(direct_resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let direct_txt = String::from_utf8_lossy(&direct_bytes);
    assert!(direct_txt.contains("Wave8!"));
    assert!(direct_txt.contains("[DONE]"));

    // 4. POST /api/v4/agent/run (async 202 + blocking with trajectory)
    let async_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/agent/run",
            None,
            &json_hdr,
            Bytes::from_static(br#"{"prompt":"solve x","async":true}"#),
            Some(&admin),
            "r6",
        )
        .await
        .expect("agent async");
    assert_eq!(async_resp.status(), StatusCode::ACCEPTED);
    assert!(async_resp.headers().contains_key("location"));

    let sync_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/agent/run",
            None,
            &json_hdr,
            Bytes::from_static(br#"{"prompt":"hello agent","trajectory":"summary"}"#),
            Some(&admin),
            "r7",
        )
        .await
        .expect("agent sync");
    assert_eq!(sync_resp.status(), StatusCode::OK);

    for request in [
        br#"{"prompt":"hello agent","trajectory":"summary","model":{"provider_id":"missing-offering"}}"#.as_slice(),
        br#"{"prompt":"hello agent","async":true,"model":{"provider_id":"missing-offering"}}"#.as_slice(),
    ] {
        let response = routes.handle(
            &Method::POST, "/api/v4/agent/run", None, &json_hdr,
            Bytes::from_static(request), Some(&admin), "invalid-agent-selection",
        ).await.expect("native Agent validates the selected model");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    for endpoint in ["/api/v4/chat/completions", "/api/v4/agent/run"] {
        let response = routes.handle(
            &Method::POST, endpoint, None, &json_hdr,
            Bytes::from_static(br#"{"model":"mock-gpt","messages":[{"role":"user","content":"stream"}],"stream":true}"#),
            Some(&admin), "task-stream",
        ).await.expect("native headless stream");
        assert_eq!(response.status(), StatusCode::OK);
        let stream_task = response.headers()["x-tofu-task-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            http_body_util::BodyExt::collect(response.into_body()),
        )
        .await
        .expect("provider stream closes")
        .unwrap()
        .to_bytes();
        let stream = String::from_utf8_lossy(&body);
        assert!(stream.contains("[DONE]"), "{endpoint}: {stream}");
        assert_eq!(
            store.task_results.lock().unwrap()[&stream_task]["content"],
            "Hello Wave8!"
        );
        let events = store.task_events.lock().unwrap();
        let sequence: Vec<_> = events[&stream_task]
            .iter()
            .map(|row| {
                (
                    row["sequence"].as_u64().unwrap(),
                    row["event"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            sequence,
            [(1, "start"), (2, "delta"), (3, "delta"), (4, "done")]
        );
    }

    // 5. POST /api/v4/images/generate (valid + SSRF refusal)
    let img_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/images/generate",
            None,
            &json_hdr,
            Bytes::from_static(br#"{"prompt":"a glowing tofu","model":"mock-img"}"#),
            Some(&admin),
            "r8",
        )
        .await
        .expect("images generate");
    assert_eq!(img_resp.status(), StatusCode::OK);
    let img_body = http_body_util::BodyExt::collect(img_resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let img_json: Value = serde_json::from_slice(&img_body).unwrap();
    let img_url = img_json["data"]["url"].as_str().unwrap();
    assert!(img_url.starts_with("/api/images/gen_"));

    let ssrf_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/images/generate",
            None,
            &json_hdr,
            Bytes::from_static(br#"{"prompt":"ssrf","source_images":["http://127.0.0.1/secret"]}"#),
            Some(&admin),
            "r9",
        )
        .await
        .expect("ssrf blocked");
    assert_eq!(ssrf_resp.status(), StatusCode::BAD_REQUEST);

    // 6. POST /api/v4/audio/transcribe
    let boundary = "----Wave8Audio";
    let mut mp = Vec::new();
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\x24\x00\x00\x00WAVEfmt \r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let mut mp_hdr = HeaderMap::new();
    mp_hdr.insert(
        CONTENT_TYPE,
        format!("multipart/form-data; boundary={boundary}")
            .parse()
            .unwrap(),
    );
    let stt_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/audio/transcribe",
            None,
            &mp_hdr,
            Bytes::from(mp),
            Some(&admin),
            "r10",
        )
        .await
        .expect("audio transcribe");
    assert_eq!(stt_resp.status(), StatusCode::OK);
    let stt_body = http_body_util::BodyExt::collect(stt_resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let stt_json: Value = serde_json::from_slice(&stt_body).unwrap();
    assert_eq!(stt_json["data"]["text"], json!("hello wave eight voice"));

    // 7. OpenAI & Anthropic compat endpoints (/v1/*)
    for (m, p, b) in [
        (Method::GET, "/v1/models", &b""[..]),
        (
            Method::POST,
            "/v1/chat/completions",
            &br#"{"model":"mock-gpt","messages":[{"role":"user","content":"hi"}]}"#[..],
        ),
        (
            Method::POST,
            "/v1/embeddings",
            &br#"{"model":"mock-embed","input":"hello"}"#[..],
        ),
        (
            Method::POST,
            "/v1/messages",
            &br#"{"model":"mock-gpt","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#
                [..],
        ),
        (
            Method::POST,
            "/v1/messages/count_tokens",
            &br#"{"model":"mock-gpt","messages":[{"role":"user","content":"hello world"}]}"#[..],
        ),
    ] {
        let r = routes
            .handle(
                &m,
                p,
                None,
                &json_hdr,
                Bytes::from(b.to_vec()),
                Some(&admin),
                "compat",
            )
            .await
            .unwrap_or_else(|| panic!("compat {m} {p} returned None"));
        assert_eq!(r.status(), StatusCode::OK, "compat {m} {p} failed");
    }
}

#[tokio::test]
async fn wave8_paper_pipeline_external_and_conditional_routes() {
    let tmp = new_temp_dir("paper8");
    let mock_ext = spawn_mock_external_http_server("Hello from mock provider!", None).await;
    let store = Wave8MockStore::new();
    store.set_mock_provider(&format!("http://{mock_ext}"));
    let isolated_repo = tmp.0.join("repo");
    init_isolated_git_project(&isolated_repo, &tmp.0.join("paper8-origin.git"));

    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.0.join("data"))
        .with_uploads_dir(tmp.0.join("uploads"))
        .with_project_root(&isolated_repo)
        .with_task_execution(Arc::new(LoopbackHeadlessExecutionPort));
    let admin = make_principal(1, "k-paper", &["admin"]);
    let mut json_hdr = HeaderMap::new();
    json_hdr.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    // 1. Paper fetch-arxiv + search-arxiv + openreview/autofill + reparse + extract-images
    let fetch_body = serde_json::to_vec(&json!({
        "arxiv_id": "2303.08774",
        "api_base": format!("http://{mock_ext}/arxiv/api"),
        "pdf_url": format!("http://{mock_ext}/arxiv/pdf/2303.08774.pdf"),
    }))
    .unwrap();
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/fetch-arxiv",
            None,
            &json_hdr,
            Bytes::from(fetch_body),
            Some(&admin),
            "p1",
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let b = http_body_util::BodyExt::collect(r.into_body())
        .await
        .unwrap()
        .to_bytes();
    let fetched: Value = serde_json::from_slice(&b).unwrap();
    let pdf_filename = fetched["data"]["filename"].as_str().unwrap().to_owned();
    let phash = fetched["data"]["paper_hash"].as_str().unwrap().to_owned();
    assert_eq!(fetched["data"]["pages"], json!(1));

    let search_body = serde_json::to_vec(&json!({
        "query": "Attention",
        "api_base": format!("http://{mock_ext}/arxiv/api"),
    }))
    .unwrap();
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/search-arxiv",
            None,
            &json_hdr,
            Bytes::from(search_body),
            Some(&admin),
            "p2",
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let or_body = serde_json::to_vec(&json!({
        "forum_id": "abc123",
        "api_base": format!("http://{mock_ext}/openreview"),
    }))
    .unwrap();
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/openreview/autofill",
            None,
            &json_hdr,
            Bytes::from(or_body),
            Some(&admin),
            "p3",
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let reparse_body = serde_json::to_vec(&json!({"filename": pdf_filename})).unwrap();
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/reparse",
            None,
            &json_hdr,
            Bytes::from(reparse_body.clone()),
            Some(&admin),
            "p4",
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/extract-images",
            None,
            &json_hdr,
            Bytes::from(reparse_body),
            Some(&admin),
            "p5",
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // 2. Background paper task starters + native poll
    for (ep, payload) in [
        (
            "/api/v4/paper/translate/start",
            json!({"paper_hash": phash, "text": "Hello", "target_lang": "zh"}),
        ),
        (
            "/api/v4/paper/translate/pdf",
            json!({"paper_hash": phash, "filename": pdf_filename}),
        ),
        (
            "/api/v4/paper/report/start",
            json!({"paper_hash": phash, "text": "Hello"}),
        ),
        (
            "/api/v4/paper/qa/start",
            json!({"paper_hash": phash, "question": "What is this?", "text": "Hello"}),
        ),
        (
            "/api/v4/paper/deepen/start",
            json!({"paper_hash": phash, "selection": "Attention equation"}),
        ),
        (
            "/api/v4/paper/podcast/start",
            json!({"paper_hash": phash, "text": "Hello"}),
        ),
        (
            "/api/v4/paper/video/start",
            json!({"paper_hash": phash, "text": "Hello"}),
        ),
        (
            "/api/v4/paper/recommend/start",
            json!({"title": "Attention"}),
        ),
    ] {
        let r = routes
            .handle(
                &Method::POST,
                ep,
                None,
                &json_hdr,
                Bytes::from(serde_json::to_vec(&payload).unwrap()),
                Some(&admin),
                "ps",
            )
            .await
            .unwrap_or_else(|| panic!("{ep} returned None"));
        assert_eq!(r.status(), StatusCode::OK, "{ep} failed");
    }

    // 3. Closed conditionals + external update/auth-sources (exact status + payload assertions)
    let call_json =
        |method: Method, path: &'static str, body: &'static [u8], req_id: &'static str| {
            let routes = Arc::clone(&routes);
            let json_hdr = json_hdr.clone();
            let admin = admin.clone();
            async move {
                let r = routes
                    .handle(
                        &method,
                        path,
                        None,
                        &json_hdr,
                        Bytes::from_static(body),
                        Some(&admin),
                        req_id,
                    )
                    .await
                    .unwrap_or_else(|| panic!("{method} {path} returned None"));
                let status = r.status();
                let content_type = r
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let bytes = r.into_body().collect().await.unwrap().to_bytes();
                let payload: Value = serde_json::from_slice(&bytes)
                    .unwrap_or_else(|e| panic!("{method} {path} invalid JSON ({e}): {bytes:?}"));
                (status, content_type, payload)
            }
        };

    // 3a. Daily report calendar returns 200 OK with month structure.
    let (status, _, cal) = call_json(
        Method::GET,
        "/api/v4/daily-report/calendar/2026/12",
        b"",
        "cond-cal",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "daily-report calendar: {cal}");
    assert_eq!(cal["meta"]["requestId"], "cond-cal");
    assert_eq!(cal["data"]["year"], 2026);
    assert_eq!(cal["data"]["month"], 12);
    assert!(cal["data"]["days"].is_object());
    assert!(cal["data"]["cost_days"].is_object());

    // 3b. Daily report generate returns 200 OK with starting progress envelope.
    let (status, _, gen_resp) = call_json(
        Method::POST,
        "/api/v4/daily-report/generate",
        br#"{"date":"2026-12-02"}"#,
        "cond-gen",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "daily-report generate: {gen_resp}");
    assert_eq!(gen_resp["meta"]["requestId"], "cond-gen");
    assert_eq!(gen_resp["data"]["status"], "generating");
    assert_eq!(gen_resp["data"]["progress"]["stage"], "starting");

    // 3c. Desktop build start returns 501 Not Implemented when no in-process builder exists
    // and leaves GET /api/v4/desktop/build idle (no phantom queued record).
    let (status, _, build_resp) = call_json(
        Method::POST,
        "/api/v4/desktop/build",
        br#"{"os":"linux"}"#,
        "cond-build",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "desktop build: {build_resp}"
    );
    assert_eq!(build_resp["requestId"], "cond-build");
    assert_eq!(build_resp["code"], "desktop_builder_unavailable");
    assert_eq!(build_resp["state"], "unavailable");
    assert_eq!(build_resp["os"], "linux");
    assert_eq!(build_resp["kind"], "full");
    assert_eq!(build_resp["execution_mode"], "external_workflow");
    assert_eq!(build_resp["in_process_builder"], false);
    let (get_status, _, build_get) =
        call_json(Method::GET, "/api/v4/desktop/build", b"", "cond-build-get").await;
    assert_eq!(get_status, StatusCode::OK, "desktop build get: {build_get}");
    assert_eq!(build_get["data"]["linux"]["state"], "idle");

    // 3d. OpenRouter pricing without disk cache returns 200 OK with explicit status="unavailable".
    let (status, _, pricing_resp) = call_json(
        Method::GET,
        "/api/v4/model-intelligence/openrouter-pricing",
        b"",
        "cond-pricing",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "openrouter pricing: {pricing_resp}");
    assert_eq!(pricing_resp["meta"]["requestId"], "cond-pricing");
    assert_eq!(
        pricing_resp["data"]["openrouter_pricing"]["status"],
        "unavailable"
    );

    // 3e. Update check on isolated git checkout returns 200 OK with clean git status.
    let (status, _, check_resp) =
        call_json(Method::GET, "/api/v4/update/check", b"", "cond-upd-check").await;
    assert_eq!(status, StatusCode::OK, "update check: {check_resp}");
    assert_eq!(check_resp["meta"]["requestId"], "cond-upd-check");
    assert_eq!(check_resp["data"]["git_available"], true);
    assert_eq!(check_resp["data"]["update_method"], "git");
    assert_eq!(check_resp["data"]["dirty"], false);

    // 3f. Update apply on clean isolated git repo returns exact 200 OK with dryRun taskId,
    //     and on a dirty tracked file returns exact 409 Conflict RFC 7807 problem.
    {
        let _update_guard = UPDATE_APPLY_GATE.lock().await;
        let (status, _, apply_resp) = call_json(
            Method::POST,
            "/api/v4/update/apply",
            br#"{"dry_run":true}"#,
            "cond-upd-apply",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "clean update apply: {apply_resp}");
        assert_eq!(apply_resp["meta"]["requestId"], "cond-upd-apply");
        assert_eq!(apply_resp["data"]["started"], true);
        assert_eq!(apply_resp["data"]["dryRun"], true);
        assert_eq!(apply_resp["data"]["method"], "git");
        assert!(
            apply_resp["data"]["taskId"]
                .as_str()
                .is_some_and(|id| id.starts_with("upd_")),
            "expected upd_* taskId: {apply_resp}"
        );
        wait_for_update_apply_idle(&routes, &json_hdr, &admin).await;

        std::fs::write(isolated_repo.join("VERSION"), "0.0.0-wave8-dirty\n").unwrap();
        let (dirty_status, dirty_ct, dirty_resp) = call_json(
            Method::POST,
            "/api/v4/update/apply",
            br#"{"dry_run":true}"#,
            "cond-upd-dirty",
        )
        .await;
        assert_eq!(
            dirty_status,
            StatusCode::CONFLICT,
            "dirty update apply must 409: {dirty_resp}"
        );
        assert!(
            dirty_ct.starts_with("application/problem+json"),
            "unexpected content-type: {dirty_ct}"
        );
        assert_eq!(dirty_resp["status"], 409);
        assert_eq!(dirty_resp["code"], "conflict");
        assert!(
            dirty_resp["detail"]
                .as_str()
                .is_some_and(|d| d.contains("uncommitted tracked changes")),
            "unexpected dirty conflict detail: {dirty_resp}"
        );
    }

    // 3g. auth-sources login without a connected browser extension bridge returns structured
    //     503 unavailable RFC 7807 problem (never None).
    let (status, ct, auth_src_resp) = call_json(
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        br#"{"timeout":60}"#,
        "as1",
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(ct.starts_with("application/problem+json"), "ct={ct}");
    assert_eq!(auth_src_resp["status"], 503);
    assert_eq!(auth_src_resp["code"], "unavailable");
    assert!(
        auth_src_resp["detail"]
            .as_str()
            .is_some_and(|d| d.contains("example.com")),
        "unexpected auth-sources 503 detail: {auth_src_resp}"
    );
}

async fn wait_for_update_apply_idle(
    routes: &Arc<NativeRoutes>,
    headers: &HeaderMap,
    admin: &AuthContext,
) {
    let probe_dir = new_temp_dir("upd-lock-probe");
    let probe_routes = NativeRoutes::with_store(Wave8MockStore::new())
        .with_data_dir(probe_dir.0.join("data"))
        .with_project_root(probe_dir.0.join("not-a-git-repo"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let resp = routes
            .handle(
                &Method::GET,
                "/api/v4/update/check",
                None,
                headers,
                Bytes::new(),
                Some(admin),
                "upd-idle-check",
            )
            .await
            .expect("update check");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if body["data"]["apply_in_progress"].is_null() {
            // Confirm the process-global `update_running_lock` has also been cleared:
            // against a non-git root, `/api/v4/update/apply` returns 409 while the lock
            // is held and 400 the instant the background task releases it.
            let probe = probe_routes
                .handle(
                    &Method::POST,
                    "/api/v4/update/apply",
                    None,
                    headers,
                    Bytes::from_static(br#"{"dry_run":true}"#),
                    Some(admin),
                    "upd-lock-probe",
                )
                .await
                .expect("update lock probe");
            if probe.status() == StatusCode::BAD_REQUEST {
                return;
            }
            assert_eq!(probe.status(), StatusCode::CONFLICT);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for update/apply background task to release lock: {body}"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn auth_sources_login_reflects_browser_bridge_connected_vs_disconnected() {
    use std::sync::atomic::AtomicBool;
    use tofu_browser::bridge::{BridgePort, CookiePresence, CookiePresenceRequest, PollError};

    struct ToggleBrowserBridge {
        connected: AtomicBool,
        has_cookies: AtomicBool,
    }

    impl BridgePort for ToggleBrowserBridge {
        fn poll(&self, _owner: u64, _body: &Value) -> Result<Value, PollError> {
            Ok(json!({"commands": []}))
        }

        fn status(&self, _owner: u64) -> Result<Value, PollError> {
            if self.connected.load(Ordering::Acquire) {
                Ok(json!({
                    "clients": [{
                        "client_id": "ext-live-1",
                        "profile": "Work Chrome",
                        "lastPoll": 1_700_000_000.0,
                    }]
                }))
            } else {
                Ok(json!({ "clients": [] }))
            }
        }

        fn cookie_presence(
            self: Arc<Self>,
            _owner: u64,
            request: CookiePresenceRequest,
        ) -> Result<CookiePresence, PollError> {
            assert_eq!(request.domain, "example.com");
            assert_eq!(request.client_id.as_deref(), Some("ext-live-1"));
            let has_cookies = self.has_cookies.load(Ordering::Acquire);
            Ok(CookiePresence {
                extension: true,
                matched: Vec::new(),
                has_cookies,
            })
        }
    }

    let tmp = new_temp_dir("auth-sources-login");
    let store = Wave8MockStore::new();
    let bridge = Arc::new(ToggleBrowserBridge {
        connected: AtomicBool::new(false),
        has_cookies: AtomicBool::new(false),
    });
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.0.join("data"))
        .with_browser_bridge(Arc::clone(&bridge) as Arc<dyn BridgePort>);
    let admin = make_principal(1, "k-auth-src", &["admin"]);
    let mut json_hdr = HeaderMap::new();
    json_hdr.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    let invoke = |method: Method, path: &'static str, body: &'static [u8]| {
        let routes = Arc::clone(&routes);
        let json_hdr = json_hdr.clone();
        let admin = admin.clone();
        async move {
            let r = routes
                .handle(
                    &method,
                    path,
                    None,
                    &json_hdr,
                    Bytes::from_static(body),
                    Some(&admin),
                    "auth-src-req",
                )
                .await
                .unwrap();
            let status = r.status();
            let bytes = r.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&bytes).unwrap();
            (status, json)
        }
    };

    // 1. Disconnected bridge (no active clients) -> 503 Service Unavailable with code="unavailable".
    let (status, disconnected) = invoke(
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        br#"{"timeout":60}"#,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(disconnected["code"], "unavailable");

    // 2. Connected bridge without cookies -> 200 OK with live_session=false, status="awaiting_login".
    bridge.connected.store(true, Ordering::Release);
    let (status, awaiting) = invoke(
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        br#"{"timeout":60}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{awaiting}");
    assert_eq!(awaiting["meta"]["requestId"], "auth-src-req");
    assert_eq!(awaiting["data"]["ok"], true);
    assert_eq!(awaiting["data"]["domain"], "example.com");
    assert_eq!(awaiting["data"]["client_id"], "ext-live-1");
    assert_eq!(awaiting["data"]["profile"], "Work Chrome");
    assert_eq!(awaiting["data"]["extension"], true);
    assert_eq!(awaiting["data"]["live_session"], false);
    assert_eq!(awaiting["data"]["status"], "awaiting_login");
    assert_eq!(awaiting["data"]["mode"], "browser_extension");

    // 3. Connected bridge with unknown clientId -> 400 Bad Request.
    let (status, bad_client) = invoke(
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        br#"{"clientId":"missing-client"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_client}");
    assert_eq!(bad_client["status"], 400);

    // 4. Connected bridge with live cookies -> 200 OK authenticated AND persists enabled source.
    bridge.has_cookies.store(true, Ordering::Release);
    let (status, authed) = invoke(
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        br#"{"timeout":60}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{authed}");
    assert_eq!(authed["data"]["live_session"], true);
    assert_eq!(authed["data"]["status"], "authenticated");
    assert_eq!(authed["data"]["mode"], "browser_extension");

    let (list_status, list_body) = invoke(Method::GET, "/api/v4/auth-sources", b"").await;
    assert_eq!(list_status, StatusCode::OK, "{list_body}");
    let sources = list_body["data"]["sources"].as_array().expect("sources");
    assert!(
        sources
            .iter()
            .any(|s| s["domain"] == "example.com" && s["enabled"] == true),
        "authenticated login must persist enabled source: {list_body}"
    );
}

#[tokio::test]
async fn wave8_non_v4_routes_and_standalone_zero_upstream_mode() {
    let tmp = new_temp_dir("standalone");
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let project_root = tmp.0.join("checkout");
    let static_root = project_root.join("static");
    let vite = static_root.join("vite");
    std::fs::create_dir_all(&vite).unwrap();
    std::fs::copy(
        repo_root.join("index.html"),
        project_root.join("index.html"),
    )
    .unwrap();
    std::fs::copy(
        repo_root.join("static/admin.html"),
        static_root.join("admin.html"),
    )
    .unwrap();
    std::fs::create_dir_all(static_root.join("icons")).unwrap();
    std::fs::copy(
        repo_root.join("static/icons/tofu.ico"),
        static_root.join("icons/tofu.ico"),
    )
    .unwrap();
    std::fs::copy(
        repo_root.join("static/icons/tofu-welcome.svg"),
        static_root.join("icons/tofu-welcome.svg"),
    )
    .unwrap();
    std::fs::write(
        vite.join("manifest.json"),
        json!({
            "frontend/src/main.ts": {"file": "main.js"},
            "frontend/src/admin.ts": {"file": "admin.js"},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(vite.join("admin.js"), "export {};").unwrap();
    for relative in ["browser_extension", "browser_extension/worker"] {
        let target = project_root.join(relative);
        std::fs::create_dir(&target).unwrap();
        for entry in std::fs::read_dir(repo_root.join(relative)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
            }
        }
    }
    let store = Wave8MockStore::new();
    store.seed_artifact(1, "art-1", "Hello", "html", "<h1>Wave8</h1>");

    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.0.join("data"))
        .with_uploads_dir(tmp.0.join("uploads"))
        .with_project_root(&project_root);

    let token = "tofu_admin_standalone_token_0123456789ab";
    let token_dir = tmp.0.join("data/config");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(token_dir.join(".first_run_token"), format!("{token}\n")).unwrap();
    let mut tokens = HashMap::new();
    tokens.insert(
        token.to_owned(),
        make_principal(1, "k-st", &["admin", "chat"]),
    );
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(MapValidator { tokens }),
        AuthMode::Private,
        false,
    ));

    let host = FrontHost::new(Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root,
        index_file: project_root.join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let srv = tokio::spawn(async move {
        let _ = serve(listener, host, shutdown_rx).await;
    });

    let auth = format!("Bearer {token}");

    let (status, _, body) = send_http_raw(addr, "GET", "/api/ready", &[], b"").await;
    assert_eq!(status, 503);
    let health: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health["checks"]["shell"]["ok"], false);
    std::fs::write(vite.join("main.js"), "export {};").unwrap();

    // 1. Standalone 404 (NEVER 502 Bad Gateway!)
    let (st, _, raw) = send_http_raw(addr, "GET", "/no-such-standalone-page", &[], b"").await;
    assert_eq!(st, 404, "standalone unknown path must return 404, not 502");
    let _ = raw;

    // 2. Retired API majors return 426 with Link header pre-auth!
    let (st, hdrs, raw) = send_http_raw(addr, "GET", "/api/v1/conversations", &[], b"").await;
    assert_eq!(st, 426);
    assert_eq!(
        hdrs.get("link").map(String::as_str),
        Some("</api/v4/meta>; rel=\"latest-version\"")
    );
    let p426: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(p426["upgradeUrl"], json!("/api/v4/meta"));

    // 3. Unauthenticated GET / in Private mode returns 401 Sign-in HTML, authenticated returns 200 HTML
    let (st_unauth, _, body_unauth) = send_http_raw(addr, "GET", "/", &[], b"").await;
    assert_eq!(st_unauth, 401);
    let unauth_html = String::from_utf8_lossy(&body_unauth);
    assert!(unauth_html.contains("Sign in required"));
    assert!(unauth_html.contains("Open Tofu on this device"));
    assert!(unauth_html.contains(&format!("/?token={token}")));
    assert!(!unauth_html.contains(".first_run_token"));

    // The query token installs the session cookie and redirects to the clean URL.
    let login_path = format!("/?token={token}");
    let (st_login, login_headers, _) = send_http_raw(addr, "GET", &login_path, &[], b"").await;
    assert_eq!(st_login, 303);
    let set_cookie = login_headers.get("set-cookie").unwrap();
    assert!(set_cookie.contains(&format!("tofu_session={token}")));
    let (st_cookie, _, _) = send_http_raw(
        addr,
        "GET",
        "/",
        &[("Cookie", &format!("tofu_session={token}"))],
        b"",
    )
    .await;
    assert_eq!(st_cookie, 200);

    let (st_admin, _, _) = send_http_raw(addr, "GET", "/admin", &[], b"").await;
    assert_eq!(st_admin, 200);

    // 4. Health, metrics, docs, artifacts, browser extension ZIP, file transfers
    for (m, p) in [
        ("GET", "/api/health"),
        ("GET", "/api/ready"),
        ("GET", "/health/live"),
        ("GET", "/health/ready"),
        ("GET", "/health/startup"),
        ("GET", "/health/quiescence"),
        ("GET", "/api/openapi.json"),
        ("GET", "/api/openapi.yaml"),
        ("GET", "/api/docs"),
        ("GET", "/api/redoc"),
        ("GET", "/favicon.svg"),
        ("GET", "/login"),
        ("GET", "/dashboard"),
    ] {
        let (st, _, _) = send_http_raw(addr, m, p, &[], b"").await;
        assert_eq!(st, 200, "public non-v4 {m} {p} failed");
    }

    let expected_favicon_ico = std::fs::read(repo_root.join("static/icons/tofu.ico")).unwrap();
    let (st_favicon_ico, hdrs_favicon_ico, body_favicon_ico) =
        send_http_raw(addr, "GET", "/favicon.ico", &[], b"").await;
    assert_eq!(st_favicon_ico, 200);
    assert_eq!(
        hdrs_favicon_ico.get("content-type").map(String::as_str),
        Some("image/x-icon")
    );
    assert_eq!(body_favicon_ico, expected_favicon_ico);

    let expected_favicon_svg =
        std::fs::read(repo_root.join("static/icons/tofu-welcome.svg")).unwrap();
    let (st_favicon_svg, hdrs_favicon_svg, body_favicon_svg) =
        send_http_raw(addr, "GET", "/favicon.svg", &[], b"").await;
    assert_eq!(st_favicon_svg, 200);
    assert_eq!(
        hdrs_favicon_svg.get("content-type").map(String::as_str),
        Some("image/svg+xml; charset=utf-8")
    );
    assert_eq!(body_favicon_svg, expected_favicon_svg);

    let (_, _, json_body) = send_http_raw(addr, "GET", "/api/openapi.json", &[], b"").await;
    let (_, _, yaml_body) = send_http_raw(addr, "GET", "/api/openapi.yaml", &[], b"").await;
    let json: Value = serde_json::from_slice(&json_body).unwrap();
    let yaml: Value = serde_yaml::from_slice(&yaml_body).unwrap();
    assert!(json["components"]["schemas"]["Problem"].is_object());
    let published = &json["paths"]["/api/v4/conversations/{conversationId}/sync"]["get"];
    assert!(published["parameters"].is_array());
    assert!(published["x-tofu-route"].is_null());
    assert!(json["x-tofu-unpublished-routes"].is_null());
    assert!(json == yaml, "published JSON and YAML differ");
    let (head_status, head_headers, head_body) =
        send_http_raw(addr, "HEAD", "/api/openapi.json", &[], b"").await;
    assert_eq!(head_status, 200);
    assert_eq!(head_headers["content-length"], json_body.len().to_string());
    assert!(head_body.is_empty());

    let (st_m, _, m_body) =
        send_http_raw(addr, "GET", "/metrics", &[("Authorization", &auth)], b"").await;
    assert_eq!(st_m, 200);
    assert!(String::from_utf8_lossy(&m_body).contains("tofu_front_host_up 1"));

    let (st_art, hdr_art, art_body) = send_http_raw(
        addr,
        "GET",
        "/api/artifacts/art-1/view",
        &[("Authorization", &auth)],
        b"",
    )
    .await;
    assert_eq!(st_art, 200);
    assert!(hdr_art["content-security-policy"].contains("script-src 'none'"));
    let art_body = std::str::from_utf8(&art_body).unwrap();
    assert!(art_body.starts_with("<!doctype html>"));
    assert!(art_body.contains("<h1>Wave8</h1>"));

    let (st_zip, _, zip_bytes) = send_http_raw(
        addr,
        "GET",
        "/api/browser/download",
        &[("Authorization", &auth)],
        b"",
    )
    .await;
    assert_eq!(st_zip, 200);
    assert!(
        zip_bytes.starts_with(b"PK\x03\x04"),
        "browser extension download must be valid ZIP"
    );

    // Image upload (base64 JSON) -> GET /api/images/{filename}
    let img_req = json!({ "data": TINY_PNG_B64 }).to_string();
    let (st_up, _, up_raw) = send_http_raw(
        addr,
        "POST",
        "/api/images/upload",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        img_req.as_bytes(),
    )
    .await;
    assert_eq!(st_up, 200);
    let up_json: Value = serde_json::from_slice(&up_raw).unwrap();
    let img_url = up_json["url"].as_str().unwrap();
    let (st_get_img, _, got_img) =
        send_http_raw(addr, "GET", img_url, &[("Authorization", &auth)], b"").await;
    assert_eq!(st_get_img, 200);
    assert_eq!(got_img, TINY_PNG);

    let _ = shutdown_tx.send(());
    srv.abort();
}

#[tokio::test]
async fn live_task_stream_reads_indexed_callback_events_and_terminal_checkpoint() {
    use http_body_util::BodyExt;

    let store = Wave8MockStore::new();
    let task = "agent-live";
    store.task_results.lock().unwrap().insert(
        task.into(),
        json!({"task_id":task, "user_id":1, "status":"running"}),
    );
    store.task_events.lock().unwrap().insert(
        task.into(),
        vec![json!({"sequence":1,"event":{"type":"custom_tool_call","callId":"callback-id"}})],
    );
    let owner = make_principal(1, "live-owner", &["tasks"]);
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
    let response = routes
        .handle(
            &Method::GET,
            "/api/v4/tasks/agent-live/stream",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&owner),
            "test-live-stream",
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let timeout = std::time::Duration::from_secs(5);
    let first = tokio::time::timeout(timeout, body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let first = std::str::from_utf8(&first).unwrap();
    assert!(first.starts_with("id: 1\ndata: "));
    let event: Value = serde_json::from_str(
        first
            .lines()
            .nth(1)
            .unwrap()
            .strip_prefix("data: ")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        event,
        json!({"type":"custom_tool_call","callId":"callback-id","seq":1})
    );

    // Older tasks can have terminal records without a matching event.
    store.task_results.lock().unwrap().insert(
        task.into(),
        json!({"task_id":task, "user_id":1, "status":"done", "content":"finished"}),
    );
    let remaining = tokio::time::timeout(timeout, body.collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert_eq!(
        serde_json::from_str::<Value>(
            std::str::from_utf8(&remaining)
                .unwrap()
                .strip_prefix("data: ")
                .unwrap()
        )
        .unwrap(),
        json!({"type":"done","status":"done","content":"finished"}),
    );
}
#[tokio::test]
async fn paper_report_lookup_reconnects_only_the_exact_native_run() {
    use http_body_util::BodyExt;

    let exchange = Arc::new(ChatExchange::default());
    let provider = spawn_mock_external_http_server(
        "# Native report\n\nThe local provider completed this report.",
        Some(exchange.clone()),
    )
    .await;
    let store = Wave8MockStore::new();
    store.set_mock_provider(&format!("http://{provider}"));
    let dir = new_temp_dir("paper-report-live-lookup");
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(dir.0.join("data"))
        .with_task_execution(Arc::new(LoopbackHeadlessExecutionPort));
    let owner = make_principal(1, "paper-owner", &["admin"]);
    let foreign = make_principal(2, "other-paper-owner", &["admin"]);
    let mut other_tenant = owner.clone();
    other_tenant.tenant_id = Some("other".to_owned());
    let hash = "a7cb2c8516a84065b9005ec4aee67491";
    store.records.lock().unwrap().insert(
        ("paper-report-fixture".into(), format!("1:{hash}:en")),
        (
            json!({"report":{"lang":"en","report":"# Earlier saved paper","meta":{}},"siblings":[]}),
            1,
        ),
    );

    async fn post(
        routes: &NativeRoutes,
        principal: &AuthContext,
        path: &str,
        body: Value,
    ) -> Value {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        let response = routes
            .handle(
                &Method::POST,
                path,
                None,
                &headers,
                Bytes::from(body.to_string()),
                Some(principal),
                "paper-live-fixture",
            )
            .await
            .expect("native Paper route");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice::<Value>(&bytes).unwrap()["data"].clone()
    }

    let started = post(
        &routes,
        &owner,
        "/api/v4/paper/report/start",
        json!({"paper_hash":hash,"lang":"en","text":"An isolated paper fixture","model":"mock-gpt"}),
    )
    .await;
    let task_id = started["task_id"].as_str().unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        exchange.started.notified(),
    )
    .await
    .expect("real native task must reach the local provider");

    let lookup_path = "/api/v4/paper/report/lookup";
    let data = json!({"paper_hash":hash,"lang":"en","include_cache":true});
    let connected = post(&routes, &owner, lookup_path, data.clone()).await;
    assert_eq!(
        connected,
        json!({"task_id":task_id,"status":"running","paper_hash":hash})
    );
    assert_eq!(
        post(&routes, &foreign, lookup_path, data.clone()).await,
        json!({"ok":false})
    );
    assert_eq!(
        post(
            &routes,
            &other_tenant,
            lookup_path,
            json!({"paper_hash":hash,"lang":"en"}),
        )
        .await,
        json!({"ok":false})
    );
    assert_eq!(
        post(
            &routes,
            &owner,
            lookup_path,
            json!({"paper_hash":hash,"lang":"zh","include_cache":true})
        )
        .await,
        json!({"ok": false}),
    );

    let query = format!("task_id={task_id}");
    for unauthorized in [&foreign, &other_tenant] {
        let response = routes
            .handle(
                &Method::GET,
                "/api/v4/paper/report/poll",
                Some(&query),
                &HeaderMap::new(),
                Bytes::new(),
                Some(unauthorized),
                "paper-live-fixture",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    exchange.release.notify_one();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let response = routes
            .handle(
                &Method::GET,
                "/api/v4/paper/report/poll",
                Some(&query),
                &HeaderMap::new(),
                Bytes::new(),
                Some(&owner),
                "paper-live-fixture",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice::<Value>(&bytes).unwrap();
        let snapshot = &value["data"];
        if snapshot["status"] == "done" {
            assert_eq!(
                snapshot["report"],
                "# Native report\n\nThe local provider completed this report."
            );
            assert_eq!(snapshot["workerActive"], false);
            break;
        }
        assert_eq!(snapshot["status"], "running", "{snapshot}");
        assert!(
            tokio::time::Instant::now() < deadline,
            "paper report background task did not finish: {snapshot}"
        );
        tokio::task::yield_now().await;
    }
    let cached = post(&routes, &owner, lookup_path, data).await;
    assert_eq!(cached["cached"], true);
    assert_eq!(cached["report"], "# Earlier saved paper");

    let terminal = post(
        &routes,
        &owner,
        lookup_path,
        json!({"paper_hash":hash,"lang":"en"}),
    )
    .await;
    assert_eq!(
        terminal,
        json!({"task_id":task_id,"status":"done","paper_hash":hash})
    );
    assert_eq!(exchange.calls.load(Ordering::SeqCst), 1);
}

/// Loopback-only test `TaskExecutionPort` exercising the unified
/// `execute_headless_text` boundary inside `tofu-front-host` integration tests.
struct LoopbackHeadlessExecutionPort;

impl tofu_front_host::routes::execution::TaskExecutionPort for LoopbackHeadlessExecutionPort {
    fn start_task(
        &self,
        _owner_user_id: i64,
        _body: &Value,
    ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
        Err(
            tofu_front_host::routes::execution::TaskExecutionFailure::new(
                StatusCode::NOT_IMPLEMENTED,
                "unsupported",
                "Unsupported",
                "test stub",
            ),
        )
    }

    fn abort_task(
        &self,
        _owner_user_id: i64,
        _task_id: &str,
    ) -> Result<Value, tofu_front_host::routes::execution::TaskExecutionFailure> {
        Err(
            tofu_front_host::routes::execution::TaskExecutionFailure::new(
                StatusCode::NOT_IMPLEMENTED,
                "unsupported",
                "Unsupported",
                "test stub",
            ),
        )
    }

    fn execute_headless_text(
        &self,
        _owner_user_id: i64,
        request: tofu_front_host::routes::execution::HeadlessTextRequest,
    ) -> tofu_front_host::routes::execution::HeadlessTextFuture<'_> {
        Box::pin(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let base = request.target.base_url.trim_end_matches('/');
            let endpoint_path = if request.target.protocol == "responses" {
                "/responses"
            } else {
                "/chat/completions"
            };
            let url = if base.ends_with(endpoint_path) {
                base.to_owned()
            } else {
                format!("{base}{endpoint_path}")
            };
            let stripped = url.strip_prefix("http://").ok_or_else(|| {
                tofu_front_host::routes::execution::TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "loopback_only",
                    "Loopback test port",
                    "Expected http:// loopback target",
                )
            })?;
            let (host_port, req_path) = match stripped.find('/') {
                Some(pos) => (&stripped[..pos], &stripped[pos..]),
                None => (stripped, "/"),
            };
            let mut messages = Vec::new();
            if let Some(sys) = request.system_prompt.as_deref() {
                messages.push(json!({"role": "system", "content": sys}));
            }
            messages.extend(request.messages);
            let wire_model = if request.target.wire_model.is_empty() {
                request.target.model_id.clone()
            } else {
                request.target.wire_model.clone()
            };
            let body_json = if request.target.protocol == "responses" {
                json!({
                    "model": wire_model,
                    "input": messages,
                    "max_output_tokens": request.max_output_tokens.unwrap_or(4096),
                })
            } else {
                json!({
                    "model": wire_model,
                    "messages": messages,
                    "stream": false,
                    "max_tokens": request.max_output_tokens.unwrap_or(4096),
                })
            };
            let body_bytes = serde_json::to_vec(&body_json).unwrap();
            let req_head = format!(
                "POST {req_path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            );
            let mut cancel = request.cancel;
            if cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Ok(None);
            }
            let mut stream = tokio::net::TcpStream::connect(host_port)
                .await
                .map_err(|e| {
                    tofu_front_host::routes::execution::TaskExecutionFailure::new(
                        StatusCode::BAD_GATEWAY,
                        "connect_failed",
                        "Connect failed",
                        e.to_string(),
                    )
                })?;
            stream.write_all(req_head.as_bytes()).await.map_err(|e| {
                tofu_front_host::routes::execution::TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "write_failed",
                    "Write failed",
                    e.to_string(),
                )
            })?;
            stream.write_all(&body_bytes).await.map_err(|e| {
                tofu_front_host::routes::execution::TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "write_failed",
                    "Write failed",
                    e.to_string(),
                )
            })?;
            let mut raw = Vec::new();
            let read_done = if let Some(rx) = cancel.as_mut() {
                tokio::select! {
                    biased;
                    _ = rx.wait_for(|v| *v) => {
                        drop(stream);
                        return Ok(None);
                    }
                    res = stream.read_to_end(&mut raw) => res,
                }
            } else {
                stream.read_to_end(&mut raw).await
            };
            read_done.map_err(|e| {
                tofu_front_host::routes::execution::TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "read_failed",
                    "Read failed",
                    e.to_string(),
                )
            })?;
            let raw_str = String::from_utf8_lossy(&raw);
            let (head, resp_body) = raw_str.split_once("\r\n\r\n").unwrap_or(("", ""));
            let status_code = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(502);
            if !(200..300).contains(&status_code) {
                return Err(
                    tofu_front_host::routes::execution::TaskExecutionFailure::new(
                        StatusCode::BAD_GATEWAY,
                        "upstream_http",
                        "Upstream HTTP",
                        format!("Upstream HTTP {status_code}"),
                    ),
                );
            }
            let parsed: Value = serde_json::from_str(resp_body).unwrap_or_else(|_| json!({}));
            let text = parsed["choices"][0]["message"]["content"]
                .as_str()
                .or_else(|| parsed["output_text"].as_str())
                .or_else(|| parsed["output"][0]["content"][0]["text"].as_str())
                .unwrap_or("")
                .to_owned();
            Ok(Some(
                tofu_front_host::routes::execution::HeadlessTextResponse {
                    text,
                    model: request.target.model_id,
                    input_tokens: parsed["usage"]["prompt_tokens"].as_i64().unwrap_or(0),
                    output_tokens: parsed["usage"]["completion_tokens"].as_i64().unwrap_or(0),
                },
            ))
        })
    }
}

#[tokio::test]
async fn paper_pipeline_preserves_full_text_without_truncation_and_survives_restart() {
    use http_body_util::BodyExt;

    let exchange = Arc::new(ChatExchange::default());
    exchange.release.notify_one();
    let provider =
        spawn_mock_external_http_server("Complete untruncated answer", Some(exchange.clone()))
            .await;
    let store = Wave8MockStore::new();
    store.set_mock_provider(&format!("http://{provider}"));
    let dir = new_temp_dir("paper-durable-untruncated");
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(dir.0.join("data"))
        .with_task_execution(Arc::new(LoopbackHeadlessExecutionPort));
    let owner = make_principal(1, "paper-owner", &["admin"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    // Paper text > 15,000 chars with a tail sentinel past the old 12,000-char cutoff.
    let sentinel = "TAIL_MARKER_PAST_12000_CHARS";
    let long_text = format!("{}{sentinel}", "A".repeat(15_000));
    let body = serde_json::to_vec(&json!({
        "paper_hash": "0123456789abcdef0123456789abcdef",
        "question": "What is at the end?",
        "text": long_text,
        "model": "mock-gpt",
    }))
    .unwrap();
    let resp = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/qa/start",
            None,
            &headers,
            Bytes::from(body),
            Some(&owner),
            "paper-untruncated",
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let started: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let task_id = started["data"]["task_id"].as_str().unwrap().to_owned();

    // Poll until finished using a brand-new NativeRoutes instance (simulating restart!).
    let restarted = NativeRoutes::with_store(store.clone()).with_data_dir(dir.0.join("data"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let poll = restarted
            .handle(
                &Method::GET,
                "/api/v4/paper/qa/poll",
                Some(&format!("task_id={task_id}")),
                &HeaderMap::new(),
                Bytes::new(),
                Some(&owner),
                "paper-untruncated-poll",
            )
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::OK);
        let payload: Value =
            serde_json::from_slice(&poll.into_body().collect().await.unwrap().to_bytes()).unwrap();
        if payload["data"]["status"] == "done" {
            assert_eq!(payload["data"]["content"], "Complete untruncated answer");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::task::yield_now().await;
    }

    // Verify the model received the full text past 12,000 chars.
    let sent = exchange.request.lock().unwrap().clone().unwrap();
    let sent_str = sent["messages"].to_string();
    assert!(
        sent_str.contains(sentinel),
        "paper QA prompt must not truncate past 12,000 chars"
    );
}

#[path = "native_routes_wave8/paper_stop.rs"]
mod paper_stop;
