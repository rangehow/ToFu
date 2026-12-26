//! Comprehensive integration tests for Phase 5 Strangler Highway Wave 7
//! domains, write expansion, and mechanical endpoint coverage audit.

use http::header::{CONTENT_TYPE, ETAG, IF_MATCH};
use http::{HeaderMap, Method, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
#[path = "native_routes_wave7/adapter_status.rs"]
mod adapter_status;
#[path = "support/colab_allocation.rs"]
mod colab_allocation;
#[path = "native_routes_wave7/desktop_presence.rs"]
mod desktop_presence;
#[cfg(target_os = "linux")]
#[path = "native_routes_wave7/public_page.rs"]
mod public_page;
#[path = "support/strict_storage.rs"]
mod strict_storage;
#[cfg(target_os = "linux")]
#[path = "native_routes_wave7/tcp_forward.rs"]
mod tcp_forward;

#[derive(Default)]
struct Wave7MockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    resource_receipts: Mutex<HashMap<String, (Map<String, Value>, Value)>>,
    lose_resource_receipt: AtomicBool,
    lose_workspace_write_clear: AtomicBool,
    model_routing: Mutex<BTreeMap<(i64, String), Value>>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    orch_defs: Mutex<HashMap<(i64, String), Value>>,
    orch_clock: AtomicUsize,
    allow_census_fallback: bool,
}

impl Wave7MockStore {
    fn new() -> Arc<Self> {
        let s = Self::default();
        s.orch_clock.store(1_700_000_000_000, Ordering::SeqCst);
        Arc::new(s)
    }

    fn new_for_census() -> Arc<Self> {
        let mut s = Self::default();
        s.orch_clock.store(1_700_000_000_000, Ordering::SeqCst);
        s.allow_census_fallback = true;
        Arc::new(s)
    }

    fn seed_conversation(&self, owner: i64, id: &str, conv: Value) {
        self.conversations
            .lock()
            .unwrap()
            .insert((owner, id.to_owned()), conv);
    }
}

impl ApiStoragePort for Wave7MockStore {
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
                if matches!(
                    ns,
                    "project.coordination.binding.v1"
                        | "router.instruction.v1"
                        | "router.instruction.application.v1"
                        | "router.portfolio.opportunity.v1"
                ) {
                    let after_key = payload["after_key"].as_str().unwrap_or_default();
                    items.retain(|item| item["key"].as_str().is_some_and(|key| key > after_key));
                    items.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
                    if let Some(limit) = payload["limit"]
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                    {
                        items.truncate(limit);
                    }
                    return Ok(json!(items));
                }
                if matches!(
                    ns,
                    "desktop.node.v1"
                        | "resource_fabric.ssh_observation.v1"
                        | tofu_contracts::desktop_device_waits::WAITS
                        | tofu_contracts::desktop_device_waits::PENDING
                        | "automation.definitions.v1"
                        | "automation.targets.v1"
                ) {
                    return Ok(json!(items));
                }
                Ok(json!(items))
            }
            "model_routing.get" => Ok(self
                .model_routing
                .lock()
                .unwrap()
                .get(&(
                    owner,
                    payload["tenant_id"].as_str().unwrap_or_default().into(),
                ))
                .cloned()
                .unwrap_or(Value::Null)),
            "model_routing.secret.get" | "tenant_user.get" => Ok(Value::Null),
            "tenant_user.list" => Ok(json!([])),
            "tenant.user.list" => Ok(json!([])),
            "tenant.user.get" => Ok(Value::Null),
            "event.bounds" => Ok(json!({
                "retained_count": 0, "base_cursor": 0, "next_cursor": 0
            })),
            "event.list" => Ok(json!([])),
            "billing.wallet.get" => Ok(json!({
                "user_id": payload["user_id"],
                "balance_micro": 5_000,
                "currency": "CREDIT",
                "low_balance_alert_micro": 0,
                "updated_at": 0,
            })),
            "billing.ledger.list" | "billing.payment.list" | "billing.redeem_codes.list" => {
                Ok(json!([]))
            }
            "conversation.list" => {
                let guard = self.conversations.lock().unwrap();
                let rows: Vec<Value> = guard
                    .iter()
                    .filter(|((o, _), _)| *o == owner)
                    .map(|(_, v)| v.clone())
                    .collect();
                Ok(json!({
                    "items": rows,
                    "total_count": rows.len(),
                    "has_more": false
                }))
            }
            "conversation.get" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                let guard = self.conversations.lock().unwrap();
                Ok(guard
                    .get(&(owner, cid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.get"
            | "attempt.get"
            | "turn.attempt.get"
            | "scheduler.task.get"
            | "task_result.get"
            | "orch_run.get"
            | "orchestration.run.get"
            | "knowledge.document.get"
            | "paper.document.get"
            | "daily_report.get" => Ok(Value::Null),
            "orchestration.definition.get" => {
                let id = payload
                    .get("orchestration_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let guard = self.orch_defs.lock().unwrap();
                Ok(guard
                    .get(&(owner, id.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "worker_job.active.list" | "oauth_token.list" | "daily_report.list" => Ok(json!([])),
            "task_results.cost_experiment_scan" => Ok(json!({
                "records": [], "invalid": 0, "scanned": 0, "capped": false, "exhausted": true, "next_cursor": "",
            })),
            "research.directions.list" => Ok(json!([])),
            "turn.sync.snapshot" => Ok(json!({
                "syncSequence": 0,
                "authorityEpoch": "0000000000000000",
                "headDigest": null,
                "turns": []
            })),
            "system.health" => Ok(json!({ "ready": true })),
            "system.metrics" => Ok(json!({})),
            "system.schema_version" => Ok(json!({ "version": 71 })),
            "log_aggregate.query" => Ok(json!({ "rows": [], "total": 0 })),
            "task_results.replay_get" => {
                if payload.get("key").and_then(Value::as_str) == Some("missing-status") {
                    Ok(json!({}))
                } else {
                    Ok(Value::Null)
                }
            }
            other if self.allow_census_fallback => Ok(strict_storage::known_query_fallback(other)),
            other => panic!(
                "Wave7MockStore strict mode: unexpected storage query {other:?} (payload={payload:?}); \
                 handle explicitly in mock or use Wave7MockStore::new_for_census() only for full-index census audits"
            ),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        strict_storage::assert_command_operation(operation);
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "model_routing.commit" => {
                let command = command_id.expect("model cutover command receipt");
                let mut receipts = self.resource_receipts.lock().unwrap();
                if let Some((prior, reply)) = receipts.get(command) {
                    assert_eq!(
                        prior, payload,
                        "model route replay uses the same reviewed payload"
                    );
                    return Ok(reply.clone());
                }
                let key = (owner, payload["tenant_id"].as_str().unwrap().into());
                let mut authority = self.model_routing.lock().unwrap();
                let revision = authority
                    .get(&key)
                    .and_then(|current| current["revision"].as_i64())
                    .unwrap_or(0);
                if payload["expected_revision"] != revision {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "model routing revision changed",
                        false,
                        None,
                        None,
                    ));
                }
                assert_eq!(payload["document"]["revision"], revision + 1);
                let reply = json!({"revision":revision + 1});
                authority.insert(
                    key,
                    json!({"revision":revision + 1,"document":payload["document"]}),
                );
                receipts.insert(command.into(), (payload.clone(), reply.clone()));
                if self.lose_resource_receipt.swap(false, Ordering::SeqCst) {
                    return Err(RouteStorageError::new(
                        "database_timeout",
                        "Simulated lost model cutover reply",
                        true,
                        None,
                        None,
                    ));
                }
                Ok(reply)
            }
            "record.put" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if ns == tofu_contracts::desktop_pairing::RECORDS
                    && payload.contains_key(tofu_contracts::desktop_pairing::DETACH)
                {
                    return Ok(json!({ "revoked": false }));
                }
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                if ns == "resource_fabric.workspace_write.v1"
                    && val["pending"].is_null()
                    && self
                        .lose_workspace_write_clear
                        .swap(false, Ordering::SeqCst)
                {
                    return Err(RouteStorageError::new(
                        "database_timeout",
                        "Simulated lost workspace write cleanup",
                        true,
                        None,
                        None,
                    ));
                }
                let resource_apply =
                    command_id.filter(|id| id.starts_with("resource-change-apply:"));
                let mut receipts = self.resource_receipts.lock().unwrap();
                if let Some((prior, receipt)) = resource_apply.and_then(|id| receipts.get(id)) {
                    assert_eq!(
                        prior, payload,
                        "the replay must preserve the approved payload"
                    );
                    return Ok(receipt.clone());
                }
                let mut guard = self.records.lock().unwrap();
                let current = guard
                    .get(&(ns.clone(), key.clone()))
                    .map_or(0, |(_, version)| *version);
                if payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .is_some_and(|expected| expected != current)
                {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "Storage record version conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let next_ver = current + 1;
                guard.insert((ns, key.clone()), (val.clone(), next_ver));
                let receipt = json!({ "key": key, "ok": true, "version": next_ver, "value": val });
                if let Some(id) = resource_apply {
                    receipts.insert(id.into(), (payload.clone(), receipt.clone()));
                    if self.lose_resource_receipt.swap(false, Ordering::SeqCst) {
                        return Err(RouteStorageError::new(
                            "database_timeout",
                            "Simulated lost apply reply",
                            true,
                            None,
                            None,
                        ));
                    }
                }
                Ok(receipt)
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
                Ok(json!({ "deleted": existed }))
            }
            "orchestration.definition.create" => {
                let id = payload
                    .get("orchestration_id")
                    .and_then(Value::as_str)
                    .unwrap_or("orch_1")
                    .to_owned();
                let def = payload.get("definition").cloned().unwrap_or(json!({}));
                let name = def
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let ts = self.orch_clock.fetch_add(10, Ordering::SeqCst) as i64;
                let mut guard = self.orch_defs.lock().unwrap();
                if guard.contains_key(&(owner, id.clone())) {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "already exists",
                        false,
                        None,
                        None,
                    ));
                }
                let entry = json!({
                    "id": id,
                    "name": name,
                    "definition": def,
                    "createdAt": ts,
                    "updatedAt": ts,
                });
                guard.insert((owner, id), entry.clone());
                Ok(entry)
            }
            "orchestration.definition.update" => {
                let id = payload
                    .get("orchestration_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let expected = payload
                    .get("expected_updated_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let mut guard = self.orch_defs.lock().unwrap();
                let Some(cur) = guard.get(&(owner, id.clone())).cloned() else {
                    return Ok(json!({
                        "entry": null,
                        "conflict": false,
                        "current_updated_at": null,
                        "deleted": false,
                    }));
                };
                let cur_ver = cur.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
                if cur_ver != expected {
                    return Ok(json!({
                        "entry": null,
                        "conflict": true,
                        "current_updated_at": cur_ver,
                        "deleted": false,
                    }));
                }
                let def = payload.get("definition").cloned().unwrap_or(json!({}));
                let name = def
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let next_ts =
                    (self.orch_clock.fetch_add(10, Ordering::SeqCst) as i64).max(cur_ver + 1);
                let created_at = cur
                    .get("createdAt")
                    .and_then(Value::as_i64)
                    .unwrap_or(cur_ver);
                let updated = json!({
                    "id": id,
                    "name": name,
                    "definition": def,
                    "createdAt": created_at,
                    "updatedAt": next_ts,
                });
                guard.insert((owner, id), updated.clone());
                Ok(json!({
                    "entry": updated,
                    "conflict": false,
                    "current_updated_at": next_ts,
                    "deleted": false,
                }))
            }
            "system.backup" => Ok(json!({ "ok": true, "path": payload.get("destination_dir") })),
            "system.reclaim" => Ok(json!({ "ok": true })),
            "timer.cancel" => Ok(json!({ "changed": true })),
            "paper.library.put" => Ok(json!({ "saved": true })),
            other if self.allow_census_fallback => {
                Ok(strict_storage::known_command_fallback(other))
            }
            other => panic!(
                "Wave7MockStore strict mode: unexpected storage command {other:?} (payload={payload:?}); \
                 handle explicitly in mock or use Wave7MockStore::new_for_census() only for full-index census audits"
            ),
        }
    }
}

struct TestValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for TestValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

fn make_principal(owner: i64, key_id: &str, scopes: &[&str], via_open_mode: bool) -> AuthContext {
    let mut set = BTreeSet::new();
    for s in scopes {
        set.insert((*s).to_owned());
    }
    AuthContext {
        key_id: key_id.to_owned(),
        name: key_id.to_owned(),
        scopes: set,
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: Some("default".to_owned()),
    }
}

fn fill_path_params(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('>') {
            let spec = &after[..end];
            if spec == "int:year" {
                out.push_str("2026");
            } else if spec.starts_with("int:") {
                out.push('1');
            } else if spec.contains("doc") {
                out.push_str(&"a".repeat(64));
            } else if spec.contains("build") {
                out.push_str(&"b".repeat(32));
            } else if spec.contains("date") {
                out.push_str("2026-01-01");
            } else if spec.contains("path:") {
                out.push_str("a/b");
            } else {
                out.push_str("test-id-1");
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

async fn read_http_response(stream: &mut TcpStream) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF reading headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let header_text = String::from_utf8_lossy(&raw[..header_end - 4]);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let mut body = raw[header_end..].to_vec();
    if let Some(cl) = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
    {
        while body.len() < cl {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        body.truncate(cl);
    }
    (status, headers, body)
}

async fn send_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, HashMap<String, String>, Value) {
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
        stream.write_all(body).await.unwrap();
    }
    let (status, headers, resp_body) = read_http_response(&mut stream).await;
    let parsed: Value = serde_json::from_slice(&resp_body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&resp_body).into_owned()));
    (status, headers, parsed)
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
    let dir = std::env::temp_dir().join(format!("tofu-w7-test-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDirGuard(dir)
}

fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        let len = data.len() as u32;
        // Local file header
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // crc
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    // EOCD
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn audit_mock_accepts_an_unversioned_document_write() {
    let store = Wave7MockStore::new();
    let identity = json!({"namespace":"audit.test","key":"unversioned"});
    let mut request = identity.as_object().unwrap().clone();
    request.insert("value".into(), json!({"document":"persisted"}));
    let receipt = store.command("record.put", &request, None).unwrap();
    assert_eq!(receipt["version"], 1);
    let stored = store
        .query("record.get", identity.as_object().unwrap())
        .unwrap();
    assert_eq!(stored["value"], request["value"]);
}

#[tokio::test]
async fn audit_mock_lists_desktop_waits_in_the_native_array_shape() {
    let store = Wave7MockStore::new();
    let generic = json!({"namespace":"audit.test","prefix":"1:"});
    assert_eq!(
        store
            .query("record.list", generic.as_object().unwrap())
            .unwrap(),
        json!([])
    );
    let routes = NativeRoutes::with_store(store);
    let admin = make_principal(1, "audit-key", &["admin"], false);
    for query in [None, Some("includeClosed=true")] {
        let response = routes
            .handle(
                &Method::GET,
                "/api/v4/desktop/device-waits",
                query,
                &HeaderMap::new(),
                bytes::Bytes::new(),
                Some(&admin),
                "device-wait-audit",
            )
            .await
            .expect("desktop wait route");
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn audit_mock_lists_router_records_in_the_native_array_shape() {
    let routes = NativeRoutes::with_store(Wave7MockStore::new());
    let admin = make_principal(1, "audit-key", &["admin"], false);
    for path in [
        "/api/v4/router/projects",
        "/api/v4/router/office",
        "/api/v4/router/office/payroll",
        "/api/v4/router/instructions",
        "/api/v4/router/portfolio",
    ] {
        let response = routes
            .handle(
                &Method::GET,
                path,
                None,
                &HeaderMap::new(),
                bytes::Bytes::new(),
                Some(&admin),
                "router-binding-audit",
            )
            .await
            .expect("native Router read");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn audit_mock_uses_native_billing_account_response_shapes() {
    let routes = NativeRoutes::with_store(Wave7MockStore::new());
    let admin = make_principal(1, "audit-key", &["admin"], false);
    for path in [
        "/api/v4/billing/wallet",
        "/api/v4/billing/ledger",
        "/api/v4/billing/payments",
        "/api/v4/billing/redeem-codes",
    ] {
        let response = routes
            .handle(
                &Method::GET,
                path,
                None,
                &HeaderMap::new(),
                bytes::Bytes::new(),
                Some(&admin),
                "billing-shape-audit",
            )
            .await
            .expect("native billing read");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn audit_mock_lists_automation_records_in_the_native_array_shape() {
    let routes = NativeRoutes::with_store(Wave7MockStore::new());
    let admin = make_principal(1, "audit-key", &["admin"], false);
    for path in [
        "/api/v4/automations/definitions",
        "/api/v4/automations/projects",
    ] {
        let response = routes
            .handle(
                &Method::GET,
                path,
                None,
                &HeaderMap::new(),
                bytes::Bytes::new(),
                Some(&admin),
                "automation-read-audit",
            )
            .await
            .expect("native automation list");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn task_abort_refuses_a_replay_record_without_status() {
    let routes = NativeRoutes::with_store(Wave7MockStore::new());
    let admin = make_principal(1, "audit-key", &["admin"], false);
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/tasks/missing-status/abort",
            None,
            &HeaderMap::new(),
            bytes::Bytes::new(),
            Some(&admin),
            "missing-status",
        )
        .await
        .expect("task abort belongs to native routes");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn audit_endpoint_coverage_inventory() {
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

    let tmp = new_temp_dir("audit");
    // Mutation probes, including update/start, must stay in the fixture.
    let project_root = tmp.0.join("project");
    std::fs::create_dir(&project_root).unwrap();
    let audit_store = Wave7MockStore::new_for_census();
    let routes = NativeRoutes::with_store(audit_store.clone())
        .with_data_dir(tmp.0.join("data"))
        .with_logs_dir(tmp.0.join("logs"))
        .with_uploads_dir(tmp.0.join("uploads"))
        .with_project_root(project_root);

    let admin = make_principal(1, "audit-key", &["admin"], false);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let peer = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let mut total_v4 = 0usize;
    let mut native_reads = 0usize;
    let mut native_writes = 0usize;
    let mut claimed_only_writes = 0usize;
    let mut streamed_reads = 0usize;
    let mut observed_statuses = BTreeMap::<u16, usize>::new();
    let mut server_error_responses = Vec::new();
    let mut accepted_unavailable = 0usize;
    let mut record_status = |method: &str, path: &str, status: u16| {
        *observed_statuses.entry(status).or_default() += 1;
        if (500..600).contains(&status) {
            if strict_storage::expected_environment_refusal(status, path) {
                accepted_unavailable += 1;
            } else {
                server_error_responses.push((method.to_owned(), path.to_owned(), status));
            }
        }
    };
    let mut unmigrated_by_owner: BTreeMap<String, Vec<(String, String, String)>> = BTreeMap::new();

    for ep in endpoints {
        let path = ep["path"].as_str().unwrap();
        if !path.starts_with("/api/v4/") {
            continue;
        }
        total_v4 += 1;
        let method_str = ep["method"].as_str().unwrap();
        let method: Method = method_str.parse().unwrap();
        let owner = ep["owner"].as_str().unwrap_or("?").to_owned();
        let handler = ep["handler"].as_str().unwrap_or("?").to_owned();
        let concrete = fill_path_params(path);

        if method == Method::GET
            && (path == "/api/v4/conversation-events"
                || path == "/api/v4/conversations/<conversation_id>/events"
                || path == "/api/v4/conversations/<conv_id>/terminal/ws")
        {
            // FrontHost owns the streaming/WebSocket response outside the mocked NativeRoutes.
            native_reads += 1;
            streamed_reads += 1;
            continue;
        }

        if method == Method::GET {
            let res = routes
                .handle_with_peer(
                    &method,
                    &concrete,
                    None,
                    &headers,
                    bytes::Bytes::new(),
                    peer,
                    Some(&admin),
                    "audit-req",
                )
                .await;
            if let Some(response) = res {
                record_status(method_str, path, response.status().as_u16());
                native_reads += 1;
            } else {
                unmigrated_by_owner.entry(owner).or_default().push((
                    method_str.to_owned(),
                    path.to_owned(),
                    handler,
                ));
            }
        } else {
            let claimed = routes.claims_mutation(&method, &concrete);
            if claimed {
                let res = routes
                    .handle_with_peer(
                        &method,
                        &concrete,
                        None,
                        &headers,
                        bytes::Bytes::from_static(b"{}"),
                        peer,
                        Some(&admin),
                        "audit-req",
                    )
                    .await;
                if let Some(response) = res {
                    record_status(method_str, path, response.status().as_u16());
                    native_writes += 1;
                } else {
                    claimed_only_writes += 1;
                    unmigrated_by_owner
                        .entry(format!("{owner} [CLAIMED-NONE]"))
                        .or_default()
                        .push((method_str.to_owned(), path.to_owned(), handler));
                }
            } else {
                unmigrated_by_owner.entry(owner).or_default().push((
                    method_str.to_owned(),
                    path.to_owned(),
                    handler,
                ));
            }
        }
    }

    let native_total = native_reads + native_writes;
    eprintln!(
        "\n=== AUDIT: total_v4={total_v4} | native={native_total} ({native_reads}R, {native_writes}W) | claimed_none={claimed_only_writes} | unmigrated={} ===",
        total_v4 - native_total
    );
    eprintln!(
        "  Mocked response statuses: {observed_statuses:?}; separately mounted streams: {streamed_reads}; accepted environment refusals: {accepted_unavailable}"
    );
    assert!(
        !audit_store.records.is_poisoned() && !audit_store.resource_receipts.is_poisoned(),
        "Route response counts are invalid after a mock storage panic",
    );
    for (method, path, status) in &server_error_responses {
        eprintln!("    {method:6} {path} [{status} with the inventory fixture]");
    }
    assert!(
        server_error_responses.is_empty(),
        "endpoint registration must not answer 5xx with the inventory fixture"
    );
    assert_eq!(
        observed_statuses.values().sum::<usize>() + streamed_reads,
        native_total
    );
    for (owner, list) in &unmigrated_by_owner {
        eprintln!("  {owner} ({}):", list.len());
        for (m, p, h) in list {
            eprintln!("    {m:6} {p}  [{h}]");
        }
    }
    assert_eq!(
        claimed_only_writes, 0,
        "claimed mutation routes returned None: {unmigrated_by_owner:?}"
    );
    assert_eq!(
        native_total, total_v4,
        "every documented /api/v4 endpoint must answer natively; got {native_total}/{total_v4}: {unmigrated_by_owner:?}"
    );
}

#[tokio::test]
async fn wave7_orchestration_crud_and_validate_native_zero_upstream() {
    let tmp = new_temp_dir("orch");
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.0.join("data"))
        .with_logs_dir(tmp.0.join("logs"))
        .with_uploads_dir(tmp.0.join("uploads"));

    let owner1 = make_principal(1, "session", &["admin"], false);
    let owner2 = make_principal(2, "session", &["admin"], false);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    // 1. Validate valid DAG natively (200 valid: true)
    let valid_def = json!({
        "name": "Wave7 Flow",
        "nodes": [{"id": "n1", "kind": "start"}, {"id": "n2", "kind": "end"}],
        "edges": [{"from": "n1", "to": "n2"}],
    });
    let resp = routes
        .handle(
            &Method::POST,
            "/api/v4/orchestrations/validate",
            None,
            &headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"definition": valid_def})).unwrap()),
            Some(&owner1),
            "r1",
        )
        .await
        .expect("validate valid DAG");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["data"]["valid"], json!(true));

    // 2. Validate cyclic DAG natively (200 valid: false)
    let cyclic = json!({
        "nodes": [{"id": "a"}, {"id": "b"}],
        "edges": [{"from": "a", "to": "b"}, {"from": "b", "to": "a"}],
    });
    let resp = routes
        .handle(
            &Method::POST,
            "/api/v4/orchestrations/validate",
            None,
            &headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"definition": cyclic})).unwrap()),
            Some(&owner1),
            "r2",
        )
        .await
        .expect("validate cyclic DAG");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["data"]["valid"], json!(false));

    // 3. Create orchestration definition natively (201 + strong ETag)
    let create_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/orchestrations",
            None,
            &headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"definition": valid_def})).unwrap()),
            Some(&owner1),
            "r3",
        )
        .await
        .expect("create def");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let etag = create_resp
        .headers()
        .get(ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let body = http_body_util::BodyExt::collect(create_resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let created: Value = serde_json::from_slice(&body).unwrap();
    let orch_id = created["data"]["id"].as_str().unwrap().to_owned();

    // 4. Update with stale If-Match -> 409 Conflict
    let mut stale_headers = headers.clone();
    stale_headers.insert(IF_MATCH, "\"1\"".parse().unwrap());
    let stale_resp = routes
        .handle(
            &Method::PUT,
            &format!("/api/v4/orchestrations/{orch_id}"),
            None,
            &stale_headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"definition": valid_def})).unwrap()),
            Some(&owner1),
            "r4",
        )
        .await
        .expect("stale update");
    assert_eq!(stale_resp.status(), StatusCode::CONFLICT);

    // 5. Cross-owner update -> 404 Not Found
    let mut match_headers = headers.clone();
    match_headers.insert(IF_MATCH, etag.parse().unwrap());
    let cross_resp = routes
        .handle(
            &Method::PUT,
            &format!("/api/v4/orchestrations/{orch_id}"),
            None,
            &match_headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"definition": valid_def})).unwrap()),
            Some(&owner2),
            "r5",
        )
        .await
        .expect("cross-owner update");
    assert_eq!(cross_resp.status(), StatusCode::NOT_FOUND);

    // 6. Valid update with matching If-Match -> 200 OK with bumped ETag
    let upd_def = json!({
        "name": "Wave7 Flow v2",
        "nodes": [{"id": "n1", "kind": "start"}, {"id": "n2", "kind": "end"}],
        "edges": [{"from": "n1", "to": "n2"}],
    });
    let upd_resp = routes
        .handle(
            &Method::PUT,
            &format!("/api/v4/orchestrations/{orch_id}"),
            None,
            &match_headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"definition": upd_def})).unwrap()),
            Some(&owner1),
            "r6",
        )
        .await
        .expect("valid update");
    assert_eq!(upd_resp.status(), StatusCode::OK);
    let etag2 = upd_resp
        .headers()
        .get(ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(etag, etag2);
}

#[tokio::test]
async fn wave7_project_workspace_full_lifecycle_and_zip_slip_guard() {
    let tmp = new_temp_dir("proj");
    let workspace = tmp.0.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.0.join("data"))
        .with_logs_dir(tmp.0.join("logs"))
        .with_uploads_dir(tmp.0.join("uploads"));

    let admin = make_principal(1, "session", &["admin"], false);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    // 1. Set active project
    let ws_str = workspace.to_string_lossy().into_owned();
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/project/set",
            None,
            &headers,
            bytes::Bytes::from(serde_json::to_vec(&json!({"path": ws_str})).unwrap()),
            Some(&admin),
            "p1",
        )
        .await
        .expect("project/set");
    assert_eq!(r.status(), StatusCode::OK);

    // 2. Status reflects active project
    let r = routes
        .handle(
            &Method::GET,
            "/api/v4/project/status",
            None,
            &headers,
            bytes::Bytes::new(),
            Some(&admin),
            "p2",
        )
        .await
        .expect("project/status");
    assert_eq!(r.status(), StatusCode::OK);

    // 3. Write file -> undo -> redo
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/project/write",
            None,
            &headers,
            bytes::Bytes::from(
                serde_json::to_vec(&json!({
                    "path": "notes/hello.txt",
                    "content": "hello wave7",
                }))
                .unwrap(),
            ),
            Some(&admin),
            "p3",
        )
        .await
        .expect("project/write");
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes/hello.txt")).unwrap(),
        "hello wave7"
    );

    // 4. Upload-archive with zip-slip attack is rejected 400!
    let evil_zip = build_stored_zip(&[("../escape.txt", b"owned")]);
    let boundary = "----ToFuWave7Boundary";
    let mut mp_body = Vec::new();
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\n{ws_str}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"evil.zip\"\r\nContent-Type: application/zip\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&evil_zip);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let mut mp_headers = HeaderMap::new();
    mp_headers.insert(
        CONTENT_TYPE,
        format!("multipart/form-data; boundary={boundary}")
            .parse()
            .unwrap(),
    );
    let r = routes
        .handle(
            &Method::POST,
            "/api/v4/project/upload-archive",
            None,
            &mp_headers,
            bytes::Bytes::from(mp_body),
            Some(&admin),
            "p4",
        )
        .await
        .expect("upload-archive zip slip");
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(!tmp.0.join("escape.txt").exists());

    // 5. Gitignore suggestions + clear active project
    let r = routes
        .handle(
            &Method::GET,
            "/api/v4/project/gitignore/suggestions",
            None,
            &headers,
            bytes::Bytes::new(),
            Some(&admin),
            "p5",
        )
        .await
        .expect("gitignore suggestions");
    assert_eq!(r.status(), StatusCode::OK);

    let r = routes
        .handle(
            &Method::DELETE,
            "/api/v4/project",
            None,
            &headers,
            bytes::Bytes::new(),
            Some(&admin),
            "p6",
        )
        .await
        .expect("project clear");
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn wave7_end_to_end_front_host_zero_upstream_and_scope_isolation() {
    let tmp = new_temp_dir("fronthost");
    let data_dir = tmp.0.join("data");
    std::fs::create_dir_all(data_dir.join("config")).unwrap();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();

    let store = Wave7MockStore::new();
    store.seed_conversation(
        1,
        "conv-w7",
        json!({
            "message_page": {"total_count":1,"start":0,"end":1},
            "metadata": {"id": "conv-w7", "title": "Wave7 Conv", "updated_at": 1700000000},
            "messages": [{"role": "user", "content": "Hello Wave7"}],
        }),
    );
    store.records.lock().unwrap().insert(
        ("desktop.node.v1".into(), "1:gpu-01".into()),
        (
            json!({
                "version": 1, "owner": 1, "nodeId": "gpu-01", "state": "active",
                "credentialId": "bridge-1", "name": "GPU"
            }),
            1,
        ),
    );

    // The zero-upstream assertion must not depend on what the developer has
    // built: an isolated project root keeps optional native helpers (for
    // example `target/debug/tofu-fabric`) undiscovered, so every listed route
    // must answer natively instead of proxying populated evidence.
    let isolated_project_root = tmp.0.join("project");
    std::fs::create_dir_all(&isolated_project_root).unwrap();
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(data_dir.clone())
        .with_logs_dir(tmp.0.join("logs"))
        .with_uploads_dir(tmp.0.join("uploads"))
        .with_project_root(isolated_project_root);

    let mut tokens = HashMap::new();
    tokens.insert(
        "tok-admin".to_owned(),
        make_principal(1, "key_admin", &["admin"], false),
    );
    tokens.insert(
        "tok-limited".to_owned(),
        make_principal(2, "key_limited", &["conversations"], false),
    );
    let mut owner_principal = make_principal(1, "key_owner", &["admin"], false);
    owner_principal.tenant_id = None;
    tokens.insert("tok-owner".to_owned(), owner_principal);
    tokens.insert(
        "tok-bridge".to_owned(),
        make_principal(1, "bridge-1", &["agents:bridge"], false),
    );
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_addr = listener.local_addr().unwrap();
    let cfg = Config {
        listen: front_addr,
        static_root: repo_root.clone(),
        index_file: repo_root.join("index.html"),
    };
    let host = FrontHost::new(cfg)
        .unwrap()
        .with_auth(gate)
        .with_native_routes(routes);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        let _ = serve(listener, host, shutdown_rx).await;
    });

    let admin_hdr = [
        ("Authorization", "Bearer tok-admin"),
        ("Content-Type", "application/json"),
    ];
    let owner_hdr = [
        ("Authorization", "Bearer tok-owner"),
        ("Content-Type", "application/json"),
    ];
    let limited_hdr = [
        ("Authorization", "Bearer tok-limited"),
        ("Content-Type", "application/json"),
    ];
    let desktop_poll = serde_json::to_vec(&json!({
        "agent": {"agent_id":"gpu-01", "protocol_version":3, "execution_slots":0,
            "active_command_ids":[], "protocol_features":{"resource_manifest":1}},
        "results": [{"id":"previous-command", "result":{"stdout":"x".repeat(3 * 1024 * 1024)}, "error":null}],
        "streams": []
    })).unwrap();
    let (status, _, reply) = send_raw(
        front_addr,
        "POST",
        "/api/desktop/poll",
        &[
            ("X-Bridge-Secret", "tok-bridge"),
            ("Content-Type", "application/json"),
        ],
        &desktop_poll,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(reply["protocol_version"], 3);
    assert_eq!(reply["commands"], json!([]));

    // 1. Unauthenticated refusal on protected Wave 7 routes -> 401
    let (st, _, _) = send_raw(front_addr, "GET", "/api/v4/server-config", &[], b"").await;
    assert_eq!(st, 401);

    // 2. Scope isolation: limited user refused 403 on admin/tasks/agents:translate routes
    let (st, _, _) = send_raw(
        front_addr,
        "POST",
        "/api/v4/paper/proposals/get",
        &limited_hdr,
        br#"{"proposal_id":"p1"}"#,
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, _) = send_raw(
        front_addr,
        "GET",
        "/api/v4/agents/translate/poll/t1",
        &limited_hdr,
        b"",
    )
    .await;
    assert_eq!(st, 403);

    // A configured Feishu bot and proxy pool must still answer natively: the
    // retired Python fallthrough used to turn this settings read into a 404.
    std::fs::write(
        data_dir.join("config/server_config.json"),
        serde_json::to_vec(&json!({
            "feishu": {
                "app_id": "cli_wave7_1234",
                "app_secret": "test-secret",
                "allowed_users": ["ou_wave7"],
            },
            "proxy_pool": [{
                "id": "proxy-1",
                "name": "Local proxy",
                "url": "http://127.0.0.1:7890",
                "scope": "global",
                "enabled": true,
                "credential_vault": "vault:proxy-1",
            }],
        }))
        .unwrap(),
    )
    .unwrap();

    // 3. Meta / Capabilities / Tools / Pricing / ServerConfig / Database / Motion / Router
    for get_path in [
        "/api/v4/boot",
        "/api/v4/capabilities",
        "/api/v4/tools",
        "/api/v4/pricing",
        "/api/v4/pricing/data",
        "/api/v4/billing/pricing",
        "/api/v4/experiments/capabilities",
        "/api/v4/cost-experiments/report",
        "/api/v4/server-config",
        "/api/v4/database/status",
        "/api/v4/database/paths",
        "/api/v4/motion/status",
        "/api/v4/devices/fabric",
        "/api/v4/resources",
        "/api/v4/router/office",
        "/api/v4/router/office/payroll",
        "/api/v4/providers/templates",
        "/api/v4/conversations/pending-resume",
        "/api/v4/oauth/status",
        "/api/v4/oauth/status?provider=codex",
    ] {
        let (st, _, _) = send_raw(front_addr, "GET", get_path, &admin_hdr, b"").await;
        assert_eq!(st, 200, "GET {get_path} failed with status {st}");
    }

    let (st, _, body) = send_raw(front_addr, "GET", "/api/v4/server-config", &admin_hdr, b"").await;
    assert_eq!(st, 200);
    let data = &body["data"];
    assert_eq!(data["feishu"]["app_id_masked"], "***1234");
    assert_eq!(data["feishu"]["has_secret"], true);
    assert_eq!(data["feishu"]["enabled"], true);
    assert_eq!(data["feishu"]["connected"], false);
    assert_eq!(data["feishu"]["allowed_users"], json!(["ou_wave7"]));
    assert!(data["feishu"].get("app_secret").is_none());
    assert_eq!(data["network"]["proxy_pool"][0]["id"], "proxy-1");
    assert_eq!(data["network"]["proxy_pool"][0]["has_credential"], true);
    // Settings Save with every previously proxied key commits natively.
    let save_body = json!({
        "presets": {"opus": "gpt-5"},
        "search": {
            "skip_domains": ["example.com"],
            "gateway": {
                "enabled": true,
                "id": "custom",
                "endpoint": "https://search.example/v1",
                "sources": ["web"],
                "free_engines": "fallback",
                "full_content": false,
                "api_key": "gateway-secret",
            },
        },
        "hidden_models": ["hidden-a"],
        "hidden_ig_models": [],
        "model_defaults": {"default_model": "gpt-5", "fallback_model": ""},
        "cost_experiment": {"enabled": false},
        "proxy_pool": [{
            "id": "proxy-2",
            "name": "Saved proxy",
            "url": "http://127.0.0.1:7891",
            "scope": "subscription",
            "enabled": true,
        }],
        "proxy_bypass_domains": ["localhost", "127.0.0.1"],
        "feishu": {
            "app_id": "cli_wave7_5678",
            "app_secret": "new-secret",
            "allowed_users": ["ou_saved"],
        },
    });
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/server-config",
        &admin_hdr,
        serde_json::to_vec(&save_body).unwrap().as_slice(),
    )
    .await;
    assert_eq!(st, 200, "settings save failed: {body}");
    assert_eq!(body["data"]["needs_restart"], false);
    let changes = body["data"]["changes"].as_array().unwrap();
    assert!(changes.iter().any(|c| c == "proxy_pool (1 entries)"));
    assert!(changes.iter().any(|c| c == "feishu"));
    assert!(changes.iter().any(|c| c == "proxy_bypass_domains"));
    let (st, _, body) = send_raw(front_addr, "GET", "/api/v4/server-config", &admin_hdr, b"").await;
    assert_eq!(st, 200);
    let data = &body["data"];
    assert_eq!(data["search"]["skip_domains"], json!(["example.com"]));
    assert_eq!(data["search"]["gateway"]["id"], "custom");
    assert_eq!(data["search"]["gateway"]["has_key"], true);
    assert_eq!(data["network"]["proxy_pool"][0]["id"], "proxy-2");
    assert_eq!(
        data["network"]["proxy_pool"][0]["url"],
        "http://127.0.0.1:7891"
    );
    assert_eq!(data["feishu"]["app_id_masked"], "***5678");
    assert_eq!(data["feishu"]["allowed_users"], json!(["ou_saved"]));

    // A later save that omits the write-only secret keeps the stored one.
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/server-config",
        &admin_hdr,
        br#"{"feishu":{"app_id":"cli_wave7_5678","allowed_users":["ou_saved"]}}"#,
    )
    .await;
    assert_eq!(st, 200, "second settings save failed: {body}");
    let (st, _, body) = send_raw(front_addr, "GET", "/api/v4/server-config", &admin_hdr, b"").await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["feishu"]["has_secret"], true);

    // DX channel returns 409 when not enabled in deployment/config; zero upstream hits.
    let (st, _, _) = send_raw(front_addr, "GET", "/api/v4/channels/dx", &admin_hdr, b"").await;
    assert_eq!(st, 409);
    // A tenant administrator cannot read personal project integration state.
    let (st, _, _) = send_raw(
        front_addr,
        "GET",
        "/api/v4/project/integration/status",
        &admin_hdr,
        b"",
    )
    .await;
    assert_eq!(st, 403);
    // With the owner scope and no active project or `?path=`, the request is invalid.
    let (st, _, _) = send_raw(
        front_addr,
        "GET",
        "/api/v4/project/integration/status",
        &owner_hdr,
        b"",
    )
    .await;
    assert_eq!(st, 400);

    // 4. Conversation export format=text + pending-resume dismiss + chat/abort-conv
    let (st, _, body) = send_raw(
        front_addr,
        "GET",
        "/api/v4/conversations/conv-w7/export?format=text",
        &admin_hdr,
        b"",
    )
    .await;
    assert_eq!(st, 200);
    assert!(body["data"]["text"]
        .as_str()
        .unwrap_or("")
        .contains("Hello Wave7"));

    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/conversations/pending-resume/dismiss",
        &admin_hdr,
        b"{}",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["dismissed"], json!(true));

    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/chat/abort-conv/conv-w7",
        &admin_hdr,
        b"{}",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["aborted"], json!(0));

    // 5. Paper builds proposals + detach/renew + translate idle polls + mt-test + model-intelligence aa/refresh
    let (st, _, _) = send_raw(
        front_addr,
        "POST",
        "/api/v4/paper/proposals/get",
        &admin_hdr,
        br#"{"proposal_id":"invalid-not-hex"}"#,
    )
    .await;
    assert_eq!(st, 400);
    let (st, _, _) = send_raw(
        front_addr,
        "POST",
        "/api/v4/paper/proposals/get",
        &admin_hdr,
        br#"{"proposal_id":"0123456789abcdef0123456789abcdef"}"#,
    )
    .await;
    assert_eq!(st, 404);
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/paper/builds",
        &admin_hdr,
        br#"{"source":"overleaf","conv_id":"conv-paper","request_id":"req-paper","subscriber_id":"sub-paper","project_id":"0123456789abcdef01234567","mcp_server":"overleaf","main_file":"main.tex"}"#,
    )
    .await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["code"], "paper_runtime_unavailable");
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/paper/builds/tasks/t1/detach",
        &admin_hdr,
        br#"{"subscriber_id":"sub1"}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["detached"], json!(false));
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/paper/builds/tasks/t1/renew",
        &admin_hdr,
        br#"{"subscriber_id":"sub1"}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["renewed"], json!(false));

    let (st, _, body) = send_raw(
        front_addr,
        "GET",
        "/api/v4/translate/poll/t-missing",
        &admin_hdr,
        b"",
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(body["status"], json!("not_found"));

    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/translate/poll-batch",
        &admin_hdr,
        br#"{"taskIds":["a","b"]}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["items"].as_array().unwrap().len(), 2);

    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/translate/mt-test",
        &admin_hdr,
        br#"{"mt_config":{}}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["ok"], json!(false));

    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/model-intelligence/aa/refresh",
        &admin_hdr,
        b"{}",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["aa"]["status"], json!("no_key"));

    // 6. OAuth Antigravity provenance guard (API key -> 403), reset-offer consume (401), MCP connect/disconnect
    let (st, _, _) = send_raw(
        front_addr,
        "POST",
        "/api/v4/oauth/antigravity/verify",
        &admin_hdr,
        b"",
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/oauth/reset-offer/consume",
        &admin_hdr,
        b"{}",
    )
    .await;
    assert_eq!(st, 401);
    assert_eq!(body["error"], json!("not_authenticated"));

    let (st, _, body) =
        send_raw(front_addr, "POST", "/api/v4/mcp/connect", &admin_hdr, b"{}").await;
    assert_eq!(st, 200);
    assert_eq!(body["data"]["total_tools"], json!(0));

    let (st, _, _) = send_raw(
        front_addr,
        "POST",
        "/api/v4/mcp/disconnect",
        &admin_hdr,
        b"{}",
    )
    .await;
    assert_eq!(st, 200);

    // 7. Messages cost calculation + server-config atomic write + update approval gate
    let (st, _, body) = send_raw(
        front_addr,
        "POST",
        "/api/v4/messages/cost",
        &admin_hdr,
        br#"{"model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500}}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert!(body["data"].is_object());

    let (st, _, _) = send_raw(
        front_addr,
        "POST",
        "/api/v4/update/restart",
        &admin_hdr,
        b"{}",
    )
    .await;
    assert_eq!(st, 202);

    let _ = shutdown_tx.send(());
    server_task.abort();
}

#[tokio::test]
async fn resource_routes_publish_owner_scoped_graph_and_reject_stale_configuration() {
    use http_body_util::BodyExt;

    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store);
    let admin = make_principal(1, "admin-1", &["admin"], false);
    let another = make_principal(2, "admin-2", &["admin"], false);
    let bridge = make_principal(1, "bridge-1", &["agents:bridge"], false);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let configuration = json!({
        "expected_version": 0,
        "home_roots": [{
            "resource_id": "project-files", "name": "project-files", "path": "/srv/work",
            "filesystem_id": "persistent-volume", "read_only": true
        }]
    });
    let body = bytes::Bytes::from(serde_json::to_vec(&configuration).unwrap());
    let change = |principal| {
        routes.handle(
            &Method::PUT,
            "/api/v4/devices/fabric/config",
            None,
            &headers,
            body.clone(),
            Some(principal),
            "resource-write",
        )
    };
    let ok = change(&admin).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let view = |principal| {
        routes.handle(
            &Method::GET,
            "/api/v4/resources",
            None,
            &headers,
            bytes::Bytes::new(),
            Some(principal),
            "resource-read",
        )
    };
    let first = view(&admin)
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let first: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(first["data"]["rev"], 1);
    assert!(first["data"].get("config").is_none());
    assert_eq!(
        first["data"]["resource_center"]["nodes"][0]["resources"][0]["id"],
        "project-files"
    );
    let other = view(&another)
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let other: Value = serde_json::from_slice(&other).unwrap();
    assert_eq!(other["data"]["rev"], 0);
    assert_eq!(other["data"]["resource_center"]["counts"]["resources"], 0);
    assert_eq!(change(&admin).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(
        change(&bridge).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn scoped_resource_observations_preserve_owner_and_selector() {
    use http_body_util::BodyExt;

    let store = Wave7MockStore::new();
    store.records.lock().unwrap().insert(
        ("resource_fabric_config".into(), "1".into()),
        (json!({
            "home_roots": [{
                "resource_id": "project-files", "name": "Project files", "path": "/srv/work",
                "filesystem_id": "persistent-volume"
            }],
            "grants": [{"id": "read", "node_id": "home", "resource_id": "project-files", "capabilities": ["workspace.read"]}],
            "workspaces": [{
                "id": "project", "name": "Example", "bindings": [{
                    "alias": "files", "node_id": "home", "resource_id": "project-files",
                    "mode": "read_only", "primary": true
                }]
            }]
        }), 1),
    );
    let routes = NativeRoutes::with_store(store);
    let owner = make_principal(1, "owner-1", &["capabilities"], false);
    let another = make_principal(2, "owner-2", &["capabilities"], false);
    let bridge = make_principal(1, "bridge-1", &["agents:bridge"], false);
    let headers = HeaderMap::new();
    let list = routes
        .handle(
            &Method::GET,
            "/api/v4/resources",
            None,
            &headers,
            bytes::Bytes::new(),
            Some(&owner),
            "list",
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let bytes = list.into_body().collect().await.unwrap().to_bytes();
    let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
    let home = snapshot["data"]["resource_center"]["nodes"][0]["id"]
        .as_str()
        .unwrap();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("node", home)
        .finish();
    let get = async |method: &Method, query: Option<&str>, principal: &AuthContext| {
        routes
            .handle(
                method,
                "/api/v4/resources/observations",
                query,
                &headers,
                bytes::Bytes::new(),
                Some(principal),
                "observe",
            )
            .await
            .unwrap()
    };

    let response = get(&Method::GET, Some(&query), &owner).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-store");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result["data"]["evidence"], "resource_observations");
    let nodes = result["data"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["node_id"], home);
    assert_eq!(nodes[0]["online"], true);
    assert!(nodes[0].get("resources").is_none());
    #[cfg(target_os = "linux")]
    {
        assert_eq!(nodes[0]["report"]["source"], "local");
        assert_eq!(nodes[0]["report"]["stale"], false);
    }

    let head = get(&Method::HEAD, Some(&query), &owner).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert!(head
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .is_empty());
    assert_eq!(
        get(&Method::GET, Some(&query), &bridge).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&Method::GET, Some("workspace=never-registered"), &owner)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for invalid in [
        None,
        Some("node="),
        Some("node=a&node=b"),
        Some("node=a&workspace=b"),
    ] {
        assert_eq!(
            get(&Method::GET, invalid, &owner).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    let workspace = snapshot["data"]["resource_center"]["workspaces"][0]["bindings"][0]["uri"]
        .as_str()
        .unwrap();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("workspace", workspace)
        .finish();
    let binding = get(&Method::GET, Some(&query), &owner).await;
    assert_eq!(binding.status(), StatusCode::OK);
    let bytes = binding.into_body().collect().await.unwrap().to_bytes();
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result["data"]["workspace"], workspace);
    assert_eq!(result["data"]["nodes"][0]["node_id"], home);
    assert_eq!(
        get(&Method::GET, Some(&query), &another).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn resource_manifest_poll_checks_binding_and_preserves_directed_evidence() {
    use http_body_util::BodyExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    let store = Wave7MockStore::new();
    store.records.lock().unwrap().insert(
        ("desktop.node.v1".into(), "1:gpu-01".into()),
        (
            json!({
                "version": 1, "owner": 1, "nodeId": "gpu-01", "state": "active",
                "credentialId": "bridge-1", "name": "GPU"
            }),
            1,
        ),
    );
    let routes = NativeRoutes::with_store(store);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let admin = make_principal(1, "admin", &["admin"], false);
    let attached = make_principal(1, "bridge-1", &["agents:bridge"], false);
    let unrelated = make_principal(1, "bridge-2", &["agents:bridge"], false);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let mut frame = json!({
        "agent_id": "gpu-01",
        "protocol_version": 3,
        "execution_slots": 1,
        "active_command_ids": [],
        "protocol_features": { "resource_manifest": 1 },
        "manifest": {
            "schema": "tofu.node-manifest/v1",
            "node": { "id": "gpu-01", "name": "GPU", "kind": "server", "platform": "linux",
                "architecture": "x86_64", "boot_id": "boot-1" },
            "inventory": {
                "generation": 1, "discovery_state": "complete", "discovery_source": "native",
                "collected_at": now, "ttl_seconds": 300
            },
            "compute": { "cpu_cores": 32, "accelerators": [] }
        }
    });
    let poll = |principal, frame: Value| {
        routes.handle(
            &Method::POST,
            "/api/desktop/poll",
            None,
            &headers,
            bytes::Bytes::from(serde_json::to_vec(&frame).unwrap()),
            Some(principal),
            "resource-poll",
        )
    };
    let envelope = |agent: Value| json!({"agent":agent,"results":[],"streams":[]});
    assert_eq!(
        poll(&unrelated, envelope(frame.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let view = || {
        routes.handle(
            &Method::GET,
            "/api/v4/resources",
            None,
            &headers,
            bytes::Bytes::new(),
            Some(&admin),
            "resource-read",
        )
    };
    let response = view()
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let response: Value = serde_json::from_slice(&response).unwrap();
    let nodes = response["data"]["resource_center"]["nodes"]
        .as_array()
        .unwrap();
    let gpu = nodes.iter().find(|node| node["id"] == "gpu-01").unwrap();
    assert_eq!(gpu["online"], false);
    assert!(gpu["compute"].is_null());

    let mut invalid = frame.clone();
    invalid["protocol_version"] = json!(999);
    assert_eq!(
        poll(&attached, envelope(invalid)).await.unwrap().status(),
        StatusCode::UPGRADE_REQUIRED
    );
    let mut invalid = frame.clone();
    invalid["execution_slots"] = json!(-1);
    assert_eq!(
        poll(&attached, envelope(invalid)).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let mut invalid = frame.clone();
    invalid["active_command_ids"] = json!([null]);
    assert_eq!(
        poll(&attached, envelope(invalid)).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        poll(&attached, envelope(Value::Null))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let response = poll(&attached, envelope(frame.clone())).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(response["protocol_version"], 3);
    assert_eq!(response.as_object().unwrap().len(), 5);
    assert!(response["server_time"].as_f64().unwrap() >= now);
    assert_eq!(response["commands"], json!([]));
    assert_eq!(response["manifest_resync_required"], false);
    assert_eq!(response["ws_path"], "/api/desktop/ws");
    frame.as_object_mut().unwrap().remove("manifest");
    frame["manifest_delta"] = json!({
        "schema": "tofu.node-manifest-delta/v1", "node_id": "gpu-01", "boot_id": "boot-1",
        "base_generation": 3, "generation": 4, "ttl_seconds": 300, "collected_at": now,
    });
    let result = poll(&attached, envelope(frame))
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let result: Value = serde_json::from_slice(&result).unwrap();
    assert_eq!(result["manifest_resync_required"], true);
    let response = view()
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let response: Value = serde_json::from_slice(&response).unwrap();
    let nodes = response["data"]["resource_center"]["nodes"]
        .as_array()
        .unwrap();
    let gpu = nodes.iter().find(|node| node["id"] == "gpu-01").unwrap();
    assert_eq!(gpu["online"], true);
    assert_eq!(gpu["compute"]["cpu_cores"], 32);
}

#[test]
fn restart_supervisor_attaches_after_the_router_is_shared() {
    let routes = NativeRoutes::with_store(Wave7MockStore::new());
    let shared = Arc::clone(&routes);
    let routes = routes.with_restart_supervisor(15001);
    assert_eq!(routes.restart_supervisor_port(), Some(15001));
    assert!(Arc::ptr_eq(&routes, &shared));
}

#[tokio::test]
async fn browser_restart_requires_one_approval_and_reports_the_supervisor_result() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    let tmp = new_temp_dir("browser-restart");
    let supervisor = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let supervisor_port = supervisor.local_addr().unwrap().port();
    let accepted = Arc::new(Mutex::new(None::<Value>));
    let supervisor_task = tokio::spawn({
        let accepted = Arc::clone(&accepted);
        async move {
            while let Ok((socket, _)) = supervisor.accept().await {
                let accepted = Arc::clone(&accepted);
                tokio::spawn(async move {
                    let handler = service_fn(
                        move |request: http::Request<hyper::body::Incoming>| {
                            let accepted = Arc::clone(&accepted);
                            async move {
                                let (parts, body) = request.into_parts();
                                let (status, response) = if parts.uri.path() == "/restart-deferred"
                                {
                                    let bytes = body.collect().await.unwrap().to_bytes();
                                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                                    assert_eq!(request["source"], "application-restart");
                                    let mut accepted = accepted.lock().unwrap();
                                    assert!(accepted.replace(request).is_none());
                                    (202, json!({"ok": true, "accepted": true}))
                                } else {
                                    assert_eq!(parts.uri.path(), "/status");
                                    let accepted = accepted.lock().unwrap();
                                    (
                                        200,
                                        json!({"lastRestart": {
                                            "source": "application-restart",
                                            "requestedAt": accepted.as_ref().unwrap()["requestedAt"],
                                            "outcome": "refused",
                                            "message": "Candidate failed preflight."
                                        }}),
                                    )
                                };
                                Ok::<_, std::convert::Infallible>(
                                    http::Response::builder()
                                        .status(status)
                                        .body(Full::new(Bytes::from(response.to_string())))
                                        .unwrap(),
                                )
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), handler)
                        .await;
                });
            }
        }
    });
    let routes = NativeRoutes::with_store(Wave7MockStore::new())
        .with_data_dir(tmp.0.join("data"))
        .with_project_root(tmp.0.clone())
        .with_restart_supervisor(supervisor_port);
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_admin".to_owned(),
        make_principal(1, "key_admin", &["admin"], false),
    );
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        static_root: tmp.0.clone(),
        index_file: tmp.0.join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, host, shutdown_rx));
    let headers = [
        ("Cookie", "tofu_session=tofu_live_admin"),
        ("Content-Type", "application/json"),
        ("Sec-Fetch-Site", "same-origin"),
    ];
    let restart = "/api/v4/update/restart";
    let (status, _, pending) = send_raw(address, "POST", restart, &headers, b"{}").await;
    assert_eq!(status, 202, "{pending}");
    let id = pending["data"]["pendingApproval"]["id"].as_str().unwrap();
    let receipt_path = format!("/api/v4/update/lifecycle-approvals/{id}");
    let payload = json!({"approvalId": id}).to_string();
    let (status, _, body) = send_raw(address, "POST", restart, &headers, payload.as_bytes()).await;
    assert_eq!(status, 409, "{body}");
    assert!(accepted.lock().unwrap().is_none());
    let (status, _, approved) = send_raw(
        address,
        "POST",
        &format!("{receipt_path}/decide"),
        &headers,
        br#"{"approved":true}"#,
    )
    .await;
    assert_eq!(status, 200, "{approved}");
    assert_eq!(approved["data"]["record"]["status"], "approved");
    let (status, _, receipt) =
        send_raw(address, "POST", restart, &headers, payload.as_bytes()).await;
    assert_eq!(status, 202, "{receipt}");
    assert_eq!(receipt["data"]["restartAccepted"], true);
    assert!(receipt["data"]["previousBootId"].is_string());
    let (status, _, _) = send_raw(address, "POST", restart, &headers, payload.as_bytes()).await;
    assert_eq!(status, 409);
    let (status, _, outcome) = send_raw(address, "GET", &receipt_path, &headers, b"").await;
    assert_eq!(status, 200);
    assert_eq!(outcome["data"]["record"]["status"], "consumed");
    assert_eq!(
        outcome["data"]["record"]["previousBootId"],
        receipt["data"]["previousBootId"]
    );
    assert_eq!(
        outcome["data"]["record"]["restartFailure"],
        "Candidate failed preflight."
    );
    let _ = shutdown.send(());
    let _ = server.await;
    supervisor_task.abort();
}

#[tokio::test]
async fn update_restart_approval_projects_live_preparation_phase_while_started() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    let tmp = new_temp_dir("restart-preparation-projection");
    let supervisor = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let supervisor_port = supervisor.local_addr().unwrap().port();
    let accepted = Arc::new(Mutex::new(None::<Value>));
    let supervisor_task = tokio::spawn({
        let accepted = Arc::clone(&accepted);
        async move {
            while let Ok((socket, _)) = supervisor.accept().await {
                let accepted = Arc::clone(&accepted);
                tokio::spawn(async move {
                    let handler = service_fn(
                        move |request: http::Request<hyper::body::Incoming>| {
                            let accepted = Arc::clone(&accepted);
                            async move {
                                let (parts, body) = request.into_parts();
                                let (status, response) = if parts.uri.path() == "/restart-deferred"
                                {
                                    let bytes = body.collect().await.unwrap().to_bytes();
                                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                                    accepted.lock().unwrap().replace(request);
                                    (202, json!({"ok": true, "accepted": true}))
                                } else {
                                    let accepted = accepted.lock().unwrap();
                                    (
                                        200,
                                        json!({"lastRestart": {
                                            "source": "application-restart",
                                            "requestedAt": accepted.as_ref().unwrap()["requestedAt"],
                                            "outcome": "started",
                                            "preparation": {
                                                "phase": "compiling",
                                                "elapsedSeconds": 12,
                                                "updatedAt": 1700000012.5
                                            }
                                        }}),
                                    )
                                };
                                Ok::<_, std::convert::Infallible>(
                                    http::Response::builder()
                                        .status(status)
                                        .body(Full::new(Bytes::from(response.to_string())))
                                        .unwrap(),
                                )
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), handler)
                        .await;
                });
            }
        }
    });
    let routes = NativeRoutes::with_store(Wave7MockStore::new())
        .with_data_dir(tmp.0.join("data"))
        .with_project_root(tmp.0.clone())
        .with_restart_supervisor(supervisor_port);
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_admin".to_owned(),
        make_principal(1, "key_admin", &["admin"], false),
    );
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        static_root: tmp.0.clone(),
        index_file: tmp.0.join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, host, shutdown_rx));
    let headers = [
        ("Cookie", "tofu_session=tofu_live_admin"),
        ("Content-Type", "application/json"),
        ("Sec-Fetch-Site", "same-origin"),
    ];
    let restart = "/api/v4/update/restart";
    let (status, _, pending) = send_raw(address, "POST", restart, &headers, b"{}").await;
    assert_eq!(status, 202, "{pending}");
    let id = pending["data"]["pendingApproval"]["id"].as_str().unwrap();
    let receipt_path = format!("/api/v4/update/lifecycle-approvals/{id}");
    let payload = json!({"approvalId": id}).to_string();
    let (status, _, _) = send_raw(
        address,
        "POST",
        &format!("{receipt_path}/decide"),
        &headers,
        br#"{"approved":true}"#,
    )
    .await;
    assert_eq!(status, 200);
    let (status, _, _) = send_raw(address, "POST", restart, &headers, payload.as_bytes()).await;
    assert_eq!(status, 202);
    let (status, _, outcome) = send_raw(address, "GET", &receipt_path, &headers, b"").await;
    assert_eq!(status, 200, "{outcome}");
    assert_eq!(
        outcome["data"]["record"]["preparation"]["phase"],
        "compiling"
    );
    assert_eq!(
        outcome["data"]["record"]["preparation"]["elapsedSeconds"],
        12
    );
    assert!(outcome["data"]["record"]["restartFailure"].is_null());
    let _ = shutdown.send(());
    let _ = server.await;
    supervisor_task.abort();
}

async fn resource_change_request(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    principal: &AuthContext,
    body: Value,
) -> (StatusCode, Value) {
    use http_body_util::BodyExt;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let result = routes
        .handle(
            &method,
            path,
            None,
            &headers,
            bytes::Bytes::from(body.to_string()),
            Some(principal),
            "resource-change",
        )
        .await
        .expect("native resource change route");
    let status = result.status();
    let bytes = result.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn resource_change_requires_owner_approval_and_recovers_a_lost_apply_reply() {
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store.clone());
    let author = make_principal(1, "chat", &["capabilities"], false);
    let admin = make_principal(1, "admin", &["admin"], false);
    let other = make_principal(2, "outside", &["admin"], false);
    let (status, result) = resource_change_request(
        &routes, Method::POST, "/api/v4/resources/changes", &author,
        json!({"operation": "register_service", "name": "Notebook metrics", "endpoint": "https://metrics.example.test/v1"}),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{result}");
    assert_eq!(result["data"]["state"], "awaiting_confirmation");
    assert_eq!(result["data"]["can_confirm"], false);
    assert!(store
        .records
        .lock()
        .unwrap()
        .get(&("resource_fabric_config".into(), "1".into()))
        .is_none());
    let id = result["data"]["id"].as_str().unwrap();
    let review = format!("/api/v4/resources/changes/{id}");
    let confirm = format!("{review}/confirm");
    assert_eq!(
        resource_change_request(&routes, Method::GET, &review, &other, json!(null))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &author, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    store.lose_resource_receipt.store(true, Ordering::SeqCst);
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(routes);
    let restarted = NativeRoutes::with_store(store.clone());
    let (_, pending) =
        resource_change_request(&restarted, Method::GET, &review, &admin, json!(null)).await;
    assert_eq!(pending["data"]["state"], "applying");
    assert!(pending["data"].get("config").is_none());
    let (status, receipt) =
        resource_change_request(&restarted, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["data"]["state"], "applied");
    assert_eq!(receipt["data"]["revision"], 1);
    let (_, replay) =
        resource_change_request(&restarted, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(replay["data"], receipt["data"]);
    let guard = store.records.lock().unwrap();
    let (config, revision) = guard
        .get(&("resource_fabric_config".into(), "1".into()))
        .unwrap();
    assert_eq!(*revision, 1);
    assert_eq!(config["service_nodes"].as_array().unwrap().len(), 1);
    assert_eq!(config["grants"], json!([]));
}

#[tokio::test]
async fn home_workspace_registration_publishes_a_path_binding_and_explicit_access() {
    let scratch = tempfile::tempdir().unwrap();
    let data = scratch.path().join("data");
    let root = scratch.path().join("project");
    std::fs::create_dir(&data).unwrap();
    std::fs::create_dir(&root).unwrap();
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data.clone());
    let author = make_principal(1, "chat", &["capabilities"], false);
    let admin = make_principal(1, "owner", &["admin"], false);
    let collection = "/api/v4/resources/changes";
    let (status, bad) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &author,
        json!({"operation":"register_workspace","name":"Storage","workspace_root":data}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bad}");
    let bad = format!(
        "{collection}/{}/confirm",
        bad["data"]["id"].as_str().unwrap()
    );
    let (status, refused) =
        resource_change_request(&routes, Method::POST, &bad, &admin, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, draft) = resource_change_request(&routes, Method::POST, collection, &author,
        json!({"operation":"register_workspace","name":"Project","workspace_root":root,"workspace_write":true})).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert!(store
        .records
        .lock()
        .unwrap()
        .get(&("resource_fabric_config".into(), "1".into()))
        .is_none());
    let preview = &draft["data"]["preview"];
    let id = draft["data"]["id"].as_str().unwrap();
    let confirm = format!("{collection}/{id}/confirm");
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &author, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, applied) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["state"], "applied");
    let bytes = {
        let records = store.records.lock().unwrap();
        let config = &records[&("resource_fabric_config".into(), "1".into())].0;
        assert_eq!(
            config["home_roots"][0]["resource_id"],
            preview["resource_id"]
        );
        assert_eq!(config["home_roots"][0]["read_only"], false);
        assert_eq!(config["workspaces"][0]["id"], preview["workspace_id"]);
        assert_eq!(config["workspaces"][0]["bindings"][0]["mode"], "read_write");
        assert_eq!(
            config["grants"][0]["capabilities"],
            json!(["workspace.read", "workspace.search", "workspace.write"])
        );
        records[&("resource_fabric.change.v1".into(), format!("1:{id}"))]
            .0
            .to_string()
            .len()
    };
    eprintln!("Settled Home workspace registration: {bytes} JSON bytes");

    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::{
            network::relay_socket::WorkspaceDispatch, workspace_execution::WorkspaceExecReply,
        };
        let _relay = tofu_front_host::resource_egress::Listener::bind(&data, 1, routes, |pid| {
            pid == std::process::id()
        })
        .unwrap();
        let observation_data = data.clone();
        let profile = tokio::task::spawn_blocking(move || {
            use tofu_resource_fabric::network::relay_socket;
            let request = serde_json::from_value(json!({
                "workspace":"Project", "dimensions":["compute","storage","runtime"],
            }))
            .unwrap();
            let stream =
                relay_socket::connect(&observation_data, std::time::Duration::from_secs(5))
                    .unwrap();
            relay_socket::request_resource_observations(stream, 1, &request)
                .unwrap()
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(profile["workspace"], preview["address"]);
        let home = &profile["nodes"][0];
        assert_eq!(home["node_id"], "home");
        assert_eq!(home["report"]["source"], "local");
        assert_eq!(home["report"]["stale"], false);
        assert_eq!(home["storage"]["scope"], "home_data_volume");
        assert!(home["storage"]["disk_total_gib"].as_f64().unwrap() > 0.0);
        assert_eq!(home["runtimes"]["git"]["available"], true);
        assert!(home["compute"].is_object());
        assert!(home.get("network").is_none());
        eprintln!(
            "Home accelerator observations: {}",
            home["compute"]["accelerators"]
        );
        assert!(!profile.to_string().contains(root.to_str().unwrap()));
        let subdirectory = root.join("subdirectory");
        std::fs::create_dir(&subdirectory).unwrap();
        std::os::unix::fs::symlink(scratch.path(), root.join("link")).unwrap();
        assert!(tcp_forward::workspace_placement(
            &data,
            json!({
                "workspace":format!("{}link", preview["address"].as_str().unwrap()), "execute":true,
            })
        )
        .await
        .is_err());
        let no_runtime = tcp_forward::workspace_placement(
            &data,
            json!({
                "workspace":"Project", "execute":true, "runtimes":["absent-fixture-toolchain"]
            }),
        )
        .await
        .unwrap_err();
        assert!(no_runtime.message.contains("absent-fixture-toolchain"));
        let page = "https://example.com/file";
        let plan = tcp_forward::workspace_placement(&data, json!({
            "workspace":"Project", "execute":true, "services":{"FILE_URL":page, "COPY_URL":page},
        })).await.unwrap();
        let execution = &plan["execution"];
        assert_eq!(execution["state"], "approval_required");
        assert_eq!(
            execution["review_request"],
            json!({"operation":"enable_workspace_execution","workspace":preview["address"]})
        );
        assert!(execution.get("run_command").is_none());
        let routes = execution["service_reviews"].as_array().unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0]["review_request"],
            json!({"operation":"share_public_page","endpoint":page,"follow_delegated_providers":true})
        );
        let refused = tcp_forward::workspace_command(
            &data,
            &json!({
                "workspace":"Project", "services":{"FILE_URL":page, "COPY_URL":page},
            }),
            "touch should-not-run",
        )
        .await;
        let WorkspaceExecReply::Refused {
            approval: Some(approval),
            service_reviews,
            ..
        } = refused
        else {
            panic!("Expected the workspace and page reviews before the Home command starts.");
        };
        assert_eq!(
            approval.refusal()["review_request"],
            execution["review_request"]
        );
        assert_eq!(
            service_reviews
                .iter()
                .map(|review| review.advice())
                .collect::<Vec<_>>(),
            *routes
        );
        assert!(!root.join("should-not-run").exists());
        let local = data.clone();
        let review = tokio::task::spawn_blocking(move || {
            use tofu_resource_fabric::{
                command_services::CommandServices, network::relay_socket,
                workspace_execution::CommandServiceReviews,
            };
            let mut stream =
                relay_socket::connect(&local, std::time::Duration::from_secs(10)).unwrap();
            let services = CommandServices::from_tool(Some(&json!({"FILE_URL":page}))).unwrap();
            let Err(error) = relay_socket::request_command_network(&mut stream, 1, &services)
            else {
                panic!("The Home returned listener ports for an unapproved page.");
            };
            let reviews = error
                .get_ref()
                .and_then(|source| source.downcast_ref::<CommandServiceReviews>())
                .unwrap();
            reviews.refusal()
        })
        .await
        .unwrap();
        assert_eq!(review["service_reviews"], json!(routes));
        let plan = tcp_forward::workspace_placement(&data, json!({
            "workspace":format!("{}subdirectory", preview["address"].as_str().unwrap()), "execute":true,
        })).await.unwrap();
        assert_eq!(plan["execution"]["state"], "approval_required");
        assert!(plan["execution"].get("run_command").is_none());
        let request = &plan["execution"]["review_request"];
        assert_eq!(
            request,
            &json!({"operation":"enable_workspace_execution","workspace":preview["address"]})
        );
        assert!(matches!(
            request_home_workspace_fixture(&data, "Project", Some("link")).await,
            WorkspaceDispatch::Remote(WorkspaceExecReply::Refused { approval: None, .. })
        ));
        let WorkspaceDispatch::Remote(WorkspaceExecReply::Refused {
            approval: Some(approval),
            ..
        }) = request_home_workspace_fixture(&data, "Project", Some("subdirectory")).await
        else {
            panic!("Expected an execution review for the writable binding.");
        };
        assert_eq!(&approval.refusal()["review_request"], request);
        assert_eq!(
            store
                .records
                .lock()
                .unwrap()
                .keys()
                .filter(|(namespace, _)| namespace == "resource_fabric.change.v1")
                .count(),
            2
        );
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data.clone());
        let (status, upgrade) =
            resource_change_request(&routes, Method::POST, collection, &author, request.clone())
                .await;
        assert_eq!(status, StatusCode::CREATED, "{upgrade}");
        assert_eq!(
            upgrade["data"]["preview"]["workspace_id"],
            preview["workspace_id"]
        );
        let confirm = format!(
            "{collection}/{}/confirm",
            upgrade["data"]["id"].as_str().unwrap()
        );
        let (status, applied) =
            resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{applied}");
        let plan = tcp_forward::workspace_placement(
            &data,
            json!({
                "workspace":"Project", "execute":true, "runtimes":["git"]
            }),
        )
        .await
        .unwrap();
        assert_eq!(plan["execution"]["node"], "home");
        assert_eq!(plan["execution"]["run_command"]["cwd"], preview["address"]);
        assert_eq!(plan["execution"]["run_command"]["runtimes"], json!(["git"]));
        let (status, draft) = resource_change_request(
            &routes,
            Method::POST,
            collection,
            &admin,
            json!({
                "operation":"set_workspace_requirements",
                "workspace":"Project",
                "workspace_requirements":{"runtimes":["git"]},
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let confirm = format!(
            "{collection}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, applied) =
            resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{applied}");
        assert_eq!(applied["data"]["state"], "applied");
        let custom_bin = root.join("fixture-bin");
        std::fs::create_dir(&custom_bin).unwrap();
        let git = custom_bin.join("git");
        std::fs::File::create(&git).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        let local_data = data.clone();
        let approved_address = preview["address"].as_str().unwrap().to_owned();
        let bad_address = format!("{approved_address}link");
        let chosen = tokio::task::spawn_blocking(move || {
            use tofu_resource_fabric::{
                network::relay_socket,
                placement_advice::WorkspaceCandidates,
                workspace_execution::{WorkspaceExecRequest, WorkspaceRequirementInheritance},
            };
            let request = WorkspaceExecRequest {
                uri: String::new(),
                selection: None,
                workspace_candidates: Some(WorkspaceCandidates::Explicit(vec![
                    bad_address,
                    "Project".into(),
                ])),
                home_runtime_path: Some("./fixture-bin".into()),
                runtimes: Default::default(),
                inherit: WorkspaceRequirementInheritance {
                    runtimes: true,
                    services: false,
                },
                command: "pwd".into(),
                timeout_seconds: Some(15.0),
                home_only: true,
                services: Default::default(),
            };
            let mut socket =
                relay_socket::connect(&local_data, std::time::Duration::from_secs(10)).unwrap();
            relay_socket::send_workspace_exec(&mut socket, 1, &request).unwrap();
            relay_socket::receive_workspace_dispatch(socket).unwrap()
        })
        .await
        .unwrap();
        let WorkspaceDispatch::Local(chosen) = chosen else {
            panic!("The Home did not return the selected directory");
        };
        assert_eq!(chosen.workspace_address(), Some(approved_address.as_str()));
        assert_eq!(chosen.directory_path().canonicalize().unwrap(), root);
        assert_eq!(
            chosen.inherited_requirements().runtimes,
            ["git".to_owned()].into()
        );
        drop(chosen);
        let unavailable = tcp_forward::workspace_placement(
            &data,
            json!({
                "workspace":"Project", "execute":true, "runtimes":["absent-fixture-toolchain"]
            }),
        )
        .await
        .unwrap_err();
        assert!(unavailable.message.contains("absent-fixture-toolchain"));
        assert!(matches!(
            request_home_workspace_fixture(&data, "Project", Some("link")).await,
            WorkspaceDispatch::Remote(WorkspaceExecReply::Refused { .. })
        ));
        let WorkspaceDispatch::Local(command) =
            request_home_workspace_fixture(&data, "Project", Some("subdirectory")).await
        else {
            panic!("The Home did not hand the approved directory to the runner.");
        };
        assert_eq!(
            command.directory_path().canonicalize().unwrap(),
            subdirectory
        );
        assert!(command.inherited_requirements().is_empty());
        let records = store.records.lock().unwrap();
        let config = &records[&("resource_fabric_config".into(), "1".into())].0;
        assert_eq!(config["home_roots"].as_array().unwrap().len(), 1);
        assert_eq!(config["workspaces"].as_array().unwrap().len(), 1);
        assert!(config["grants"][0]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("workspace.exec")));
    }
}

#[cfg(target_os = "linux")]
async fn request_home_workspace_fixture(
    data: &std::path::Path,
    workspace: &str,
    cwd: Option<&str>,
) -> tofu_resource_fabric::network::relay_socket::WorkspaceDispatch {
    use tofu_resource_fabric::{
        network::relay_socket, workspace::WorkspaceSelector,
        workspace_execution::WorkspaceExecRequest,
    };
    let data = data.to_path_buf();
    let request = WorkspaceExecRequest {
        uri: String::new(),
        selection: Some(WorkspaceSelector {
            workspace: workspace.into(),
            path: cwd.map(str::to_owned),
        }),
        workspace_candidates: None,
        home_runtime_path: None,
        runtimes: Default::default(),
        inherit: Default::default(),
        command: "pwd".into(),
        timeout_seconds: Some(15.0),
        home_only: true,
        services: Default::default(),
    };
    tokio::task::spawn_blocking(move || {
        let mut control = relay_socket::connect(&data, std::time::Duration::from_secs(15)).unwrap();
        relay_socket::send_workspace_exec(&mut control, 1, &request).unwrap();
        relay_socket::receive_workspace_dispatch(control).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn resource_change_refuses_a_stale_review_and_keeps_observation_separate() {
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store.clone());
    let admin = make_principal(1, "admin", &["admin"], false);
    let (status, draft) = resource_change_request(
        &routes, Method::POST, "/api/v4/resources/changes", &admin,
        json!({"operation":"register_ssh", "host":"compute.example.test", "user":"dev",
            "host_key_sha256":"SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "workspace_root":"/srv/project",
            "known_hosts":"/srv/trust/known_hosts"}),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let old = draft["data"]["id"].as_str().unwrap();
    let (status, response) = resource_change_request(
        &routes,
        Method::PUT,
        "/api/v4/devices/fabric/config",
        &admin,
        json!({"expected_version":0,"ssh_hosts":[]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (_, stale) = resource_change_request(
        &routes,
        Method::POST,
        &format!("/api/v4/resources/changes/{old}/confirm"),
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(stale["data"]["state"], "revision_changed");
    assert_eq!(stale["data"]["revision"], 1);
    assert!(store.resource_receipts.lock().unwrap().is_empty());
    let (status, fresh) = resource_change_request(
        &routes,
        Method::POST,
        "/api/v4/resources/changes",
        &admin,
        draft["data"]["preview"]["intent"].clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{fresh}");
    let fresh = fresh["data"]["id"].as_str().unwrap();
    let (_, approved) = resource_change_request(
        &routes,
        Method::POST,
        &format!("/api/v4/resources/changes/{fresh}/confirm"),
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(approved["data"]["state"], "applied");
    let config = &store.records.lock().unwrap()[&("resource_fabric_config".into(), "1".into())]
        .0
        .clone();
    assert_eq!(config["ssh_hosts"][0]["roots"][0]["read_only"], true);
    assert_eq!(
        config["grants"][0]["capabilities"],
        json!(["workspace.read", "workspace.search"])
    );
    assert_eq!(config["ssh_manifests"], json!([]));
    let mut writable = draft["data"]["preview"]["intent"].clone();
    writable["host"] = json!("storage.example.test");
    writable["workspace_write"] = json!(true);
    let (status, writable) = resource_change_request(
        &routes,
        Method::POST,
        "/api/v4/resources/changes",
        &admin,
        writable,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{writable}");
    assert_eq!(
        writable["data"]["preview"]["intent"]["workspace_write"],
        true
    );
    assert_eq!(
        store.records.lock().unwrap()[&("resource_fabric_config".into(), "1".into())].0["grants"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let writable_id = writable["data"]["id"].as_str().unwrap();
    let (_, approved) = resource_change_request(
        &routes,
        Method::POST,
        &format!("/api/v4/resources/changes/{writable_id}/confirm"),
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(approved["data"]["state"], "applied");
    let config = &store.records.lock().unwrap()[&("resource_fabric_config".into(), "1".into())]
        .0
        .clone();
    assert_eq!(config["ssh_hosts"][1]["roots"][0]["read_only"], false);
    assert_eq!(
        config["grants"][1]["capabilities"],
        json!(["workspace.read", "workspace.search", "workspace.write"])
    );
    let (status, error) = resource_change_request(
        &routes,
        Method::POST,
        "/api/v4/resources/changes",
        &admin,
        json!({"operation":"register_service","name":"Unauthorized credential",
            "endpoint":"https://person:credential@service.example.test"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!error.to_string().contains("person:credential"));
}

/// Deterministically opens a Fernet-sealed owner-bound Colab grant secret,
/// verifies its sealed contents, sets `expires_at = 1` (already expired), and
/// re-seals it with the same `.secret_encryption.key` so the refresh test never
/// sleeps on wall-clock time.
fn expire_bound_colab_grant_secret(
    key_file: &std::path::Path,
    owner_user_id: i64,
    grant_id: &str,
    sealed_token: &str,
) -> String {
    use base64::engine::general_purpose::URL_SAFE;
    use base64::Engine;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    #[rustfmt::skip]
    const SBOX: [u8; 256] = [
        0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
        0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
        0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
        0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
        0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
        0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
        0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
        0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
        0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
        0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
        0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
        0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
        0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
        0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
        0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
        0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
    ];
    #[rustfmt::skip]
    const INV_SBOX: [u8; 256] = [
        0x52,0x09,0x6a,0xd5,0x30,0x36,0xa5,0x38,0xbf,0x40,0xa3,0x9e,0x81,0xf3,0xd7,0xfb,
        0x7c,0xe3,0x39,0x82,0x9b,0x2f,0xff,0x87,0x34,0x8e,0x43,0x44,0xc4,0xde,0xe9,0xcb,
        0x54,0x7b,0x94,0x32,0xa6,0xc2,0x23,0x3d,0xee,0x4c,0x95,0x0b,0x42,0xfa,0xc3,0x4e,
        0x08,0x2e,0xa1,0x66,0x28,0xd9,0x24,0xb2,0x76,0x5b,0xa2,0x49,0x6d,0x8b,0xd1,0x25,
        0x72,0xf8,0xf6,0x64,0x86,0x68,0x98,0x16,0xd4,0xa4,0x5c,0xcc,0x5d,0x65,0xb6,0x92,
        0x6c,0x70,0x48,0x50,0xfd,0xed,0xb9,0xda,0x5e,0x15,0x46,0x57,0xa7,0x8d,0x9d,0x84,
        0x90,0xd8,0xab,0x00,0x8c,0xbc,0xd3,0x0a,0xf7,0xe4,0x58,0x05,0xb8,0xb3,0x45,0x06,
        0xd0,0x2c,0x1e,0x8f,0xca,0x3f,0x0f,0x02,0xc1,0xaf,0xbd,0x03,0x01,0x13,0x8a,0x6b,
        0x3a,0x91,0x11,0x41,0x4f,0x67,0xdc,0xea,0x97,0xf2,0xcf,0xce,0xf0,0xb4,0xe6,0x73,
        0x96,0xac,0x74,0x22,0xe7,0xad,0x35,0x85,0xe2,0xf9,0x37,0xe8,0x1c,0x75,0xdf,0x6e,
        0x47,0xf1,0x1a,0x71,0x1d,0x29,0xc5,0x89,0x6f,0xb7,0x62,0x0e,0xaa,0x18,0xbe,0x1b,
        0xfc,0x56,0x3e,0x4b,0xc6,0xd2,0x79,0x20,0x9a,0xdb,0xc0,0xfe,0x78,0xcd,0x5a,0xf4,
        0x1f,0xdd,0xa8,0x33,0x88,0x07,0xc7,0x31,0xb1,0x12,0x10,0x59,0x27,0x80,0xec,0x5f,
        0x60,0x51,0x7f,0xa9,0x19,0xb5,0x4a,0x0d,0x2d,0xe5,0x7a,0x9f,0x93,0xc9,0x9c,0xef,
        0xa0,0xe0,0x3b,0x4d,0xae,0x2a,0xf5,0xb0,0xc8,0xeb,0xbb,0x3c,0x83,0x53,0x99,0x61,
        0x17,0x2b,0x04,0x7e,0xba,0x77,0xd6,0x26,0xe1,0x69,0x14,0x63,0x55,0x21,0x0c,0x7d,
    ];
    const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

    let xtime = |x: u8| (x << 1) ^ (((x >> 7) & 1).wrapping_mul(0x1b));
    let gf_mul = |mut a: u8, mut b: u8| {
        let mut acc = 0u8;
        for _ in 0..8 {
            if (b & 1) != 0 {
                acc ^= a;
            }
            a = xtime(a);
            b >>= 1;
        }
        acc
    };

    let key_b64 = std::fs::read_to_string(key_file).expect("read .secret_encryption.key");
    let raw_key = URL_SAFE.decode(key_b64.trim()).expect("decode fernet key");
    assert_eq!(raw_key.len(), 32);
    let signing_key = &raw_key[..16];
    let enc_key = &raw_key[16..32];

    let mut w = [[0u8; 4]; 44];
    for i in 0..4 {
        w[i] = [
            enc_key[4 * i],
            enc_key[4 * i + 1],
            enc_key[4 * i + 2],
            enc_key[4 * i + 3],
        ];
    }
    for i in 4..44 {
        let mut temp = w[i - 1];
        if i % 4 == 0 {
            temp = [
                SBOX[temp[1] as usize] ^ RCON[i / 4 - 1],
                SBOX[temp[2] as usize],
                SBOX[temp[3] as usize],
                SBOX[temp[0] as usize],
            ];
        }
        for j in 0..4 {
            w[i][j] = w[i - 4][j] ^ temp[j];
        }
    }
    let mut round_keys = [[0u8; 16]; 11];
    for r in 0..11 {
        for c in 0..4 {
            round_keys[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
        }
    }

    let add_rk = |s: &mut [u8; 16], rk: &[u8; 16]| {
        for (a, &b) in s.iter_mut().zip(rk.iter()) {
            *a ^= b;
        }
    };
    let decrypt_block = |input: &[u8; 16]| -> [u8; 16] {
        let mut s = *input;
        add_rk(&mut s, &round_keys[10]);
        for r in (0..10).rev() {
            let t = s;
            s[1] = t[13];
            s[5] = t[1];
            s[9] = t[5];
            s[13] = t[9];
            s[2] = t[10];
            s[6] = t[14];
            s[10] = t[2];
            s[14] = t[6];
            s[3] = t[7];
            s[7] = t[11];
            s[11] = t[15];
            s[15] = t[3];
            for b in &mut s {
                *b = INV_SBOX[*b as usize];
            }
            add_rk(&mut s, &round_keys[r]);
            if r > 0 {
                for c in 0..4 {
                    let i = 4 * c;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    s[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
                    s[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
                    s[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
                    s[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
                }
            }
        }
        s
    };
    let encrypt_block = |input: &[u8; 16]| -> [u8; 16] {
        let mut s = *input;
        add_rk(&mut s, &round_keys[0]);
        for (r, rk) in round_keys.iter().enumerate().skip(1) {
            for b in &mut s {
                *b = SBOX[*b as usize];
            }
            let t = s;
            s[1] = t[5];
            s[5] = t[9];
            s[9] = t[13];
            s[13] = t[1];
            s[2] = t[10];
            s[6] = t[14];
            s[10] = t[2];
            s[14] = t[6];
            s[3] = t[15];
            s[7] = t[3];
            s[11] = t[7];
            s[15] = t[11];
            if r < 10 {
                for c in 0..4 {
                    let i = 4 * c;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    let all = a0 ^ a1 ^ a2 ^ a3;
                    s[i] = a0 ^ all ^ xtime(a0 ^ a1);
                    s[i + 1] = a1 ^ all ^ xtime(a1 ^ a2);
                    s[i + 2] = a2 ^ all ^ xtime(a2 ^ a3);
                    s[i + 3] = a3 ^ all ^ xtime(a3 ^ a0);
                }
            }
            add_rk(&mut s, rk);
        }
        s
    };

    // 1. Open and verify the production-sealed grant secret.
    let raw = URL_SAFE.decode(sealed_token.trim()).expect("decode fernet");
    assert_eq!(raw[0], 0x80);
    let ct_end = raw.len() - 32;
    let mut mac = <HmacSha256 as Mac>::new_from_slice(signing_key).unwrap();
    mac.update(&raw[..ct_end]);
    assert_eq!(mac.finalize().into_bytes().as_slice(), &raw[ct_end..]);
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&raw[9..25]);
    let mut plain = Vec::new();
    for chunk in raw[25..ct_end].chunks_exact(16) {
        let block: [u8; 16] = chunk.try_into().unwrap();
        let dec = decrypt_block(&block);
        for i in 0..16 {
            plain.push(dec[i] ^ prev[i]);
        }
        prev = block;
    }
    let pad = *plain.last().unwrap() as usize;
    plain.truncate(plain.len() - pad);

    let mut envelope: Value = serde_json::from_slice(&plain).expect("bound envelope json");
    assert_eq!(envelope["version"], 1);
    assert_eq!(envelope["owner_user_id"], owner_user_id);
    assert_eq!(envelope["purpose"], "colab.oauth");
    assert_eq!(envelope["record_id"], grant_id);
    let mut tokens: Value =
        serde_json::from_str(envelope["value"].as_str().unwrap()).expect("grant tokens json");
    assert_eq!(tokens["access"], "short-token");
    assert_eq!(tokens["refresh"], "persistent-refresh");
    assert!(tokens["expires_at"].as_i64().unwrap() > 1);

    // 2. Deterministically mark the access token expired and re-seal under the same binding.
    tokens["expires_at"] = json!(1);
    envelope["value"] = Value::String(tokens.to_string());
    let updated_plain = serde_json::to_vec(&envelope).unwrap();
    let pad_len = 16 - (updated_plain.len() % 16);
    let mut padded = updated_plain;
    padded.resize(padded.len() + pad_len, pad_len as u8);

    let iv = [0x42u8; 16];
    let mut out = Vec::with_capacity(1 + 8 + 16 + padded.len() + 32);
    out.push(0x80);
    out.extend_from_slice(&1_700_000_000u64.to_be_bytes());
    out.extend_from_slice(&iv);
    let mut prev = iv;
    for chunk in padded.chunks_exact(16) {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ prev[i];
        }
        let ct = encrypt_block(&block);
        out.extend_from_slice(&ct);
        prev = ct;
    }
    let mut mac = <HmacSha256 as Mac>::new_from_slice(signing_key).unwrap();
    mac.update(&out);
    out.extend_from_slice(&mac.finalize().into_bytes());
    URL_SAFE.encode(out)
}

#[tokio::test]
async fn colab_authorization_is_owner_bound_and_refreshes_after_api_restart() {
    use http_body_util::BodyExt;
    use std::{future::Future, pin::Pin};
    use tofu_front_host::routes::colab::{
        ColabBody, ColabNetworkError, ColabReply, ColabRequest, ColabTransport,
    };

    #[derive(Default)]
    struct Provider {
        exchanges: AtomicUsize,
        refreshes: AtomicUsize,
        lists: AtomicUsize,
    }

    impl ColabTransport for Provider {
        fn send<'a>(
            &'a self,
            owner: u64,
            request: ColabRequest,
            bearer: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>>
        {
            Box::pin(async move {
                assert_eq!(owner, 1);
                let spec =
                    json!({"variant":"VARIANT_GPU","accelerator":"T4","shape":"SHAPE_STANDARD"});
                let body = match request.url.as_str() {
                    "https://oauth2.googleapis.com/token" => {
                        assert!(bearer.is_none());
                        let ColabBody::Form(body) = request.body else {
                            panic!("expected OAuth form")
                        };
                        let fields: HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
                            .into_owned()
                            .collect();
                        assert_eq!(fields["client_id"], "oauth-client");
                        assert_eq!(fields["client_secret"], "oauth-secret");
                        match fields["grant_type"].as_str() {
                            "authorization_code" => {
                                assert_eq!(fields["code"], "google-code");
                                assert_eq!(fields["code_verifier"].len(), 64);
                                assert_eq!(
                                    fields["redirect_uri"],
                                    "https://tofu.example/proxy/15000/api/v4/resources/colab/oauth/callback"
                                );
                                self.exchanges.fetch_add(1, Ordering::SeqCst);
                                json!({"access_token":"short-token", "refresh_token":"persistent-refresh", "expires_in":1,
                                    "token_type":"Bearer", "scope":"https://www.googleapis.com/auth/colaboratory"})
                            }
                            "refresh_token" => {
                                assert_eq!(fields["refresh_token"], "persistent-refresh");
                                self.refreshes.fetch_add(1, Ordering::SeqCst);
                                json!({"access_token":"fresh-token", "expires_in":3600, "token_type":"Bearer"})
                            }
                            _ => panic!("unexpected grant type"),
                        }
                    }
                    "https://colaboratory.googleapis.com/v1beta/runtimes" => {
                        assert_eq!(bearer, Some("fresh-token"));
                        self.lists.fetch_add(1, Ordering::SeqCst);
                        json!({"runtimes":[{"name":"runtimes/t4","runtimeSpec":spec,
                            "connectionInfo":{"url":"https://opaque.invalid", "token":"runtime-secret"}}]})
                    }
                    "https://colaboratory.googleapis.com/v1beta/runtimespecs" => {
                        assert_eq!(bearer, Some("fresh-token"));
                        json!({"runtimeSpecs":[{"key":spec,"eligible":true}]})
                    }
                    origin => panic!("unexpected provider URL {origin}"),
                };
                Ok(ColabReply {
                    status: StatusCode::OK,
                    body,
                })
            })
        }
    }

    let directory = new_temp_dir("colab");
    let data_dir = directory.0.clone();
    std::fs::create_dir_all(data_dir.join("config")).unwrap();
    std::fs::write(
        data_dir.join("config/colab-oauth.json"),
        json!({
            "client_id":"oauth-client", "client_secret":"oauth-secret",
            "redirect_uri":"https://tofu.example/proxy/15000/api/v4/resources/colab/oauth/callback",
        })
        .to_string(),
    )
    .unwrap();
    let store = Wave7MockStore::new();
    let provider = Arc::new(Provider::default());
    let make_routes = || {
        NativeRoutes::with_store(store.clone())
            .with_data_dir(data_dir.clone())
            .with_colab_transport(provider.clone())
    };
    let admin = make_principal(1, "admin", &["admin"], false);
    let outside = make_principal(2, "outside", &["admin"], false);
    let reader = make_principal(1, "reader", &["capabilities"], false);
    let collection = "/api/v4/resources/colab";
    let authorize = "/api/v4/resources/colab/oauth/authorize";
    let callback = "/api/v4/resources/colab/oauth/callback";
    let routes = make_routes();
    assert_eq!(
        resource_change_request(&routes, Method::POST, authorize, &reader, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let (status, payload) =
        resource_change_request(&routes, Method::POST, authorize, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    let auth_url = url::Url::parse(payload["data"]["authorization_url"].as_str().unwrap()).unwrap();
    assert_eq!(auth_url.host_str(), Some("accounts.google.com"));
    let state = auth_url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1;
    let query = format!("state={state}&code=google-code");
    let headers = HeaderMap::new();
    let return_from_google = |principal| {
        routes.handle(
            &Method::GET,
            callback,
            Some(&query),
            &headers,
            bytes::Bytes::new(),
            Some(principal),
            "colab-callback",
        )
    };
    let outside_response = return_from_google(&outside).await.unwrap();
    assert_eq!(outside_response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        outside_response.headers()[http::header::LOCATION],
        "/proxy/15000/#/devices/colab/authorization-failed"
    );
    assert_eq!(provider.exchanges.load(Ordering::SeqCst), 0);
    let response = return_from_google(&admin).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[http::header::LOCATION],
        "/proxy/15000/#/devices/colab"
    );
    assert_eq!(
        response.headers()[http::header::REFERRER_POLICY],
        "no-referrer"
    );
    assert_eq!(
        return_from_google(&admin).await.unwrap().headers()[http::header::LOCATION],
        "/proxy/15000/#/devices/colab/authorization-failed"
    );
    assert_eq!(provider.exchanges.load(Ordering::SeqCst), 1);
    {
        let mut records = store.records.lock().unwrap();
        let (value, _) = records
            .get_mut(&("resource_fabric.colab.authorization.v1".into(), "1".into()))
            .unwrap();
        assert!(!value.to_string().contains("persistent-refresh"));
        assert!(!value.to_string().contains("short-token"));
        assert!(!value.to_string().contains(&*state));
        let grant_id = value["grant"]["id"].as_str().unwrap().to_owned();
        let sealed = value["grant"]["sealed_tokens"].as_str().unwrap().to_owned();
        let expired_sealed = expire_bound_colab_grant_secret(
            &data_dir.join("config/.secret_encryption.key"),
            1,
            &grant_id,
            &sealed,
        );
        value["grant"]["sealed_tokens"] = Value::String(expired_sealed);
    }
    drop(routes);

    let restarted = make_routes();
    let response = restarted
        .handle(
            &Method::GET,
            collection,
            None,
            &headers,
            bytes::Bytes::new(),
            Some(&admin),
            "colab-list",
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-store");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["data"]["runtimes"][0]["name"], "runtimes/t4");
    assert_eq!(body["data"]["runtime_specs"][0]["eligible"], true);
    assert!(!body.to_string().contains("runtime-secret"));
    assert!(!body.to_string().contains("opaque.invalid"));
    assert_eq!(provider.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(provider.lists.load(Ordering::SeqCst), 1);
    assert_eq!(
        resource_change_request(&restarted, Method::GET, collection, &outside, json!(null))
            .await
            .1["data"]["connected"],
        false
    );
    assert_eq!(provider.lists.load(Ordering::SeqCst), 1);
    assert_eq!(
        resource_change_request(&restarted, Method::DELETE, collection, &admin, json!({}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        resource_change_request(&restarted, Method::GET, collection, &admin, json!(null))
            .await
            .1["data"]["connected"],
        false
    );
    assert_eq!(provider.lists.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the loopback fixture and TOFU_TEST_WORKSPACE_SSH_ACCESS"]
async fn ssh_resource_refresh_preserves_the_approved_configuration_revision() {
    let access = std::env::var_os("TOFU_TEST_WORKSPACE_SSH_ACCESS").unwrap();
    let ssh: Value = serde_json::from_slice(&std::fs::read(access).unwrap()).unwrap();
    assert_eq!(ssh["host"], "127.0.0.1");
    let root = tempfile::tempdir().unwrap();
    let store = Wave7MockStore::new();
    let key = ("resource_fabric_config".into(), "1".into());
    store.records.lock().unwrap().insert(
        key.clone(),
        (
            json!({
                "ssh_hosts":[{"node_id":"ssh-fixture","name":"SSH fixture","ssh":ssh,"online":false,
                    "roots":[{"resource_id":"ssh-root","name":"SSD","path":root.path()}]}]
            }),
            5,
        ),
    );
    let routes = NativeRoutes::with_store(store.clone());
    let admin = make_principal(1, "ssh-admin", &["admin"], false);
    let collection = "/api/v4/resources/changes";
    let (status, draft) = resource_change_request(&routes, Method::POST, collection, &admin,
        json!({"operation":"register_service","name":"Status","endpoint":"https://status.example.test"})).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, response) = resource_change_request(
        &routes,
        Method::POST,
        "/api/v4/devices/fabric/ssh-hosts/ssh-fixture/discover",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["data"]["rev"], 5);
    assert_eq!(
        response["data"]["manifest"]["storage"]["roots"][0]["id"],
        "ssh-root"
    );
    assert_eq!(store.records.lock().unwrap()[&key].1, 5);
    let size = store.records.lock().unwrap()[&(
        "resource_fabric.ssh_observation.v1".into(),
        "1:ssh-fixture".into(),
    )]
        .0
        .to_string()
        .len();
    eprintln!("Settled SSH observation: {size} JSON bytes");

    let (status, snapshot) = resource_change_request(
        &routes,
        Method::GET,
        "/api/v4/resources",
        &admin,
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{snapshot}");
    let node = snapshot["data"]["resource_center"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "ssh-fixture")
        .unwrap();
    assert_eq!(node["online"], true);
    assert!(node["storage"]["disk_total_gib"].as_f64().is_some());

    let confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, receipt) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
    assert_eq!(receipt["data"]["revision"], 6);
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_migration_copies_replays_a_lost_cutover_and_checks_rollback() {
    exercise_workspace_migration(None).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the loopback fixture and TOFU_TEST_WORKSPACE_SSH_ACCESS"]
async fn workspace_migration_over_ssh_confirms_replays_and_rolls_back() {
    let access = std::env::var_os("TOFU_TEST_WORKSPACE_SSH_ACCESS").unwrap();
    let access = serde_json::from_slice(&std::fs::read(access).unwrap()).unwrap();
    exercise_workspace_migration(Some(access)).await;
}

#[cfg(target_os = "linux")]
async fn list_workspace_paths(
    data: &std::path::Path,
    owner: u64,
    uri: &'static str,
) -> std::io::Result<Vec<String>> {
    use tofu_resource_fabric::{
        network::relay_socket,
        workspace_directory::{DirectoryListing, DirectoryOptions},
        workspace_file::{WorkspaceDirectoryRequest, WorkspaceReadRequest},
    };
    let data = data.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let socket = relay_socket::connect(&data, std::time::Duration::from_secs(15))?;
        let options = DirectoryOptions {
            recursive: false,
            include_ignored: false,
            max_entries: 2,
        };
        let request = WorkspaceReadRequest::Directory(WorkspaceDirectoryRequest {
            uri: uri.into(),
            directory: options,
        });
        let prefix = relay_socket::request_workspace_read(socket, owner, &request)?;
        let listing = DirectoryListing::decode(prefix, options)?;
        assert!(!listing.truncated);
        Ok(listing
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect())
    })
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
async fn mutate_fixture_file(
    data: &std::path::Path,
    uri: &str,
    operation: tofu_resource_fabric::workspace_mutation::FileMutation,
) -> Result<String, String> {
    use tofu_resource_fabric::{
        network::relay_socket, workspace_mutation::WorkspaceMutationRequest,
    };
    let data = data.to_path_buf();
    let uri = uri.to_owned();
    tokio::task::spawn_blocking(move || {
        let socket = relay_socket::connect(&data, std::time::Duration::from_secs(25)).unwrap();
        relay_socket::request_workspace_mutation(
            socket,
            1,
            &WorkspaceMutationRequest { uri, operation },
        )
        .expect("Home delivered a workspace write receipt")
    })
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
async fn verify_workspace_upload(data: &std::path::Path, uri: &str, path: &std::path::Path) {
    use tofu_resource_fabric::{
        network::relay_socket,
        workspace_mutation::{FileUpload, WorkspaceUploadRequest},
    };
    let data = data.to_path_buf();
    let uri = uri.to_owned();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let payload: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let upload = |body: &[u8], bytes, overwrite| {
            let stream = relay_socket::connect(&data, std::time::Duration::from_secs(25)).unwrap();
            relay_socket::upload_workspace_file(
                stream,
                1,
                &WorkspaceUploadRequest {
                    uri: uri.clone(),
                    file: FileUpload { bytes, overwrite },
                },
                body,
            )
            .expect("Home returned the upload receipt")
        };
        let description = upload(&payload, payload.len() as u64, false).unwrap();
        assert_eq!(
            description,
            format!("wrote {} bytes to {uri}", payload.len())
        );
        assert!(upload(b"incomplete", 100, true).is_err());
        assert!(std::fs::read(&path).unwrap() == payload);
        std::fs::remove_file(path).unwrap();
    })
    .await
    .unwrap();
}

#[cfg(unix)]
async fn exercise_workspace_migration(ssh: Option<tofu_resource_fabric::access::SshAccess>) {
    #[cfg(target_os = "linux")]
    let home_target = ssh.is_none();
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let target = scratch.path().join("target");
    let data = scratch.path().join("data");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(source.join("payload.bin"), [0, 0x80, 0xff]).unwrap();
    let store = Wave7MockStore::new();
    let config_key = ("resource_fabric_config".to_owned(), "1".to_owned());
    let mut config = json!({
        "home_roots":[
            {"resource_id":"source","name":"Source","path":source,"filesystem_id":"one"},
            {"resource_id":"target","name":"Target","path":target,"filesystem_id":"two"}
        ],
        "grants":[
            {"id":"source-rw","node_id":"home","resource_id":"source","capabilities":["workspace.read","workspace.search","workspace.write"]},
            {"id":"target-rw","node_id":"home","resource_id":"target","capabilities":["workspace.read","workspace.search","workspace.write"]}
        ],
        "workspaces":[{"id":"project","name":"Sample project","bindings":[
            {"alias":"files","node_id":"home","resource_id":"source","mode":"read_write","primary":true}
        ]}]
    });
    let destination_name = if ssh.is_some() {
        "SSH fixture"
    } else {
        "Tofu Home"
    };
    #[cfg(target_os = "linux")]
    if home_target {
        for grant in config["grants"].as_array_mut().unwrap() {
            grant["capabilities"]
                .as_array_mut()
                .unwrap()
                .push(json!("workspace.exec"));
        }
    }
    if let Some(access) = ssh {
        assert_eq!(access.host, "127.0.0.1");
        let node = tofu_resource_fabric::NodeId::parse("ssh-fixture").unwrap();
        let manifest = tofu_resource_fabric::adapters::ssh::discover_host(
            access.clone(),
            node.clone(),
            "SSH fixture",
        )
        .unwrap();
        let target_root = config["home_roots"].as_array_mut().unwrap().pop().unwrap();
        config["grants"][1]["node_id"] = json!(node);
        config["ssh_manifests"] = json!([manifest]);
        config["ssh_hosts"] = json!([{
            "node_id": node, "name": "SSH fixture", "ssh": access, "online": false,
            "roots": [target_root], "read_write": true
        }]);
    }
    store
        .records
        .lock()
        .unwrap()
        .insert(config_key.clone(), (config, 1));
    let admin = make_principal(1, "admin", &["admin"], false);
    let reader = make_principal(1, "chat", &["capabilities"], false);
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data);
    let collection = "/api/v4/resources/changes";
    let (status, draft) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        json!({
            "operation":"move_workspace","selection":{
                "workspace":"Sample project","destination_node":destination_name
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let preview = &draft["data"]["workspace_move_review"];
    assert_eq!(preview["address"], "tofu://workspace/project/files/");
    assert_eq!(preview["source"]["path"], json!(source));
    assert_eq!(preview["destination"]["name"], destination_name);
    assert_eq!(preview["destination"]["path"], json!(target));
    assert_eq!(
        draft["data"]["preview"]["intent"]["target_resource_id"],
        "target"
    );
    let id = draft["data"]["id"].as_str().unwrap();
    let confirm = format!("{collection}/{id}/confirm");
    assert!(!target.join("payload.bin").exists());
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &reader, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    #[cfg(target_os = "linux")]
    let _workspace_relay = tofu_front_host::resource_egress::Listener::bind(
        &data,
        1,
        NativeRoutes::with_store(store.clone()).with_data_dir(&data),
        |pid| pid == std::process::id(),
    )
    .unwrap();
    #[cfg(target_os = "linux")]
    if home_target {
        use tofu_resource_fabric::network::relay_socket::WorkspaceDispatch;
        let WorkspaceDispatch::Local(running) =
            request_home_workspace_fixture(&data, "Sample project", None).await
        else {
            panic!("The Home did not lease the active workspace.");
        };
        assert_eq!(running.directory_path().canonicalize().unwrap(), source);
        let (status, refusal) =
            resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(!target.join("payload.bin").exists());
        drop(running);
    }
    store.lose_resource_receipt.store(true, Ordering::SeqCst);
    let (status, receipt) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{receipt}");
    assert_eq!(
        std::fs::read(target.join("payload.bin")).unwrap(),
        [0, 0x80, 0xff]
    );
    assert_eq!(
        std::fs::read(source.join("payload.bin")).unwrap(),
        [0, 0x80, 0xff]
    );
    drop(routes);
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data);
    let (status, applied) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["state"], "applied", "{applied}");
    assert_eq!(
        applied["data"]["workspace_migration"]["version"]["bytes"],
        3
    );
    let size = store.records.lock().unwrap()
        [&("resource_fabric.change.v1".into(), format!("1:{id}"))]
        .0
        .to_string()
        .len();
    eprintln!("Settled workspace migration record: {size} JSON bytes");
    let lease = std::fs::read_dir(data.join("resource-workspace-leases"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(lease.metadata().unwrap().len(), 0);

    assert_eq!(
        store.records.lock().unwrap()[&config_key].0["workspaces"][0]["bindings"][0]["resource_id"],
        "target"
    );
    assert_eq!(store.records.lock().unwrap()[&config_key].1, 2);
    #[cfg(target_os = "linux")]
    if home_target {
        use tofu_resource_fabric::network::relay_socket::WorkspaceDispatch;
        let WorkspaceDispatch::Local(moved) =
            request_home_workspace_fixture(&data, "Sample project", None).await
        else {
            panic!("The workspace name stopped resolving after migration.");
        };
        assert_eq!(moved.directory_path().canonicalize().unwrap(), target);
    }
    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::{network::relay_socket, workspace_file::WorkspaceFileRequest};
        let dir = data.clone();
        std::fs::remove_file(source.join("payload.bin")).unwrap();
        assert_eq!(
            list_workspace_paths(&data, 1, "tofu://workspace/project/files/")
                .await
                .unwrap(),
            ["payload.bin"],
        );
        let result = tokio::task::spawn_blocking(move || {
            let socket = relay_socket::connect(&dir, std::time::Duration::from_secs(15))?;
            relay_socket::request_workspace_file(
                socket,
                1,
                &WorkspaceFileRequest {
                    uri: "tofu://workspace/project/files/payload.bin".into(),
                    max_bytes: 2,
                },
            )
        })
        .await
        .unwrap();
        std::fs::write(source.join("payload.bin"), [0, 0x80, 0xff]).unwrap();
        let prefix = result.unwrap();
        assert_eq!(prefix.total_bytes, 3);
        assert_eq!(prefix.bytes, [0, 0x80]);

        verify_workspace_upload(
            &data,
            "tofu://workspace/project/files/download.bin",
            &target.join("download.bin"),
        )
        .await;
        if home_target {
            use rustix::fs::{flock, FlockOperation};
            use tofu_resource_fabric::workspace_mutation::{
                FileMutation, TextEdit, WorkspaceMutationRequest,
            };
            let uri = "tofu://workspace/project/files/notes.txt";
            let mutate = |operation| {
                let dir = data.clone();
                tokio::task::spawn_blocking(move || {
                    let socket =
                        relay_socket::connect(&dir, std::time::Duration::from_secs(15)).unwrap();
                    relay_socket::request_workspace_mutation(
                        socket,
                        1,
                        &WorkspaceMutationRequest {
                            uri: uri.into(),
                            operation,
                        },
                    )
                    .unwrap()
                })
            };
            let large_text = "alpha".repeat(16 * 1024);
            let write = || FileMutation::Write {
                content: large_text.clone(),
                append: false,
                overwrite: false,
            };
            let exclusive = std::fs::File::open(lease.path()).unwrap();
            flock(&exclusive, FlockOperation::NonBlockingLockExclusive).unwrap();
            assert!(mutate(write())
                .await
                .unwrap()
                .unwrap_err()
                .contains("migration in progress"));
            drop(exclusive);
            assert!(!target.join("notes.txt").exists());

            let approved = store.records.lock().unwrap()[&config_key].0.clone();
            {
                let mut records = store.records.lock().unwrap();
                let (settings, _) = records.get_mut(&config_key).unwrap();
                settings["grants"][1]["capabilities"] =
                    json!(["workspace.read", "workspace.search"]);
            }
            assert!(mutate(write())
                .await
                .unwrap()
                .unwrap_err()
                .contains("workspace.write"));
            {
                let mut records = store.records.lock().unwrap();
                let (settings, _) = records.get_mut(&config_key).unwrap();
                *settings = approved.clone();
                settings["workspaces"][0]["bindings"][0]["mode"] = json!("read_only");
            }
            assert!(mutate(write())
                .await
                .unwrap()
                .unwrap_err()
                .contains("read-only"));
            store
                .records
                .lock()
                .unwrap()
                .get_mut(&config_key)
                .unwrap()
                .0 = approved;
            assert!(!target.join("notes.txt").exists());

            assert_eq!(
                mutate(write()).await.unwrap().unwrap(),
                format!("wrote {} bytes to {uri}", large_text.len())
            );
            assert_eq!(
                std::fs::read_to_string(target.join("notes.txt")).unwrap(),
                large_text
            );
            assert!(!source.join("notes.txt").exists());
            mutate(FileMutation::Edit {
                edits: vec![TextEdit {
                    target: "alpha".into(),
                    replacement: "beta".into(),
                    replace_all: true,
                }],
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(target.join("notes.txt")).unwrap(),
                "beta".repeat(16 * 1024)
            );
            std::fs::remove_file(target.join("notes.txt")).unwrap();
        } else {
            use tofu_resource_fabric::workspace_mutation::{FileMutation, TextEdit};
            let uri = "tofu://workspace/project/files/notes.txt";
            let text = "before".repeat(16 * 1024);
            assert_eq!(
                mutate_fixture_file(
                    &data,
                    uri,
                    FileMutation::Write {
                        content: text.clone(),
                        append: false,
                        overwrite: false,
                    }
                )
                .await
                .unwrap(),
                format!("wrote {} bytes to {uri}", text.len())
            );
            assert!(!source.join("notes.txt").exists());
            store
                .lose_workspace_write_clear
                .store(true, Ordering::SeqCst);
            mutate_fixture_file(
                &data,
                uri,
                FileMutation::Edit {
                    edits: vec![TextEdit {
                        target: "before".into(),
                        replacement: "after".into(),
                        replace_all: true,
                    }],
                },
            )
            .await
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(target.join("notes.txt")).unwrap(),
                "after".repeat(16 * 1024)
            );
            let records = store.records.lock().unwrap();
            let (stream, _) = &records[&(
                "resource_fabric.workspace_write.v1".into(),
                "1:project:files".into(),
            )];
            assert_eq!(stream["pending"]["transport"], "ssh");
            assert_eq!(stream["sequence"], 4);
            drop(records);
            std::fs::remove_file(target.join("notes.txt")).unwrap();
        }
    }

    let (_, draft) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        json!({"operation":"rollback_workspace","change_id":id}),
    )
    .await;
    let rollback = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    std::fs::write(target.join("later"), b"newer work").unwrap();
    let (_, conflict) =
        resource_change_request(&routes, Method::POST, &rollback, &admin, json!({})).await;
    assert_eq!(
        conflict["data"]["state"], "needs_reconciliation",
        "{conflict}"
    );
    assert_eq!(store.records.lock().unwrap()[&config_key].1, 2);
    assert_eq!(std::fs::read(target.join("later")).unwrap(), b"newer work");

    std::fs::remove_file(target.join("later")).unwrap();
    let (_, draft) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        json!({"operation":"rollback_workspace","change_id":id}),
    )
    .await;
    let rollback = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (_, rolled_back) =
        resource_change_request(&routes, Method::POST, &rollback, &admin, json!({})).await;
    assert_eq!(rolled_back["data"]["state"], "applied", "{rolled_back}");
    assert_eq!(
        store.records.lock().unwrap()[&config_key].0["workspaces"][0]["bindings"][0]["resource_id"],
        "source"
    );
    assert_eq!(store.records.lock().unwrap()[&config_key].1, 3);
    assert_eq!(
        std::fs::read(target.join("payload.bin")).unwrap(),
        [0, 0x80, 0xff]
    );
}

#[tokio::test]
async fn service_endpoint_cutover_checks_readiness_preserves_identity_and_rolls_back() {
    use tofu_front_host::routes::resource_endpoint_probe::{
        ResourceEndpointNetworkError, ResourceEndpointProbe,
    };
    struct Probe {
        status: AtomicUsize,
        calls: Mutex<Vec<(u64, String)>>,
    }
    impl ResourceEndpointProbe for Probe {
        fn status<'a>(
            &'a self,
            owner: u64,
            url: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<StatusCode, ResourceEndpointNetworkError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push((owner, url.to_owned()));
                Ok(StatusCode::from_u16(self.status.load(Ordering::SeqCst) as u16).unwrap())
            })
        }
    }
    let store = Wave7MockStore::new();
    let probe = Arc::new(Probe {
        status: AtomicUsize::new(302),
        calls: Mutex::new(Vec::new()),
    });
    let routes =
        NativeRoutes::with_store(store.clone()).with_resource_endpoint_probe(probe.clone());
    let reader = make_principal(1, "chat", &["capabilities"], false);
    let admin = make_principal(1, "admin", &["admin"], false);
    let outsider = make_principal(2, "outside", &["admin"], false);
    let collection = "/api/v4/resources/changes";
    let old = "https://old.example.test/v1";
    let new = "https://ready.example.test/v1";
    let ready = "https://ready.example.test/health";
    let (status, registration) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        json!({"operation":"register_service", "name":"Metrics", "endpoint":old}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{registration}");
    let service = registration["data"]["preview"]["resource_id"]
        .as_str()
        .unwrap();
    let registration_confirm = format!(
        "{collection}/{}/confirm",
        registration["data"]["id"].as_str().unwrap()
    );
    assert_eq!(
        resource_change_request(
            &routes,
            Method::POST,
            &registration_confirm,
            &admin,
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );

    let (status, _) = resource_change_request(&routes, Method::POST, collection, &reader,
        json!({"operation":"move_service", "service_id":service, "endpoint":new, "health_endpoint":"https://other.example.test/health"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, move_draft) = resource_change_request(&routes, Method::POST, collection, &reader,
        json!({"operation":"move_service", "service_id":service, "endpoint":new, "health_endpoint":ready})).await;
    assert_eq!(status, StatusCode::CREATED, "{move_draft}");
    let move_id = move_draft["data"]["id"].as_str().unwrap();
    let confirm = format!("{collection}/{move_id}/confirm");
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &reader, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &outsider, json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(probe.calls.lock().unwrap().is_empty());

    let (status, _) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let key = ("resource_fabric_config".to_owned(), "1".to_owned());
    assert_eq!(
        store.records.lock().unwrap()[&key].0["service_nodes"][0]["services"][0]["endpoint_ref"],
        old
    );
    probe.status.store(204, Ordering::SeqCst);
    store.lose_resource_receipt.store(true, Ordering::SeqCst);
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(store.records.lock().unwrap()[&key].1, 2);
    drop(routes);

    let routes =
        NativeRoutes::with_store(store.clone()).with_resource_endpoint_probe(probe.clone());
    let (_, applied) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(applied["data"]["state"], "applied", "{applied}");
    assert_eq!(applied["data"]["service_endpoint"]["target"], new);
    assert_eq!(
        probe.calls.lock().unwrap().as_slice(),
        &[(1, ready.into()), (1, ready.into())]
    );
    let published =
        store.records.lock().unwrap()[&key].0["service_nodes"][0]["services"][0].clone();
    assert_eq!(published["endpoint_ref"], new);
    assert_eq!(published["service_id"], service);
    assert_eq!(published["resource_id"], service);

    let old_readiness = "https://old.example.test/ready";
    let (_, rollback) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        json!({"operation":"rollback_service","change_id":move_id,"health_endpoint":old_readiness}),
    )
    .await;
    let rollback = format!(
        "{collection}/{}/confirm",
        rollback["data"]["id"].as_str().unwrap()
    );
    let (_, restored) =
        resource_change_request(&routes, Method::POST, &rollback, &admin, json!({})).await;
    assert_eq!(restored["data"]["state"], "applied", "{restored}");
    assert_eq!(
        probe.calls.lock().unwrap().last(),
        Some(&(1, old_readiness.into()))
    );
    assert_eq!(
        store.records.lock().unwrap()[&key].0["service_nodes"][0]["services"][0]["endpoint_ref"],
        old
    );
    assert_eq!(store.records.lock().unwrap()[&key].1, 3);
    let size = store.records.lock().unwrap()
        [&("resource_fabric.change.v1".into(), format!("1:{move_id}"))]
        .0
        .to_string()
        .len();
    eprintln!("Settled service cutover record: {size} JSON bytes");
}

#[tokio::test]
async fn model_endpoint_review_pins_grants_and_revision_then_recovers_cutover_and_rollback() {
    use tofu_front_host::routes::resource_endpoint_probe::{
        ModelCatalogProbe, ResourceEndpointNetworkError, ResourceEndpointProbe,
    };
    struct Catalog {
        ready: AtomicBool,
        urls: Mutex<Vec<String>>,
    }
    impl ResourceEndpointProbe for Catalog {
        fn status<'a>(
            &'a self,
            _: u64,
            _: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<StatusCode, ResourceEndpointNetworkError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { panic!("a model needs catalog identity evidence") })
        }

        fn has_model<'a>(
            &'a self,
            request: ModelCatalogProbe<'a>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<bool, ResourceEndpointNetworkError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                assert_eq!(request.owner, 1);
                assert_eq!(request.wire_models, &["local-model-wire"]);
                assert!(request.bearer.is_none());
                self.urls.lock().unwrap().push(request.url.into());
                Ok(self.ready.load(Ordering::SeqCst))
            })
        }
    }
    let doc = json!({
        "contract_version":"tofu.model-routing/v2", "revision":1,
        "creators":[{"creator_id":"fixture","name":"Fixture"}],
        "models":[{"creator_id":"fixture","model_id":"local-model","display_name":"Local Model",
            "capabilities":["text"], "context_window":4096, "quality_rank":1,"lifecycle":"stable"}],
        "providers":[{"provider_id":"fixture-provider","name":"Fixture","scope":"owner"}],
        "provider_accesses":[{"provider_access_id":"local-access","provider_id":"fixture-provider","enabled":true,"quota_policy":{}}],
        "connections":[
            {"connection_id":"old","provider_access_id":"local-access","base_url":"http://127.0.0.1:8010/v1",
                "protocol":"local","enabled":true,"priority":0,"extra_headers":{}},
            {"connection_id":"new","provider_access_id":"local-access","base_url":"http://127.0.0.1:8011/v1",
                "protocol":"local","enabled":true,"priority":0,"extra_headers":{}}
        ],
        "credentials":[{"credential_id":"local-credential","provider_access_id":"local-access","kind":"local_identity",
            "secret_reference":"","key_hint":"","enabled":true,"authorization":{
                "connection_ids":["old","new"],"models":[{"creator_id":"fixture","model_id":"local-model"}]
            },"quota_policy":{}}],
        "offerings":[{"offering_id":"local-offering","provider_access_id":"local-access","identity_state":"confirmed",
            "model":{"creator_id":"fixture","model_id":"local-model"},"enabled":true,"capabilities":["text"],"context_window":4096,"stale":false,"priority":0}],
        "deployments":[{"deployment_id":"local-deployment","offering_id":"local-offering","connection_id":"old",
            "wire_model_id":"local-model-wire","identity_confidence":"high","probe_status":"passed","priority":0}]
    });
    let store = Wave7MockStore::new();
    let key = (1, "default".to_owned());
    store
        .model_routing
        .lock()
        .unwrap()
        .insert(key.clone(), json!({"revision":1,"document":doc}));
    let catalog = Arc::new(Catalog {
        ready: AtomicBool::new(false),
        urls: Mutex::new(Vec::new()),
    });
    let routes =
        NativeRoutes::with_store(store.clone()).with_resource_endpoint_probe(catalog.clone());
    let reader = make_principal(1, "chat", &["capabilities"], false);
    let admin = make_principal(1, "admin", &["admin"], false);
    let mut other_tenant = make_principal(1, "same-owner-other-tenant", &["admin"], false);
    other_tenant.tenant_id = Some("different-scope".into());
    let collection = "/api/v4/resources/changes";
    let (status, draft) = resource_change_request(&routes, Method::POST, collection, &reader, json!({
        "operation":"move_model_endpoint","deployment_id":"local-model","target_connection_id":"new"
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let id = draft["data"]["id"].as_str().unwrap();
    let review = format!("{collection}/{id}");
    let confirm = format!("{review}/confirm");
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert!(catalog.urls.lock().unwrap().is_empty());
    let (status, prepared) = resource_change_request(
        &routes,
        Method::POST,
        &format!("{review}/prepare"),
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert_eq!(prepared["data"]["state"], "model_endpoint_reviewed");
    assert_eq!(
        prepared["data"]["model_endpoint"]["after"]["target"]["endpoint"],
        "http://127.0.0.1:8011/v1"
    );
    assert_eq!(
        resource_change_request(&routes, Method::GET, &review, &other_tenant, json!(null))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(store.model_routing.lock().unwrap()[&key]["revision"], 1);

    catalog.ready.store(true, Ordering::SeqCst);
    store.lose_resource_receipt.store(true, Ordering::SeqCst);
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(routes);
    let routes =
        NativeRoutes::with_store(store.clone()).with_resource_endpoint_probe(catalog.clone());
    let (status, applied) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["state"], "applied", "{applied}");
    assert_eq!(catalog.urls.lock().unwrap().len(), 2);
    let bytes = store.records.lock().unwrap()
        [&("resource_fabric.change.v1".into(), format!("1:{id}"))]
        .0
        .to_string()
        .len();
    eprintln!("Settled model endpoint record: {bytes} JSON bytes");
    let changed = store.model_routing.lock().unwrap()[&key].clone();
    assert_eq!(
        changed["document"]["deployments"][0]["connection_id"],
        "new"
    );
    assert_eq!(
        changed["document"]["deployments"][0]["deployment_id"],
        "local-deployment"
    );
    assert_eq!(changed["document"]["credentials"], doc["credentials"]);
    assert_eq!(changed["document"]["models"], doc["models"]);
    assert_eq!(changed["revision"], 2);

    let (_, rollback) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        json!({
            "operation":"rollback_model_endpoint","change_id":id
        }),
    )
    .await;
    let rollback = format!("{collection}/{}", rollback["data"]["id"].as_str().unwrap());
    let (status, prepared) = resource_change_request(
        &routes,
        Method::POST,
        &format!("{rollback}/prepare"),
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (_, restored) = resource_change_request(
        &routes,
        Method::POST,
        &format!("{rollback}/confirm"),
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(restored["data"]["state"], "applied", "{restored}");
    assert_eq!(
        catalog.urls.lock().unwrap().last().map(String::as_str),
        Some("http://127.0.0.1:8010/v1/models")
    );
    let restored = store.model_routing.lock().unwrap()[&key].clone();
    assert_eq!(
        restored["document"]["deployments"][0]["connection_id"],
        "old"
    );
    assert_eq!(restored["revision"], 3);
    let mut no_grant = restored;
    no_grant["revision"] = json!(4);
    no_grant["document"]["revision"] = json!(4);
    no_grant["document"]["credentials"][0]["authorization"]["connection_ids"] = json!(["old"]);
    store.model_routing.lock().unwrap().insert(key, no_grant);
    let (_, missing_grant) = resource_change_request(&routes, Method::POST, collection, &reader, json!({
        "operation":"move_model_endpoint","deployment_id":"local-deployment","target_connection_id":"new"
    })).await;
    let denied = format!(
        "{collection}/{}/prepare",
        missing_grant["data"]["id"].as_str().unwrap()
    );
    let (status, problem) =
        resource_change_request(&routes, Method::POST, &denied, &admin, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert!(problem["detail"]
        .as_str()
        .unwrap()
        .contains("existing model grant"));
    assert_eq!(catalog.urls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn oci_service_starts_after_confirmation_and_registers_only_when_ready() {
    use tofu_front_host::routes::{
        resource_endpoint_probe::{ResourceEndpointNetworkError, ResourceEndpointProbe},
        resource_oci_runtime::{OciRuntime, OciRuntimeFailure},
    };
    use tofu_resource_fabric::oci_service::{OciService, OciServiceSpec};

    struct Runtime {
        calls: Mutex<Vec<String>>,
        ready: AtomicBool,
    }
    impl OciRuntime for Runtime {
        fn ensure<'a>(
            &'a self,
            owner: u64,
            change: &'a str,
            spec: &'a OciServiceSpec,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<OciService, OciRuntimeFailure>> + Send + 'a,
            >,
        > {
            Box::pin(async move {
                assert_eq!(owner, 1);
                assert_eq!(spec.readiness_path, "/health");
                assert_eq!(spec.container_port, 8080);
                assert!(spec.image.ends_with(&"b".repeat(64)));
                self.calls.lock().unwrap().push(change.into());
                Ok(OciService {
                    container_id: "a".repeat(64),
                    host_port: 41001,
                })
            })
        }
    }
    impl ResourceEndpointProbe for Runtime {
        fn status<'a>(
            &'a self,
            owner: u64,
            url: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<StatusCode, ResourceEndpointNetworkError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                assert_eq!(owner, 1);
                assert_eq!(url, "http://127.0.0.1:41001/health");
                Ok(if self.ready.load(Ordering::SeqCst) {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                })
            })
        }
    }

    let store = Wave7MockStore::new();
    let runtime = Arc::new(Runtime {
        calls: Mutex::new(Vec::new()),
        ready: AtomicBool::new(false),
    });
    let routes = NativeRoutes::with_store(store.clone())
        .with_resource_oci_runtime(runtime.clone())
        .with_resource_endpoint_probe(runtime.clone());
    let admin = make_principal(1, "admin", &["admin"], false);
    let reader = make_principal(1, "chat", &["capabilities"], false);
    let collection = "/api/v4/resources/changes";
    let make = |image: String| {
        json!({"operation":"deploy_oci_service","spec":{
            "name":"Metrics","image":image,"container_port":8080,"readiness_path":"/health",
        }})
    };
    let (status, _) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        make("registry.example.test/metrics:latest".into()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, draft) = resource_change_request(
        &routes,
        Method::POST,
        collection,
        &reader,
        make(format!(
            "registry.example.test/metrics@sha256:{}",
            "b".repeat(64)
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let id = draft["data"]["id"].as_str().unwrap();
    let confirm = format!("{collection}/{id}/confirm");
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &reader, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(runtime.calls.lock().unwrap().is_empty());

    let (_, running) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(running["data"]["state"], "applying", "{running}");
    let key = ("resource_fabric_config".into(), "1".into());
    assert!(!store.records.lock().unwrap().contains_key(&key));
    runtime.ready.store(true, Ordering::SeqCst);
    store.lose_resource_receipt.store(true, Ordering::SeqCst);
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(routes);
    let routes = NativeRoutes::with_store(store.clone())
        .with_resource_oci_runtime(runtime.clone())
        .with_resource_endpoint_probe(runtime.clone());
    let (status, applied) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["state"], "applied");
    assert_eq!(
        applied["data"]["oci_service"]["endpoint"],
        "http://127.0.0.1:41001"
    );
    assert_eq!(
        runtime.calls.lock().unwrap().as_slice(),
        &[id.to_owned(), id.to_owned()]
    );
    let stored = store.records.lock().unwrap()[&key].clone();
    assert_eq!(stored.1, 1);
    assert_eq!(
        stored.0["service_nodes"][0]["services"][0]["health"],
        "healthy"
    );
    let bytes = store.records.lock().unwrap()
        [&("resource_fabric.change.v1".into(), format!("1:{id}"))]
        .0
        .to_string()
        .len();
    eprintln!("Settled OCI service record: {bytes} JSON bytes");
}

#[cfg(unix)]
#[path = "native_routes_wave7/native_workspace.rs"]
mod native_workspace;
