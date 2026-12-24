//! Storage-backed resident execution: a real isolated TofuDB authority, a real
//! accepted Attempt seeded through `turn.create_pair` + worker claim, and the
//! production `NativeEnginePortsFactory` writing task events and the final Turn
//! projection through `StorageV2DurableStore`.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, dispatch_attempt_worker, read_all_task_events, read_turn_record,
    start_attempt, WorkerClaim,
};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_server::execution_host::{
    wait_for_terminal, CoreSessionLauncher, ExecutionHostPort, NativeEngineConfig,
    NativeEnginePortsFactory, NativeExecutionHost, SessionLauncher, StartRequest, TaskIdentity,
};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct IsolatedTofuDb {
    _lease: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn start(db_dir: &std::path::Path) -> Self {
        if !db_dir.exists() {
            drop(Engine::initialize(db_dir).unwrap());
        }
        let config =
            DaemonConfig::new(db_dir, OWNER_ID, Some(TENANT_ID), &mut AUTH_SECRET.to_vec())
                .unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(line.trim()).unwrap();
        Self {
            _lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            self.port,
            AUTH_SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        Arc::new(client)
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self._lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn create_turn_pair(
    client: &StorageV2Client,
    conv_id: &str,
    prompt: &str,
    config: Value,
    cmd_id: &str,
) -> (String, String) {
    let now = now_unix_ms();
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": OWNER_ID,
                "command_id": cmd_id,
                "input_projection": {"content": prompt},
                "config": config,
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": conv_id,
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some(cmd_id),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    (turn_id, attempt_id)
}

fn sse_response(chunks: &[&str]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(chunk);
        body.push_str("\n\n");
    }
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn spawn_provider(response: String) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_length];
        let _ = reader.read_exact(&mut body);
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://127.0.0.1:{}/v1", addr.port()), handle)
}

#[test]
fn start_writes_task_events_and_the_turn_projection_through_storage_v2() {
    let root = tempfile::tempdir().unwrap();
    let db = IsolatedTofuDb::start(&root.path().join("db"));
    let client = db.client();

    let conv_id = format!("conv-storage-{}", std::process::id());
    let (turn_id, attempt_id) = create_turn_pair(
        &client,
        &conv_id,
        "hello storage",
        json!({"model": "mock-model"}),
        &format!("pair-native-storage-{}", std::process::id()),
    );
    let task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(
        &client,
        OWNER_ID,
        &attempt_id,
        now_unix_ms(),
        &format!("dispatch-{attempt_id}"),
    )
    .unwrap();
    let worker_id = format!("native-storage-worker-{}", std::process::id());
    let job = claim_next_worker_job(
        &client,
        &worker_id,
        &["conversation-attempt"],
        now_unix_ms(),
        60_000,
        &format!("claim-{attempt_id}"),
    )
    .unwrap();
    let claim = WorkerClaim::from_job_document(&job, &worker_id).unwrap();
    start_attempt(
        &client,
        OWNER_ID,
        &attempt_id,
        &task_id,
        &claim,
        None,
        &format!("start-{attempt_id}"),
    )
    .unwrap();

    let turn = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    let base_revision = turn["projectionRevision"].as_u64().unwrap_or(0);

    let answer_chunk = json!({
        "id": "chatcmpl-native-storage",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "storage-backed answer"}, "finish_reason": null}]
    })
    .to_string();
    let finish_chunk = json!({
        "id": "chatcmpl-native-storage",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13}
    })
    .to_string();
    let (base_url, provider) =
        spawn_provider(sse_response(&[&answer_chunk, &finish_chunk, "[DONE]"]));

    let factory = Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: root.path().to_path_buf(),
        storage_client: Some(Arc::clone(&client)),
        default_provider_base_url: None,
        default_provider_api_key: None,
        default_protocol: None,
    }));
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = NativeExecutionHost::new(launcher);
    let start = StartRequest {
        identity: TaskIdentity {
            owner_user_id: OWNER_ID,
            task_id: task_id.clone(),
            conversation_id: conv_id.clone(),
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
        },
        model: "mock-model".into(),
        fallback_model: None,
        auto_turn_retry_max: 1,
        messages: vec![tofu_server::execution_host::Message::text(
            tofu_server::execution_host::Role::User,
            "hello storage",
        )],
        content: String::new(),
        base_revision,
        context: json!({
            "provider": {
                "baseUrl": base_url,
                "protocol": "openai",
                "apiKey": "storage-test-key",
                "maxTokens": 128
            },
            "workerClaim": claim.to_json(),
            "workspace": root.path()
        }),
    };
    host.start(start).unwrap();
    let report = wait_for_terminal(&host, OWNER_ID, &task_id, Duration::from_secs(20))
        .unwrap()
        .expect("storage-backed task did not settle");
    assert!(report.terminal_committed, "{report:?}");
    assert_eq!(report.terminal, "done", "{report:?}");
    assert_eq!(report.content, "storage-backed answer");
    assert!(report.published_events > 0);

    let events = read_all_task_events(&client, &task_id).unwrap();
    let types: Vec<&str> = events
        .iter()
        .filter_map(|row| row["event"]["type"].as_str())
        .collect();
    assert!(
        types.contains(&"delta") || types.contains(&"round_start"),
        "committed task events are missing engine events: {types:?}"
    );
    assert!(
        types.contains(&"round_usage"),
        "committed task events are missing round_usage: {types:?}"
    );
    assert_eq!(types.last().copied(), Some("done"), "{types:?}");

    let settled = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    assert_eq!(settled["projection"]["content"], "storage-backed answer");
    assert_eq!(settled["projection"]["usage"]["inputTokens"], 10);
    assert_eq!(settled["projection"]["usage"]["outputTokens"], 3);

    let _ = provider.join();
}

fn seed_direct_wallet(client: &StorageV2Client, wallet: &str) -> u64 {
    let account = client
        .command(
            "tenant.user.create",
            json!({
                "user_id":wallet,"email":format!("{wallet}@example.test"),
                "password_hash":"fixture","display_name":"Direct Wallet","role":"user","created_at":100,
            })
            .as_object(),
            Some("create-wallet-owner"),
            None,
        )
        .unwrap();
    account["owner_user_id"].as_u64().unwrap()
}

#[test]
fn direct_billing_recovers_a_frozen_invoice_after_tofudb_restart() {
    use tofu_business_domains::billing::native_ops::request_invoice_encode_op;
    use tofu_server::execution_host::direct_billing::{
        DirectRequestBilling, DirectRequestRecovery,
    };

    let directory = tempfile::tempdir().unwrap();
    let db_dir = directory.path().join("billing-authority");
    let authority = IsolatedTofuDb::start(&db_dir);
    let client = authority.client();
    let wallet = "direct-wallet";
    let owner = seed_direct_wallet(&client, wallet);
    let write_ledger = |request: &str, kind: &str, amount, note: &str| {
        let id = format!("{request}:{kind}");
        let result = client
            .command(
                "billing.wallet.apply",
                json!({
                    "user_id":wallet,"amount_micro":amount,"kind":kind,"ref_type":"reserve",
                    "ref_id":request,"ledger_id":id,"note":note,"allow_negative":false,
                })
                .as_object(),
                Some(&id),
                None,
            )
            .unwrap();
        assert_eq!(result["applied"], true, "{result}");
    };
    write_ledger("fixture", "topup", 1_000, "");
    for id in ["request-after-loss", "request-live", "request-unknown"] {
        write_ledger(id, "reserve", -100, "");
        write_ledger(id, "request_admission", 0, "");
    }
    let invoice = |request: &str, cost: i64| {
        json!({
            "version":1,"request_id":request,"owner_user_id":owner,"wallet_user_id":wallet,
            "reserved_micro":100,"prepared_attempt_count":1,"cost_micro":cost,
            "quotes":[{
                "model":"fixture-model","provider_id":"fixture-provider",
                "usage":{"prompt_tokens":12,"completion_tokens":4},
                "cost_micro":cost,"snapshot":{"source":"provider"},
            }],
        })
    };
    let frozen =
        request_invoice_encode_op(&json!({"value":invoice("request-after-loss",34)})).unwrap();
    write_ledger(
        "request-after-loss",
        "request_invoice",
        0,
        frozen.as_str().unwrap(),
    );
    drop(client);
    drop(authority);

    let _authority = IsolatedTofuDb::start(&db_dir);
    let client = _authority.client();
    let recovery = DirectRequestBilling::new(&client, owner, wallet, "request-after-loss", 100);
    assert!(
        DirectRequestBilling::new(&client, owner + 1, wallet, "request-after-loss", 100)
            .recover()
            .is_err()
    );
    assert!(
        DirectRequestBilling::new(&client, owner, wallet, "request-after-loss", 99)
            .recover()
            .is_err()
    );
    assert_eq!(
        recovery.recover().unwrap(),
        DirectRequestRecovery::Settled { cost_micro: 34 }
    );
    assert_eq!(
        recovery.recover().unwrap(),
        DirectRequestRecovery::Settled { cost_micro: 34 }
    );

    let live = DirectRequestBilling::new(&client, owner, wallet, "request-live", 100);
    assert_eq!(
        live.persist_and_settle(&invoice("request-live", 29))
            .unwrap(),
        DirectRequestRecovery::Settled { cost_micro: 29 }
    );
    assert!(live
        .persist_and_settle(&invoice("request-live", 30))
        .is_err());

    let unknown = DirectRequestBilling::new(&client, owner, wallet, "request-unknown", 100);
    let mut estimated = invoice("request-unknown", 34);
    estimated["quotes"][0]["snapshot"]["source"] = json!("default_estimate");
    assert!(unknown.persist_and_settle(&estimated).is_err());
    let mut incomplete = invoice("request-unknown", 0);
    incomplete["quotes"][0]["usage"] = json!({"prompt_tokens":12});
    assert!(unknown.persist_and_settle(&incomplete).is_err());
    assert_eq!(
        unknown.recover().unwrap(),
        DirectRequestRecovery::PendingUsage
    );
    assert_eq!(
        DirectRequestBilling::new(&client, owner, wallet, "unadmitted", 100)
            .recover()
            .unwrap(),
        DirectRequestRecovery::NoAdmission
    );
    let balance = client
        .query(
            "billing.wallet.get",
            json!({"user_id":wallet}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(balance["balance_micro"], 837);
}

#[test]
fn direct_billing_admits_one_physical_request_and_binds_its_route() {
    use tofu_server::execution_host::direct_billing::{
        DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
    };

    let directory = tempfile::tempdir().unwrap();
    let db_dir = directory.path().join("direct-admission-db");
    let authority = IsolatedTofuDb::start(&db_dir);
    let client = authority.client();
    let wallet = "admission-wallet";
    let owner = seed_direct_wallet(&client, wallet);
    let request_id = "racing-direct-request";
    let billing = DirectRequestBilling::new(&client, owner, wallet, request_id, 100);
    assert_eq!(
        billing.admit("charged-model", "provider-account").unwrap(),
        DirectRequestAdmission::InsufficientFunds
    );
    assert_eq!(
        billing.recover().unwrap(),
        DirectRequestRecovery::NoAdmission
    );

    client
        .command(
            "billing.wallet.apply",
            json!({
                "user_id":wallet,"kind":"topup","amount_micro":1000,"ref_type":"deposit",
                "ref_id":"admission-fixture-funds","ledger_id":"admission-fixture-topup",
            })
            .as_object(),
            Some("admission-fixture-topup"),
            None,
        )
        .unwrap();
    assert!(
        DirectRequestBilling::new(&client, owner + 1, wallet, request_id, 100)
            .admit("charged-model", "provider-account")
            .is_err()
    );

    let barrier = std::sync::Barrier::new(2);
    let results = thread::scope(|scope| {
        let admit = || {
            barrier.wait();
            billing.admit("charged-model", "provider-account").unwrap()
        };
        let first = scope.spawn(admit);
        let second = scope.spawn(admit);
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert!(
        results.contains(&DirectRequestAdmission::Granted),
        "{results:?}"
    );
    assert!(
        results.contains(&DirectRequestAdmission::AlreadyAdmitted),
        "{results:?}"
    );
    let wallet_balance = |client: &StorageV2Client| {
        client
            .query(
                "billing.wallet.get",
                json!({"user_id":wallet}).as_object(),
                None,
                None,
            )
            .unwrap()["balance_micro"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(wallet_balance(&client), 900);
    assert!(client
        .command(
            "billing.wallet.apply",
            json!({
                "user_id":wallet,"kind":"reserve_release","amount_micro":100,"ref_type":"reserve",
                "ref_id":request_id,"ledger_id":"reclaim-admitted-test",
            })
            .as_object(),
            Some("reclaim-admitted-test"),
            None
        )
        .is_err());
    let other_kind = client.command(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"native_admission","amount_micro":0,"ref_type":"reserve",
            "ref_id":request_id,"ledger_id":"native-admission-on-direct-hold",
        })
        .as_object(),
        Some("native-admission-on-direct-hold"),
        None,
    );
    assert!(other_kind.is_err(), "{other_kind:?}");
    drop(client);
    drop(authority);

    let _authority = IsolatedTofuDb::start(&db_dir);
    let client = _authority.client();
    let billing = DirectRequestBilling::new(&client, owner, wallet, request_id, 100);
    assert_eq!(
        billing.admit("charged-model", "provider-account").unwrap(),
        DirectRequestAdmission::AlreadyAdmitted
    );
    assert_eq!(
        billing.recover().unwrap(),
        DirectRequestRecovery::PendingUsage
    );
    let mut invoice = json!({
        "version":1,"request_id":request_id,"owner_user_id":owner,"wallet_user_id":wallet,
        "reserved_micro":100,"prepared_attempt_count":1,"cost_micro":40,
        "quotes":[{
            "model":"charged-model","provider_id":"different-provider",
            "usage":{"prompt_tokens":12,"completion_tokens":4},
            "cost_micro":40,"snapshot":{"source":"provider"},
        }],
    });
    assert!(billing.persist_and_settle(&invoice).is_err());
    invoice["quotes"][0]["provider_id"] = json!("provider-account");
    invoice["prepared_attempt_count"] = json!(2);
    assert!(billing.persist_and_settle(&invoice).is_err());
    assert_eq!(wallet_balance(&client), 900);

    invoice["prepared_attempt_count"] = json!(1);
    assert_eq!(
        billing.persist_and_settle(&invoice).unwrap(),
        DirectRequestRecovery::Settled { cost_micro: 40 }
    );
    assert_eq!(wallet_balance(&client), 960);
}
