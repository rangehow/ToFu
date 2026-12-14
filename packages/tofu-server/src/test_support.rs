//! Shared in-process test fixtures for unit suites in `tofu-server`.
//!
//! Provides a fast, hermetic in-process `AuthorityDatabase` storage.v2 frame
//! server with optional deterministic per-operation fault injection, plus an
//! in-memory `StreamingTransportPort` and seed helpers (wallet, model routing).

use std::collections::VecDeque;
use std::io::{BufReader, Cursor};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tempfile::TempDir;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::provider_wire::{
    StreamingHttpBody, StreamingTransportPort, TransportFailure,
};
use tofu_core_rs::wire::SealedRequest;
use tofu_db::authority::AuthorityDatabase;
use tofu_db::protocol::{read_frame, write_frame, Message, Response};
use tofu_db::semantic::{admit_request, AuthenticatedScope};
use tofu_db::semantic_executor::execute_admitted_request;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

pub(crate) const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";

pub(crate) type FaultHook = Box<dyn FnMut(&str, &Value) -> Option<&'static str> + Send>;

pub(crate) struct TestAuthority {
    _root: TempDir,
    pub(crate) port: u16,
    pub(crate) owner: u64,
    pub(crate) seen: Arc<Mutex<Vec<(String, Value)>>>,
    fault: Arc<Mutex<Option<FaultHook>>>,
    listener: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl TestAuthority {
    pub(crate) fn start(owner: u64) -> Self {
        let root = tempfile::tempdir().expect("create test authority tempdir");
        let db = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.path().join("authority"))
                .expect("initialize AuthorityDatabase"),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test authority");
        let port = listener.local_addr().expect("listener addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let fault: Arc<Mutex<Option<FaultHook>>> = Arc::new(Mutex::new(None));
        let stopping = Arc::new(AtomicBool::new(false));

        let accept_seen = Arc::clone(&seen);
        let accept_fault = Arc::clone(&fault);
        let accept_stop = Arc::clone(&stopping);
        let accept = thread::spawn(move || {
            for stream in listener.incoming() {
                if accept_stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = stream else {
                    break;
                };
                let db = Arc::clone(&db);
                let seen = Arc::clone(&accept_seen);
                let fault = Arc::clone(&accept_fault);
                thread::spawn(move || serve_connection(stream, db, owner, seen, fault));
            }
        });

        Self {
            _root: root,
            port,
            owner,
            seen,
            fault,
            listener: Some((stopping, accept)),
        }
    }

    pub(crate) fn client(&self) -> Arc<StorageV2Client> {
        self.client_for_owner(self.owner)
    }

    pub(crate) fn client_for_owner(&self, owner: u64) -> Arc<StorageV2Client> {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            self.port,
            TEST_TOKEN.as_bytes(),
            owner,
            Some(1),
        ))
        .expect("build StorageV2Client");
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        Arc::new(client)
    }

    pub(crate) fn set_fault(
        &self,
        hook: impl FnMut(&str, &Value) -> Option<&'static str> + Send + 'static,
    ) {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
    }

    pub(crate) fn clear_fault(&self) {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn seen_operations(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(op, _)| op.clone())
            .collect()
    }
}

impl Drop for TestAuthority {
    fn drop(&mut self) {
        if let Some((stopping, handle)) = self.listener.take() {
            stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            let _ = handle.join();
        }
    }
}

fn serve_connection(
    stream: TcpStream,
    database: Arc<Mutex<AuthorityDatabase>>,
    owner: u64,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
    fault: Arc<Mutex<Option<FaultHook>>>,
) {
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut writer = stream;
    let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
        return;
    };
    let Ok(protocol) = hello.negotiate(&hello.schema_ids) else {
        return;
    };
    let ack = Message::Response(Response {
        correlation_id: hello.correlation_id,
        schema_id: hello.schema_ids[0],
        payload: Vec::new(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    });
    if write_frame(&mut writer, &ack).is_err() {
        return;
    }
    loop {
        let Ok(Message::Request(request)) = read_frame(&mut reader) else {
            return;
        };
        let payload: Value = serde_json::from_slice(&request.payload).unwrap_or(Value::Null);
        seen.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((request.operation.clone(), payload.clone()));

        let injected = {
            let mut hook = fault.lock().unwrap_or_else(|e| e.into_inner());
            hook.as_mut().and_then(|f| f(&request.operation, &payload))
        };
        let (status, out_payload, error_code) = if let Some(code) = injected {
            (1, Vec::new(), Some(code.to_owned()))
        } else {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_millis() as u64;
            let scope = AuthenticatedScope {
                owner_id: owner,
                tenant_id: Some(1),
            };
            let result = admit_request(&request, protocol, scope, now)
                .map_err(|error| error.code())
                .and_then(|admitted| {
                    execute_admitted_request(
                        &mut database.lock().unwrap_or_else(|e| e.into_inner()),
                        admitted,
                        now,
                    )
                    .map_err(|error| error.code())
                });
            match result {
                Ok(bytes) => (0, bytes, None),
                Err(code) => (1, Vec::new(), Some(code.to_owned())),
            }
        };
        let response = Message::Response(Response {
            correlation_id: request.correlation_id,
            schema_id: request.schema_id,
            payload: out_payload,
            status,
            error_message: error_code.clone(),
            error_code,
            retryable: false,
        });
        if write_frame(&mut writer, &response).is_err() {
            return;
        }
    }
}

pub(crate) struct ScriptTransport {
    responses: Mutex<VecDeque<Result<StreamingHttpBody, TransportFailure>>>,
    calls: AtomicUsize,
}

impl ScriptTransport {
    pub(crate) fn new(responses: Vec<Result<StreamingHttpBody, TransportFailure>>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            calls: AtomicUsize::new(0),
        })
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl StreamingTransportPort for ScriptTransport {
    fn allows_response_retry(&self) -> bool {
        false
    }

    fn open_stream(
        &self,
        _request: &SealedRequest,
        _trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportFailure::Internal(
                    "script transport exhausted".into(),
                ))
            })
    }
}

pub(crate) fn sse_chat_body(
    chunks: &[&str],
    finish_reason: &str,
    usage: Value,
) -> StreamingHttpBody {
    let mut body = String::new();
    for chunk in chunks {
        let frame = json!({
            "choices": [{
                "index": 0,
                "delta": {"content": chunk},
                "finish_reason": Value::Null,
            }]
        });
        body.push_str("data: ");
        body.push_str(&frame.to_string());
        body.push_str("\n\n");
    }
    let terminal = json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason,
        }],
        "usage": usage,
    });
    body.push_str("data: ");
    body.push_str(&terminal.to_string());
    body.push_str("\n\ndata: [DONE]\n\n");
    StreamingHttpBody {
        status: 200,
        retry_after_secs: None,
        response_meta: Default::default(),
        reader: Box::new(Cursor::new(body.into_bytes())),
    }
}

pub(crate) fn sse_tool_call_body(tool_name: &str, usage: Value) -> StreamingHttpBody {
    let frame = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call-1",
                    "type": "function",
                    "function": {"name": tool_name, "arguments": "{}"},
                }]
            },
            "finish_reason": "tool_calls",
        }],
        "usage": usage,
    });
    let body = format!("data: {frame}\n\ndata: [DONE]\n\n");
    StreamingHttpBody {
        status: 200,
        retry_after_secs: None,
        response_meta: Default::default(),
        reader: Box::new(Cursor::new(body.into_bytes())),
    }
}

pub(crate) fn seed_wallet(client: &StorageV2Client, wallet_id: &str, balance_micro: i64) -> Value {
    let account = client
        .command(
            "tenant.user.create",
            json!({
                "user_id": wallet_id,
                "email": format!("{wallet_id}@example.test"),
                "password_hash": "fixture-hash",
                "display_name": "Wallet Fixture",
                "role": "user",
                "created_at": 100,
            })
            .as_object(),
            Some(&format!("create-user-{wallet_id}")),
            None,
        )
        .expect("create tenant user");
    assert_eq!(
        account["owner_user_id"].as_u64(),
        Some(client.owner_id()),
        "seeded wallet owner must match storage client owner_id: {account}"
    );
    if balance_micro > 0 {
        let ledger_id = format!("seed-topup-{wallet_id}");
        let applied = client
            .command(
                "billing.wallet.apply",
                json!({
                    "user_id": wallet_id,
                    "kind": "topup",
                    "amount_micro": balance_micro,
                    "ref_type": "deposit",
                    "ref_id": ledger_id,
                    "ledger_id": ledger_id,
                })
                .as_object(),
                Some(&ledger_id),
                None,
            )
            .expect("deposit wallet balance");
        assert_eq!(applied["applied"], true, "{applied}");
    }
    account
}

pub(crate) fn wallet_balance(client: &StorageV2Client, wallet_id: &str) -> i64 {
    let doc = client
        .query(
            "billing.wallet.get",
            json!({"user_id": wallet_id}).as_object(),
            None,
            None,
        )
        .expect("read wallet balance");
    doc["balance_micro"]
        .as_i64()
        .expect("balance_micro integer")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn seed_local_routing(
    client: &StorageV2Client,
    owner: u64,
    tenant: &str,
    model_id: &str,
    capabilities: &[&str],
    pricing: Value,
    context_window: u64,
    max_output_tokens: u64,
) {
    let caps: Vec<Value> = capabilities.iter().map(|c| json!(c)).collect();
    let routing = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "local", "name": "Local"}],
        "models": [{
            "creator_id": "local",
            "model_id": model_id,
            "display_name": model_id,
            "capabilities": caps,
            "context_window": context_window,
        }],
        "providers": [{"provider_id": "ollama", "name": "Ollama", "scope": "local"}],
        "provider_accesses": [{
            "provider_access_id": "local",
            "provider_id": "ollama",
            "enabled": true,
            "quota_policy": {},
        }],
        "connections": [{
            "connection_id": "local",
            "provider_access_id": "local",
            "base_url": "http://127.0.0.1:11434/v1",
            "protocol": "local_serve",
            "priority": 1,
            "enabled": true,
        }],
        "credentials": [{
            "credential_id": "local",
            "provider_access_id": "local",
            "kind": "local_identity",
            "enabled": true,
            "secret_reference": "",
            "authorization": {
                "connection_ids": ["local"],
                "models": [{"creator_id": "local", "model_id": model_id}],
            },
            "quota_policy": {},
        }],
        "offerings": [{
            "offering_id": "local",
            "provider_access_id": "local",
            "identity_state": "confirmed",
            "model": {"creator_id": "local", "model_id": model_id},
            "capabilities": caps,
            "context_window": context_window,
            "enabled": true,
            "stale": false,
            "priority": 1,
            "actual_pricing": pricing,
        }],
        "deployments": [{
            "deployment_id": "local",
            "offering_id": "local",
            "connection_id": "local",
            "wire_model_id": format!("{model_id}-wire"),
            "priority": 1,
            "max_output_tokens": max_output_tokens,
            "identity_confidence": "high",
            "probe_status": "passed",
        }],
        "revocation_history": [],
    });
    let receipt = client
        .command(
            "model_routing.commit",
            json!({
                "owner_user_id": owner,
                "tenant_id": tenant,
                "expected_revision": 0,
                "document": routing,
                "updated_at": 11.0,
            })
            .as_object(),
            Some(&format!("seed-routing-{owner}-{model_id}")),
            None,
        )
        .expect("commit local routing");
    assert_eq!(receipt["revision"], 1);
}
