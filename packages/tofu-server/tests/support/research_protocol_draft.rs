//! Real storage, scoped proposal sources and exact paid protocol draft recovery.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaidEndpoint {
    ResearchProtocolDraft,
    DirectChat,
    Optimizer,
    OptimizerSchedule,
    AgentTools { anthropic: bool },
    AgentText,
}

#[test]
fn sqlite_paid_research_protocol_draft_is_grounded_and_replayed_once() {
    verify(true, PaidEndpoint::ResearchProtocolDraft);
}

#[test]
fn tofudb_paid_research_protocol_draft_is_grounded_and_replayed_once() {
    verify(false, PaidEndpoint::ResearchProtocolDraft);
}

#[test]
fn sqlite_paid_direct_chat_charges_exact_verified_usage() {
    verify(true, PaidEndpoint::DirectChat);
}

#[test]
fn tofudb_paid_direct_chat_charges_exact_verified_usage() {
    verify(false, PaidEndpoint::DirectChat);
}

#[test]
fn sqlite_paid_headless_settles_each_client_tool_round() {
    verify(true, PaidEndpoint::AgentTools { anthropic: false });
}

#[test]
fn tofudb_paid_headless_settles_each_client_tool_round() {
    verify(false, PaidEndpoint::AgentTools { anthropic: false });
}

#[test]
fn sqlite_paid_headless_settles_anthropic_tool_rounds() {
    verify(true, PaidEndpoint::AgentTools { anthropic: true });
}

#[test]
fn tofudb_paid_headless_settles_anthropic_tool_rounds() {
    verify(false, PaidEndpoint::AgentTools { anthropic: true });
}

#[test]
fn sqlite_paid_native_async_text_agent() {
    verify(true, PaidEndpoint::AgentText);
}

#[test]
fn tofudb_paid_native_async_text_agent() {
    verify(false, PaidEndpoint::AgentText);
}

#[test]
fn sqlite_paid_optimizer_seals_proposals_and_charges_once() {
    verify(true, PaidEndpoint::Optimizer);
}

#[test]
fn tofudb_paid_optimizer_seals_proposals_and_charges_once() {
    verify(false, PaidEndpoint::Optimizer);
}

#[test]
fn sqlite_optimizer_schedule_adopts_and_settles_one_owned_slot() {
    verify(true, PaidEndpoint::OptimizerSchedule);
}

#[test]
fn tofudb_optimizer_schedule_adopts_and_settles_one_owned_slot() {
    verify(false, PaidEndpoint::OptimizerSchedule);
}

fn verify(sqlite: bool, endpoint: PaidEndpoint) {
    let direct_chat = endpoint != PaidEndpoint::ResearchProtocolDraft;
    let optimizer = matches!(
        endpoint,
        PaidEndpoint::Optimizer | PaidEndpoint::OptimizerSchedule
    );
    let anthropic = matches!(
        endpoint,
        PaidEndpoint::AgentText | PaidEndpoint::AgentTools { anthropic: true }
    );
    let directory = scratch(match (sqlite, endpoint) {
        (true, PaidEndpoint::ResearchProtocolDraft) => "sqlite-paid-protocol-draft",
        (false, PaidEndpoint::ResearchProtocolDraft) => "tofudb-paid-protocol-draft",
        (true, PaidEndpoint::Optimizer) => "sqlite-paid-optimizer",
        (false, PaidEndpoint::Optimizer) => "tofudb-paid-optimizer",
        (true, PaidEndpoint::OptimizerSchedule) => "sqlite-optimizer-schedule",
        (false, PaidEndpoint::OptimizerSchedule) => "tofudb-optimizer-schedule",
        (true, PaidEndpoint::DirectChat) => "sqlite-paid-direct-chat",
        (false, PaidEndpoint::DirectChat) => "tofudb-paid-direct-chat",
        (true, PaidEndpoint::AgentTools { anthropic: false }) => "sqlite-paid-headless-tools",
        (false, PaidEndpoint::AgentTools { anthropic: false }) => "tofudb-paid-headless-tools",
        (true, PaidEndpoint::AgentTools { anthropic: true }) => "sqlite-paid-anthropic-tools",
        (false, PaidEndpoint::AgentTools { anthropic: true }) => "tofudb-paid-anthropic-tools",
        (true, PaidEndpoint::AgentText) => "sqlite-paid-anthropic-text",
        (false, PaidEndpoint::AgentText) => "tofudb-paid-anthropic-text",
    });
    let owner = 2;
    let wallet = "research-protocol-wallet";
    let token = "tofu_live_paid_research_protocol_fixture";
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&directory));
    let native = (!sqlite).then(|| {
        authority_with_owner(
            Some(Arc::new(Mutex::new(
                AuthorityDatabase::initialize(&directory.join("authority")).unwrap(),
            ))),
            owner,
        )
    });
    let authority = sidecar
        .as_ref()
        .map(|sql| &sql.authority)
        .or(native.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":authority.port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1})
    };
    let config = if sqlite {
        let path = directory.join("protocol-storage.json");
        std::fs::write(&path, connection.to_string()).unwrap();
        tofu_storage_client::read_connection_file(&path).unwrap()
    } else {
        ClientConfig::new(
            "127.0.0.1",
            authority.port,
            TOKEN.as_bytes(),
            owner,
            Some(1),
        )
    };
    let client = Arc::new(StorageV2Client::new(config).unwrap());
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let seed = |operation: &str, payload: Value, command: &str| {
        if let Some(sidecar) = &sidecar {
            sidecar.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let account = seed(
        "tenant.user.create",
        json!({
            "user_id":wallet,"email":"protocol-wallet@example.test","password_hash":"fixture",
            "display_name":"Protocol Test","role":if optimizer { "admin" } else { "user" },"created_at":100,
        }),
        "protocol-account",
    );
    assert_eq!(account["owner_user_id"], owner);
    seed(
        "credential.create",
        json!({
            "owner_user_id":owner,"tenant_id":"","credential_id":"protocol-test-key","account_user_id":wallet,
            "name":"Protocol fixture","prefix":"tofu_live_","secret_hash":format!("{:x}",Sha256::digest(token)),
            "scopes": match endpoint {
                PaidEndpoint::AgentText | PaidEndpoint::AgentTools { .. } => json!(["agents:run", "tasks"]),
                PaidEndpoint::DirectChat => json!(["chat"]),
                PaidEndpoint::Optimizer | PaidEndpoint::OptimizerSchedule => json!(["admin"]),
                PaidEndpoint::ResearchProtocolDraft => json!(["research"]),
            },
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        }),
        "protocol-credential",
    );
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!(
        "http://localhost:{}/v1",
        provider.local_addr().unwrap().port()
    );
    let routing = json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"local","name":"Local"}],
        "models":[{"creator_id":"local","model_id":"protocol","display_name":"Protocol","capabilities":if optimizer { json!(["text","cheap"]) } else { json!(["text"]) },"context_window":16384}],
        "providers":[{"provider_id":"ollama","name":"Ollama","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"local","provider_id":"ollama","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"local","provider_access_id":"local","base_url":base_url,
            "protocol":if anthropic { "anthropic" } else if direct_chat { "openai" } else { "local_serve" },"priority":1,"enabled":true}],
        "credentials":[{"credential_id":"local","provider_access_id":"local","kind":"local_identity","enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],"models":[{"creator_id":"local","model_id":"protocol"}]},"quota_policy":{}}],
        "offerings":[{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed","model":{"creator_id":"local","model_id":"protocol"},"capabilities":if optimizer { json!(["text","cheap"]) } else { json!(["text"]) },"context_window":16384,"enabled":true,"stale":false,"priority":1,
            "actual_pricing":{"currency":"USD","unit":"per_million_tokens","input":1,
                "output":if anthropic {1} else {0},"cache_read":if anthropic {0.25} else {0.0},
                "cache_write":if anthropic {0.5} else {0.0}}}],
        "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local","wire_model_id":"protocol-wire","priority":1,"max_output_tokens":if endpoint == PaidEndpoint::ResearchProtocolDraft { 8192 } else { 2048 },"identity_confidence":"high","probe_status":"passed"}],
        "revocation_history":[]
    });
    seed(
        "model_routing.commit",
        json!({"owner_user_id":owner,"tenant_id":"","expected_revision":0,
        "document":routing.clone(),"updated_at":11.0}),
        "protocol-provider",
    );
    if let PaidEndpoint::AgentTools { anthropic } = endpoint {
        verify_paid_headless_tools(
            directory,
            connection,
            provider,
            owner,
            wallet,
            token,
            &seed,
            Arc::clone(&client),
            routing,
            anthropic,
        );
        return;
    }
    if endpoint == PaidEndpoint::AgentText {
        verify_paid_headless_text(
            directory,
            connection,
            provider,
            owner,
            wallet,
            token,
            &seed,
            &client,
            authority.pause.as_ref(),
        );
        return;
    }
    if endpoint == PaidEndpoint::OptimizerSchedule {
        verify_optimizer_schedule(directory, owner, &seed, Arc::clone(&client), routing);
        return;
    }
    if optimizer {
        verify_paid_optimizer(
            directory, connection, provider, owner, wallet, token, &seed, &client,
        );
        return;
    }
    if direct_chat {
        verify_paid_direct_chat(
            directory, connection, provider, owner, wallet, token, &seed, &client,
        );
        return;
    }
    let record = |task, status, survey| {
        json!({
            "schema_version":1,"task_id":task,"status":status,"direction":"Exact direction","lang":"en",
            "result":{"survey_md":survey,"open_gaps":{"open_gaps":[{"id":"gap-1","statement":"Owner linked gap"}]},
                "accepted":[{"id":"same","title":"Owner selected idea","linked_gap_id":"gap-1"}]},
        })
    };
    let (history, published) = complete_direction_source(owner, "history", 10);
    for (record_owner, task, status, survey) in [
        (
            owner,
            "history",
            "done",
            "Historical source with claimed evidence",
        ),
        (owner, "latest", "done", "Do not mix newer literature"),
        (
            owner,
            "incomplete",
            "running",
            "Do not use incomplete evidence",
        ),
        (7, "foreign", "done", "Do not expose foreign evidence"),
    ] {
        seed(
            "record.put",
            json!({"namespace":"research.runs.v1","key":format!("{record_owner}:{task}"),
            "value":if task == "history" {history.clone()} else {record(task,status,survey)},"expected_version":0}),
            task,
        );
    }
    seed(
        "research.artifact.upsert",
        json!({"user_id":owner,"publication_pair":published}),
        "protocol-direction-publication",
    );
    let index_run = |run: &Value, task: &str| {
        let creation = run["created_at"].as_u64().unwrap();
        let key = format!("{owner}:{:013}:{task}", 9_999_999_999_999_u64 - creation);
        seed(
            "record.put",
            json!({"namespace":"research.run_index.v1","key":key,
            "expected_version":0,"value":{"task_id":task,"direction":"Exact direction","lang":"en","status":"done","created_at":creation}}),
            &format!("protocol-index-{task}"),
        );
    };
    index_run(&history, "history");
    let configure = |root: &Path, command: &mut Command| {
        command.env("TOFU_PROCESS_ROLE", "api");
        let config = root.join("data/config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("server_config.json"),
            r#"{"model_defaults":{"default_model":"local/protocol"}}"#,
        )
        .unwrap();
        std::fs::write(config.join("pricing.json"), r#"{"default_margin":0.2}"#).unwrap();
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", owner.to_string())
            .env("TOFU_RELAY_BILLING", "true");
    };
    let mut server = start_server_at_connection(directory.clone(), connection.clone(), configure);
    let draft = |address, task: &str, direction, idempotency| {
        let path = "/api/v4/research/workspace/draft-protocol";
        let mut body =
            json!({"source_task_id":task,"direction":direction,"idea_id":"same","lang":"en"});
        if task.is_empty() {
            body.as_object_mut().unwrap().remove("source_task_id");
        }
        if idempotency != "success" {
            body["model"] = json!("local/protocol");
        }
        let body = body.to_string();
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "POST {path} HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {token}\r\nIdempotency-Key: {idempotency}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut res = String::new();
        socket.read_to_string(&mut res).unwrap();
        res
    };
    provider.set_nonblocking(true).unwrap();
    json_response(
        &draft(
            server.address,
            "incomplete",
            "Exact direction",
            "incomplete",
        ),
        400,
    );
    json_response(
        &draft(server.address, "history", "Other direction", "mismatch"),
        400,
    );
    json_response(
        &draft(server.address, "foreign", "Exact direction", "foreign"),
        404,
    );
    let denied = json_response(
        &draft(server.address, "history", "Exact direction", "success"),
        402,
    );
    assert_eq!(denied["code"], "insufficient_funds");
    if sqlite {
        let receipt = authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(operation, packet)| {
                operation == "record.put" && packet["namespace"] == "research.protocol_draft.v1"
            })
            .unwrap()
            .1
            .clone();
        let key = receipt["key"].as_str().unwrap();
        let request = key.split_once(':').unwrap().1;
        let foreign = json!({"namespace":receipt["namespace"],"key":format!("7:{request}")});
        let error = client
            .query("record.get", foreign.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");

        let mut mismatched = receipt["value"].clone();
        mismatched["scope"]["prompt_digest"] = json!("0".repeat(64));
        mismatched["response"] = json!({"quote":null,"text":null});
        let forged_input = json!({"namespace":receipt["namespace"],"key":key,
            "expected_version":1,"value":mismatched});
        let error = client
            .command(
                "record.put",
                forged_input.as_object(),
                Some("forged-protocol-input"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");

        let forged_hold = json!({"user_id":wallet,"kind":"reserve","ref_type":"reserve",
            "ref_id":request,"amount_micro":-1,"allow_negative":false,"ledger_id":"forged-draft-hold"});
        let error = client
            .command(
                "billing.wallet.apply",
                forged_hold.as_object(),
                Some("forged-protocol-hold"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
        let wrong_record_scope = json!({
            "namespace":"conversation.manual_compaction.response.v1","key":request,
        });
        let error = client
            .query("record.get", wrong_record_scope.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    let mut drift = published[0].clone();
    drift["user_id"] = json!(owner);
    drift["report"] = json!("Survey overwritten independently");
    seed("research.artifact.upsert", drift, "racing-direction-survey");
    let mixed = json_response(
        &draft(server.address, "", "Exact direction", "mixed-pair"),
        409,
    );
    assert_eq!(mixed["code"], "research_draft_provenance_unconfirmed");
    let mut original_survey = published[0].clone();
    original_survey["user_id"] = json!(owner);
    seed(
        "research.artifact.upsert",
        original_survey,
        "restore-direction-survey",
    );
    seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":50000,"ref_type":"deposit",
            "ref_id":"protocol-funds","ledger_id":"protocol-funds",
        }),
        "protocol-funds",
    );

    let (seen, requests) = mpsc::channel();
    let provider_thread = thread::spawn(move || {
        provider.set_nonblocking(false).unwrap();
        for usage in [
            json!({"prompt_tokens":800,"completion_tokens":49,"total_tokens":849}),
            json!({"prompt_tokens":800}),
        ] {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(
                line.starts_with("POST /v1/chat/completions "),
                "actual provider request line: {line:?}"
            );
            let mut length = 0;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            seen.send(serde_json::from_slice::<Value>(&request).unwrap())
                .unwrap();
            let proposal = json!({"hypothesis":"A grounded test improves accuracy","primary_metric":"accuracy",
                "baseline":"Owned benchmark","source_task_id":"forged"});
            let chunk = json!({"choices":[{"index":0,"delta":{"content":proposal.to_string()},
                "finish_reason":"stop"}],"usage":usage});
            let data = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).unwrap();
        }
        provider
    });
    let workspace = || {
        json_response(
            &request_with_token(
                server.address,
                "GET",
                "/api/v4/research/workspace?direction=Exact%20direction",
                Some(token),
            ),
            200,
        )
    };
    let proposal = json_response(
        &draft(server.address, "", "Exact direction", "success"),
        200,
    );
    assert_eq!(proposal["data"]["draft"]["source_task_id"], "history");
    let conflict = json_response(
        &draft(server.address, "latest", "Exact direction", "success"),
        409,
    );
    assert_eq!(conflict["code"], "research_draft_input_changed");
    assert_eq!(
        proposal["data"]["draft"]["protocol"]["primary_metric"],
        "accuracy"
    );
    assert_eq!(workspace()["data"]["workspace"]["revision"], 0);
    let wire = requests.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(wire["model"], "protocol-wire");
    assert_eq!(
        wire["max_tokens"],
        tofu_contracts::research_protocol_draft::MAX_OUTPUT_TOKENS
    );
    assert_eq!(wire["stream_options"]["include_usage"], true);
    let grounding: Value =
        serde_json::from_str(wire["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        grounding["survey_excerpt"],
        "Historical source with claimed evidence"
    );
    assert_eq!(grounding["linked_gap"]["statement"], "Owner linked gap");

    let pending = json_response(
        &draft(
            server.address,
            "history",
            "Exact direction",
            "unknown-usage",
        ),
        503,
    );
    assert_eq!(pending["code"], "billing_pending_usage");
    requests.recv_timeout(Duration::from_secs(5)).unwrap();
    let provider = provider_thread.join().unwrap();
    provider.set_nonblocking(true).unwrap();
    let wallet_balance = || {
        client
            .query(
                "billing.wallet.get",
                json!({"user_id":wallet}).as_object(),
                None,
                None,
            )
            .unwrap()["balance_micro"]
            .clone()
    };
    assert_eq!(wallet_balance(), 50000 - 960 - 19661);
    drop(server);
    let mut revoked = routing;
    revoked["revision"] = json!(2);
    revoked["offerings"][0]["enabled"] = json!(false);
    seed(
        "model_routing.commit",
        json!({"owner_user_id":owner,"tenant_id":"",
        "expected_revision":1,"document":revoked,"updated_at":12.0}),
        "remove-protocol-provider",
    );
    server = start_server_at_connection(directory, connection, configure);
    let replay = json_response(
        &draft(server.address, "history", "Exact direction", "success"),
        200,
    );
    assert_eq!(replay["data"], proposal["data"]);
    let from_direction = json_response(
        &draft(server.address, "", "Exact direction", "success"),
        200,
    );
    assert_eq!(from_direction["data"], proposal["data"]);
    let (duplicate, _) = complete_direction_source(owner, "duplicate", 20);
    seed(
        "record.put",
        json!({"namespace":"research.runs.v1","key":format!("{owner}:duplicate"),
        "expected_version":0,"value":duplicate}),
        "duplicate-protocol-source",
    );
    index_run(&duplicate, "duplicate");
    let ambiguous = json_response(
        &draft(server.address, "", "Exact direction", "ambiguous"),
        409,
    );
    assert_eq!(ambiguous["code"], "research_draft_provenance_unconfirmed");
    let unresolved = json_response(
        &draft(
            server.address,
            "history",
            "Exact direction",
            "unknown-usage",
        ),
        503,
    );
    assert_eq!(unresolved["code"], "billing_pending_usage");
    assert_eq!(wallet_balance(), 50000 - 960 - 19661);
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    let seen = authority.seen.lock().unwrap();
    let settlements: std::collections::HashSet<_> = seen
        .iter()
        .filter(|(operation, _)| operation == "billing.wallet.settle")
        .map(|(_, payload)| payload["ref_id"].as_str().unwrap())
        .collect();
    assert_eq!(settlements.len(), 1);
}

fn verify_optimizer_schedule(
    directory: PathBuf,
    owner: u64,
    seed: &impl Fn(&str, Value, &str) -> Value,
    client: Arc<StorageV2Client>,
    mut routing: Value,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_front_host::routes::{
        execution::{OptimizerRunRequest, TaskExecutionFailure, TaskExecutionPort},
        optimizer::run_scheduled_optimizer,
        NativeRoutes,
    };

    #[derive(Default)]
    struct ScheduledExecution(AtomicUsize);
    impl TaskExecutionPort for ScheduledExecution {
        fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
            unreachable!("a schedule uses the Optimizer port")
        }

        fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
            unreachable!("a schedule uses the Optimizer port")
        }

        fn run_daily_optimizer(
            &self,
            request: OptimizerRunRequest,
        ) -> Result<Value, TaskExecutionFailure> {
            assert!(request.scope.account.is_empty());
            assert!(request.billing.is_none());
            assert_eq!(request.model.unwrap().offering, "local");
            assert_eq!(request.evidence.as_ref().unwrap()["window_hours"], 24);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({
                "text":json!({"proposals":[]}).to_string(),
                "started_at":"2026-12-07T03:30:00Z",
                "finished_at":"2026-12-07T03:30:01Z",
                "evidence":request.evidence,
            }))
        }
    }

    const TASK: &str = "previous-daily-optimizer";
    seed(
        "scheduler.task.create",
        json!({
            "task_id":TASK, "user_id":owner, "name":"Daily Optimizer", "task_type":"optimizer",
            "command":"lib.optimizer.run_once()", "schedule":"30 3 * * *", "enabled":true,
            "created_at":"2026-12-01T03:30:00", "updated_at":"2026-12-01T03:30:00"
        }),
        "legacy-daily-optimizer",
    );
    seed(
        "scheduler.task.record_result",
        json!({
            "task_id":TASK, "user_id":owner, "now":"2026-12-01T03:30:00",
            "result":"prior run", "success":true
        }),
        "legacy-daily-optimizer-result",
    );

    let execution = Arc::new(ScheduledExecution::default());
    let routes = || {
        NativeRoutes::with_storage_client(Arc::clone(&client))
            .with_data_dir(directory.join("data"))
            .with_task_execution(execution.clone())
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let history_of = |id: &str| {
        client
            .query(
                "scheduler.task.get",
                json!({
                    "task_id":id, "user_id":owner, "history_limit":10
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let first = routes();
    runtime
        .block_on(run_scheduled_optimizer(&first, owner, "2026-12-06"))
        .unwrap();
    let originally_paid = history_of(TASK);
    assert_eq!(originally_paid["task"]["system_key"], "daily-optimizer");
    assert_eq!(originally_paid["task"]["run_count"], 2);
    assert_eq!(
        originally_paid["task"]["last_result"],
        "optimizer_free_model_unavailable"
    );
    assert_eq!(originally_paid["task"]["last_status"], "failed");
    assert_eq!(execution.0.load(Ordering::SeqCst), 0);
    drop(first);

    routing["revision"] = json!(2);
    routing["offerings"][0]["actual_pricing"]["input"] = json!(0);
    seed(
        "model_routing.commit",
        json!({
            "owner_user_id":owner, "tenant_id":"", "expected_revision":1,
            "document":routing,"updated_at":12.0
        }),
        "free-daily-optimizer-model",
    );
    runtime
        .block_on(run_scheduled_optimizer(&routes(), owner, "2026-12-06"))
        .unwrap();
    assert_eq!(history_of(TASK), originally_paid);
    for _ in 0..2 {
        runtime
            .block_on(run_scheduled_optimizer(&routes(), owner, "2026-12-07"))
            .unwrap();
    }
    assert_eq!(execution.0.load(Ordering::SeqCst), 1);
    let settled = history_of(TASK);
    assert_eq!(settled["task"]["run_count"], 3);
    assert_eq!(settled["task"]["last_status"], "ok");
    assert_eq!(settled["task"]["last_run"], "2026-12-07T03:30:00");
    assert_eq!(settled["history"].as_array().unwrap().len(), 3);
    assert!(history_of(&format!("daily-optimizer-{owner}")).is_null());
    let history_bytes = serde_json::to_vec(&settled["history"][0]).unwrap().len();
    eprintln!("Daily Optimizer scheduler result: {history_bytes} JSON bytes");

    seed(
        "scheduler.task.update",
        json!({
            "task_id":TASK, "user_id":owner, "enabled":false,
            "updated_at":"2026-12-07T09:00:00"
        }),
        "pause-daily-optimizer",
    );
    let paused = history_of(TASK);
    assert_eq!(paused["task"]["enabled"], 0);
    runtime
        .block_on(run_scheduled_optimizer(&routes(), owner, "2026-12-08"))
        .unwrap();
    assert_eq!(history_of(TASK), paused);
    assert_eq!(execution.0.load(Ordering::SeqCst), 1);
}

fn verify_paid_optimizer(
    directory: PathBuf,
    connection: Value,
    provider: TcpListener,
    owner: u64,
    wallet: &str,
    token: &str,
    seed: &impl Fn(&str, Value, &str) -> Value,
    client: &StorageV2Client,
) {
    let start = || {
        start_server_at_connection(directory.clone(), connection.clone(), |root, command| {
            let config = root.join("data/config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(config.join("server_config.json"), "{}").unwrap();
            std::fs::write(config.join("pricing.json"), r#"{"default_margin":0.2}"#).unwrap();
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFUDB_OWNER_ID", owner.to_string())
                .env("TOFU_OPTIMIZER_ENABLED", "true")
                .env("TOFU_RELAY_BILLING", "true");
        })
    };
    let send = |address: SocketAddr, key: &str, window_hours, dry_run| {
        let body = json!({"window_hours":window_hours, "dry_run":dry_run}).to_string();
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "POST /api/v4/optimizer/run-now HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {token}\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    };
    let initial = 50_000;
    seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":initial,"ref_type":"deposit",
            "ref_id":"paid-optimizer-funds","ledger_id":"paid-optimizer-funds",
        }),
        "paid-optimizer-funds",
    );
    let balance = || {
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
    let list = |address| {
        json_response(
            &request_with_token(address, "GET", "/api/v4/optimizer/proposals", Some(token)),
            200,
        )["data"]["proposals"]
            .clone()
    };

    let mut server = start();
    provider.set_nonblocking(true).unwrap();
    let (arrived, requests) = mpsc::channel();
    let (complete, release) = mpsc::channel();
    let (done, stop_provider) = mpsc::channel();
    let upstream = thread::spawn(move || loop {
        let (socket, _) = match provider.accept() {
            Ok(next) => next,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if !matches!(stop_provider.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("Optimizer fixture accept failed: {error}"),
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "), "{line}");
        let mut length = None;
        loop {
            line.clear();
            assert!(socket.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        socket.read_exact(&mut bytes).unwrap();
        let request = serde_json::from_slice::<Value>(&bytes).unwrap();
        assert_eq!(request["model"], "protocol-wire");
        assert_eq!(request["max_tokens"], 2048);
        assert!(request["tools"].is_null());
        arrived.send(()).unwrap();
        let include_usage = release.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        let proposal = json!({"proposals":[{
            "title":"Inspect scheduler report", "rationale":"Review the saved scheduler counters.",
            "action_type":"other", "action_args":{"report":"scheduler"}, "severity":"low",
            "confidence":0.9, "evidence_ids":["scheduler"], "ttl_days":7,
        }]});
        let chunk = json!({"choices":[{"index":0,"delta":{"content":proposal.to_string()},
                "finish_reason":"stop"}]});
        let usage = if include_usage {
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":800,\"completion_tokens\":49,\"total_tokens\":849}}\n\n"
        } else {
            ""
        };
        let data = format!("data: {chunk}\n\n{usage}data: [DONE]\n\n");
        write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).unwrap();
    });
    let address = server.address;
    let first = thread::scope(|threads| {
        let in_flight = threads.spawn(|| send(address, "optimize", 12, false));
        if requests.recv_timeout(Duration::from_secs(5)).is_err() {
            panic!(
                "No optimizer provider call: {}\nServer diagnostics: {}",
                in_flight.join().unwrap(),
                server.stderr.lock().unwrap()
            );
        }
        let pending = json_response(&send(address, "optimize", 12, false), 503);
        assert_eq!(pending["code"], "optimizer_run_pending");
        let changed = json_response(&send(address, "optimize", 24, false), 409);
        assert_eq!(changed["code"], "optimizer_run_input_changed");
        complete.send(true).unwrap();
        in_flight.join().unwrap()
    });
    let first = json_response(&first, 200)["data"].clone();
    assert_eq!(first["summary"]["evidence_summary"]["window_hours"], 12);
    let proposal = &first["summary"]["pending_review"][0];
    assert_eq!(proposal["title"], "Inspect scheduler report");
    assert_eq!(balance(), initial - 960);
    let reviews = list(server.address);
    assert_eq!(reviews.as_array().unwrap().len(), 1);
    assert_eq!(reviews[0]["id"], proposal["id"]);

    // Reopen the API process and prove that it replays the storage receipt.
    drop(server);
    server = start();
    assert_eq!(
        json_response(&send(server.address, "optimize", 12, false), 200)["data"],
        first
    );
    assert_eq!(balance(), initial - 960);
    assert!(requests.try_recv().is_err(), "replay entered the provider");

    complete.send(true).unwrap();
    let preview = json_response(&send(server.address, "preview", 24, true), 200);
    requests.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
    assert_eq!(preview["data"]["summary"]["dry_run"], true);
    assert_eq!(
        preview["data"]["summary"]["pending_review"][0]["status_reason"],
        "dry_run"
    );
    assert_eq!(list(server.address), reviews);
    assert_eq!(balance(), initial - 1920);

    complete.send(false).unwrap();
    let unresolved = json_response(&send(server.address, "missing-usage", 12, false), 503);
    requests.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
    assert_eq!(unresolved["code"], "optimizer_run_pending");
    assert_eq!(list(server.address), reviews);
    let reserved_balance = balance();
    assert!(reserved_balance < initial - 1920);
    let retry = json_response(&send(server.address, "missing-usage", 12, false), 503);
    assert_eq!(retry["code"], "optimizer_run_pending");
    assert_eq!(balance(), reserved_balance);
    assert!(
        requests.try_recv().is_err(),
        "uncertain usage entered the provider again"
    );
    let reject_url = format!(
        "/api/v4/optimizer/proposals/{}/reject",
        proposal["id"].as_str().unwrap()
    );
    for reason in ["reviewed offline", "duplicate retry"] {
        let body = json!({"reason":reason}).to_string();
        let result = json_response(
            &request_with_body(server.address, "POST", &reject_url, Some(token), &body),
            200,
        );
        assert_eq!(result["data"]["status"], "rejected");
    }
    let reviewed = list(server.address);
    assert_eq!(reviewed[0]["status"], "rejected");
    assert_eq!(reviewed[0]["status_reason"], "reviewed offline");
    assert_eq!(
        json_response(&send(server.address, "optimize", 12, false), 200)["data"],
        first
    );
    assert_eq!(list(server.address), reviewed);
    done.send(()).unwrap();
    upstream.join().unwrap();
}

fn verify_paid_direct_chat(
    directory: PathBuf,
    connection: Value,
    provider: TcpListener,
    owner: u64,
    wallet: &str,
    token: &str,
    seed: &impl Fn(&str, Value, &str) -> Value,
    client: &StorageV2Client,
) {
    let start = || {
        start_server_at_connection(directory.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFUDB_OWNER_ID", owner.to_string())
                .env("TOFU_RELAY_BILLING", "true");
        })
    };
    let mut server = start();
    let send = |address: SocketAddr, idempotency: &str, model: Option<Value>| {
        let mut body = json!({
            "messages":[{"role":"user","content":"Describe the verified result."}],
            "max_tokens":64,
        });
        if let Some(model) = model {
            body["model"] = model;
        }
        let body = body.to_string();
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "POST /api/v4/chat/stream-direct HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {token}\r\nIdempotency-Key: {idempotency}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    };
    assert_eq!(
        json_response(
            &send(server.address, "paid-direct", Some(json!("protocol"))),
            402
        )["code"],
        "insufficient_funds"
    );
    provider.set_nonblocking(true).unwrap();
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    provider.set_nonblocking(false).unwrap();
    seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":50000,"ref_type":"deposit",
            "ref_id":"paid-direct-funds","ledger_id":"paid-direct-funds",
        }),
        "paid-direct-funds",
    );

    let upstream = |provider: TcpListener, include_usage, malformed_trailer| {
        thread::spawn(move || {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/chat/completions "));
            let mut length = None;
            loop {
                line.clear();
                assert!(socket.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let mut bytes = vec![0; length.expect("provider request body length")];
            socket.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["model"], "protocol-wire");
            assert_eq!(body["stream"], true);
            assert_eq!(body["stream_options"]["include_usage"], true);
            let output = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Verified provider output\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        );
            let usage = if include_usage {
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":800,\"completion_tokens\":49,\"total_tokens\":849}}\n\n"
            } else {
                ""
            };
            let mut response = format!("{output}{usage}data: [DONE]\n\n");
            if malformed_trailer {
                response.push_str("data: {\"incomplete\":\n\n");
            }
            write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            provider
        })
    };
    let balance = || {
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
    let completed = upstream(provider, true, false);
    let response = send(server.address, "paid-direct", None);
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("Verified provider output"), "{response}");
    assert!(response.contains("data: [DONE]"), "{response}");
    let provider = completed.join().unwrap();
    assert_eq!(balance(), 49200);
    drop(server);
    server = start();
    let model = json!({"creator_id":"local","model_id":"protocol"});
    let duplicate = json_response(
        &send(server.address, "paid-direct", Some(model.clone())),
        409,
    );
    assert_eq!(duplicate["code"], "direct_chat_already_admitted");
    assert_eq!(balance(), 49200);
    provider.set_nonblocking(true).unwrap();
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    provider.set_nonblocking(false).unwrap();

    let incomplete = upstream(provider, false, false);
    let response = send(
        server.address,
        "paid-direct-missing-usage",
        Some(model.clone()),
    );
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("billing_pending_usage"), "{response}");
    assert!(
        !response.contains("\"finish_reason\":\"stop\""),
        "{response}"
    );
    let provider = incomplete.join().unwrap();
    assert_eq!(balance(), 49200 - 16384);

    let malformed = upstream(provider, true, true);
    let response = send(server.address, "paid-direct-malformed-trailer", Some(model));
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("billing_pending_usage"), "{response}");
    assert!(
        !response.contains("\"finish_reason\":\"stop\""),
        "{response}"
    );
    malformed.join().unwrap();
    assert_eq!(balance(), 49200 - 2 * 16384);
}

fn verify_paid_headless_tools(
    directory: PathBuf,
    connection: Value,
    provider: TcpListener,
    owner: u64,
    wallet: &str,
    token: &str,
    seed: &impl Fn(&str, Value, &str) -> Value,
    client: Arc<StorageV2Client>,
    mut routing: Value,
    anthropic: bool,
) {
    use std::sync::atomic::{AtomicU64, Ordering};

    let (hold, first_cost, second_cost) = if anthropic {
        (16384 + 64 + 1, 800 + 49 + 3 + 5, 900 + 49 + 3 + 5)
    } else {
        (16384, 800, 900)
    };
    const CALLBACK: &str = "Handoff accepted by its owner.";
    const OTHER_TENANT: &str = "tofu_live_headless_paid_another_tenant";
    let use_tofudb = client.backend() == tofu_storage_client::StorageBackend::TofuDb;
    if use_tofudb {
        seed(
            "credential.create",
            json!({
                "owner_user_id":owner,"tenant_id":"another-tenant","credential_id":"headless-other-tenant",
                "account_user_id":wallet,"name":"Another tenant credential","prefix":"tofu_live_",
                "secret_hash":format!("{:x}",Sha256::digest(OTHER_TENANT)),
                "scopes":["tasks","agents:run"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            "headless-other-tenant-credential",
        );
    }
    let topup = 50000;
    seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":topup,"ref_type":"deposit",
            "ref_id":"paid-headless-funds","ledger_id":"paid-headless-funds",
        }),
        "paid-headless-funds",
    );
    let start = || {
        start_server_at_connection(directory.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFUDB_OWNER_ID", owner.to_string())
                .env("TOFU_RELAY_BILLING", "true");
        })
    };
    let request = json!({
        "async":true,"model":{"creator_id":"local","model_id":"protocol"},"max_tokens":64,
        "messages":[{"role":"user","content":"Record the handoff."}],"tools":[{
            "type":"function","function":{"name":"custom__handoff","description":"Record a handoff",
            "parameters":{"type":"object"}},"execution":{"mode":"client"}
        }],
    })
    .to_string();
    let send = |address: SocketAddr, key: &str, request: &str| {
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "POST /api/v4/agent/run HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {token}\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{request}", request.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    };
    let balance = |client: &StorageV2Client, wallet: &str| {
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
    let provider = Arc::new(provider);
    let physical_requests = Arc::new(AtomicU64::new(0));
    let respond = |round: u32, held_balance: i64, include_usage: bool, metered: bool| {
        let listener = Arc::clone(&provider);
        let seen = Arc::clone(&physical_requests);
        let client = Arc::clone(&client);
        let wallet = wallet.to_owned();
        thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            seen.fetch_add(1, Ordering::SeqCst);
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).unwrap();
            let endpoint = if anthropic {
                "/v1/messages"
            } else {
                "/v1/chat/completions"
            };
            assert!(line.starts_with(&format!("POST {endpoint} ")), "{line}");
            let mut length = None;
            let mut anthropic_version = None;
            loop {
                line.clear();
                assert!(socket.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                    if key.eq_ignore_ascii_case("anthropic-version") {
                        anthropic_version = Some(value.trim().to_owned());
                    }
                }
            }
            let mut bytes = vec![0; length.expect("provider request body length")];
            socket.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["model"], "protocol-wire");
            let before_send = balance(&client, &wallet);
            assert_eq!(
                (
                    body["stream_options"]["include_usage"].as_bool(),
                    before_send
                ),
                ((!anthropic && metered).then_some(true), held_balance),
                "model request did not carry both the metering option and the prior wallet hold",
            );
            if anthropic {
                assert_eq!(anthropic_version.as_deref(), Some("2023-06-01"));
                assert_eq!(body["max_tokens"], 64);
                assert_eq!(body["tools"][0]["name"], "custom__handoff");
                let last = body["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(last["role"], "user");
                if round == 2 {
                    let result = last["content"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|block| block["type"] == "tool_result")
                        .expect("own callback");
                    assert_eq!(result["tool_use_id"], "handoff-call");
                    assert_eq!(result["content"], CALLBACK);
                }
                let output = anthropic_tool_round(round, include_usage);
                write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{output}", output.len()).unwrap();
                return;
            }
            assert_eq!(body["tools"][0]["function"]["name"], "custom__handoff");
            let (delta, finish, tokens) = if round == 1 {
                assert_eq!(
                    body["messages"].as_array().unwrap().last().unwrap()["role"],
                    "user"
                );
                (
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                        "index":0,"id":"handoff-call","type":"function",
                        "function":{"name":"custom__handoff","arguments":"{}"}
                    }]}}]}),
                    "tool_calls",
                    800,
                )
            } else {
                let message = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|message| message["role"] == "tool")
                    .expect("own callback");
                assert_eq!(message["tool_call_id"], "handoff-call");
                assert_eq!(message["content"], CALLBACK);
                (
                    json!({"choices":[{"index":0,"delta":{"content":"Handoff complete."}}]}),
                    "stop",
                    900,
                )
            };
            let terminal = json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]});
            let mut output = format!("data: {delta}\n\ndata: {terminal}\n\n");
            if include_usage {
                let usage = json!({"choices":[],"usage":{"prompt_tokens":tokens,"completion_tokens":49,"total_tokens":tokens + 49}});
                output.push_str(&format!("data: {usage}\n\n"));
            }
            output.push_str("data: [DONE]\n\n");
            write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{output}", output.len()).unwrap();
        })
    };
    let wait_event = |address, task: &str, kind: &str| {
        let route = format!("/api/v4/tasks/{task}/events");
        // Each HTTP request already has a response deadline. The event also
        // waits for the resident round and durable payment settlement.
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        loop {
            let data = json_response(
                &request_with_token(address, "GET", &route, Some(token)),
                200,
            );
            if let Some(event) = data["data"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["type"] == kind)
            {
                return event.clone();
            }
            assert!(Instant::now() < deadline, "missing {kind}: {data}");
            thread::sleep(Duration::from_millis(25));
        }
    };
    let mut server = start();
    if use_tofudb {
        let foreign = request_with_body(
            server.address,
            "POST",
            "/api/v4/agent/run",
            Some(OTHER_TENANT),
            &request,
        );
        assert_eq!(json_response(&foreign, 422)["code"], "database_unsupported");
        let mut attached: Value = serde_json::from_str(&request).unwrap();
        attached["conversation_id"] = json!("another-conversation");
        let refused = send(server.address, "paid-agent-attached", &attached.to_string());
        assert_eq!(json_response(&refused, 422)["code"], "database_unsupported");
        provider.set_nonblocking(true).unwrap();
        assert!(
            matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        provider.set_nonblocking(false).unwrap();
    }
    let mut initial = topup;
    for (key, known) in [("paid-agent-complete", true), ("paid-agent-pending", false)] {
        let earlier = physical_requests.load(Ordering::SeqCst);
        let first = respond(1, initial - hold, true, true);
        let (left, right) = thread::scope(|threads| {
            let left = threads.spawn(|| send(server.address, key, &request));
            let right = send(server.address, key, &request);
            (left.join().unwrap(), right)
        });
        let admitted = json_response(&left, 202);
        let replay = json_response(&right, 202);
        assert_eq!(admitted["data"], replay["data"]);
        assert_ne!(
            left.contains("idempotency-replay: true"),
            right.contains("idempotency-replay: true")
        );
        let task = admitted["data"]["task_id"].as_str().unwrap();
        let call = wait_event(server.address, task, "custom_tool_call");
        first.join().unwrap();
        assert_eq!(physical_requests.load(Ordering::SeqCst), earlier + 1);
        provider.set_nonblocking(true).unwrap();
        assert!(
            matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        provider.set_nonblocking(false).unwrap();
        assert_eq!(balance(&client, wallet), initial - first_cost);
        let second = respond(2, initial - first_cost - hold, known, true);
        let callback = format!("/api/v4/tasks/{task}/tool_result");
        let reply =
            json!({"call_id":call["callId"],"content":CALLBACK,"is_error":false}).to_string();
        if use_tofudb {
            let events = format!("/api/v4/tasks/{task}/events");
            json_response(
                &request_with_token(server.address, "GET", &events, Some(OTHER_TENANT)),
                404,
            );
            json_response(
                &request_with_body(
                    server.address,
                    "POST",
                    &callback,
                    Some(OTHER_TENANT),
                    &reply,
                ),
                404,
            );
            let row = client
                .query(
                    "task_results.replay_get",
                    json!({
                        "key":task,"user_id":owner,"include_metadata":true,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(
                row["metadata"]["_headlessStorageTenant"],
                json!(client.tenant_id())
            );
            assert!(row["metadata"]["_headlessBirthNonce"]
                .as_str()
                .is_some_and(|nonce| nonce.len() == 32));
        }
        json_response(
            &request_with_body(server.address, "POST", &callback, Some(token), &reply),
            200,
        );
        json_response(
            &request_with_body(server.address, "POST", &callback, Some(token), &reply),
            404,
        );
        let terminal_kind = if known { "done" } else { "error" };
        let final_event = wait_event(server.address, task, terminal_kind);
        second.join().unwrap();
        assert_eq!(physical_requests.load(Ordering::SeqCst), earlier + 2);
        if known {
            assert_eq!(final_event["content"], "Handoff complete.");
            initial -= first_cost + second_cost;
        } else {
            assert!(
                final_event.to_string().contains("billing_pending_usage"),
                "{final_event}"
            );
            initial -= first_cost + hold;
        }
        assert_eq!(balance(&client, wallet), initial);
        drop(server);
        server = start();
        assert_eq!(wait_event(server.address, task, terminal_kind), final_event);
        let replay = send(server.address, key, &request);
        assert!(replay.contains("idempotency-replay: true"), "{replay}");
        assert_eq!(json_response(&replay, 202)["data"], admitted["data"]);
        let changed = request.replace("Record the handoff.", "Record a different handoff.");
        assert_eq!(
            json_response(&send(server.address, key, &changed), 409)["code"],
            "headless_idempotency_conflict"
        );
        provider.set_nonblocking(true).unwrap();
        assert!(
            matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        provider.set_nonblocking(false).unwrap();
        assert_eq!(balance(&client, wallet), initial);
    }
    if anthropic && !use_tofudb {
        provider.set_nonblocking(true).unwrap();
        assert!(
            matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        return;
    }
    routing["revision"] = json!(2);
    for counter in ["input", "output", "cache_read", "cache_write"] {
        routing["offerings"][0]["actual_pricing"][counter] = json!(0);
    }
    seed(
        "model_routing.commit",
        json!({
            "owner_user_id":owner,"tenant_id":"","expected_revision":1,
            "document":routing.clone(),"updated_at":12.0,
        }),
        "paid-headless-catalog-now-free",
    );
    let replay = send(server.address, "paid-agent-complete", &request);
    assert!(replay.contains("idempotency-replay: true"), "{replay}");
    json_response(&replay, 202);
    let first = respond(1, initial, false, false);
    let admitted = json_response(
        &send(server.address, "wallet-enabled-free-agent", &request),
        202,
    );
    let task = admitted["data"]["task_id"].as_str().unwrap();
    let call = wait_event(server.address, task, "custom_tool_call");
    first.join().unwrap();
    let second = respond(2, initial, false, false);
    let callback = format!("/api/v4/tasks/{task}/tool_result");
    let reply = json!({"call_id":call["callId"],"content":CALLBACK,"is_error":false}).to_string();
    json_response(
        &request_with_body(server.address, "POST", &callback, Some(token), &reply),
        200,
    );
    assert_eq!(
        wait_event(server.address, task, "done")["content"],
        "Handoff complete."
    );
    second.join().unwrap();
    assert_eq!(physical_requests.load(Ordering::SeqCst), 6);
    assert_eq!(balance(&client, wallet), initial);

    if use_tofudb {
        routing["revision"] = json!(3);
        routing["offerings"][0]["actual_pricing"]["input"] = json!(1);
        routing["connections"][0]["protocol"] = json!("openai_responses");
        seed(
            "model_routing.commit",
            json!({
                "owner_user_id":owner,"tenant_id":"","expected_revision":2,
                "document":routing,"updated_at":13.0,
            }),
            "headless-wallet-unsupported-paid-protocol",
        );
        let refused = send(server.address, "unsupported-paid-agent", &request);
        assert_eq!(
            json_response(&refused, 503)["code"],
            "headless_wallet_route_unavailable"
        );
        assert_eq!(balance(&client, wallet), initial);
    }
    provider.set_nonblocking(true).unwrap();
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}

fn anthropic_tool_round(round: u32, include_usage: bool) -> String {
    let (block, finish, input) = if round == 1 {
        (
            json!({"type":"tool_use","id":"handoff-call","name":"custom__handoff","input":{}}),
            "tool_use",
            800,
        )
    } else {
        (
            json!({"type":"text","text":"Handoff complete."}),
            "end_turn",
            900,
        )
    };
    let mut terminal =
        json!({"type":"message_delta","delta":{"stop_reason":finish,"stop_sequence":null}});
    if include_usage {
        terminal["usage"] = json!({"output_tokens":49});
    }
    let mut output = String::new();
    for event in [
        json!({"type":"message_start","message":{"id":format!("message-{round}"),"type":"message",
            "role":"assistant","model":"protocol-wire","content":[],"stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":input,"output_tokens":1,"cache_read_input_tokens":12,"cache_creation_input_tokens":10}}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_stop","index":0}),
        terminal,
        json!({"type":"message_stop"}),
    ] {
        output.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        ));
    }
    output
}

fn verify_paid_headless_text(
    directory: PathBuf,
    connection: Value,
    provider: TcpListener,
    owner: u64,
    wallet: &str,
    token: &str,
    seed: &impl Fn(&str, Value, &str) -> Value,
    client: &Arc<StorageV2Client>,
    replay_pause: &Mutex<Option<PausedStorageCommand>>,
) {
    const TOPUP: i64 = 50000;
    const HOLD: i64 = 16384 + 64 + 1;
    const COST: i64 = 900 + 49 + 3 + 5;
    seed(
        "billing.wallet.apply",
        json!({"user_id":wallet,"kind":"topup","amount_micro":TOPUP,
        "ref_type":"deposit","ref_id":"paid-headless-text-funds","ledger_id":"paid-headless-text-funds"}),
        "paid-headless-text-funds",
    );
    let balance = || {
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
    let start = || {
        start_server_at_connection(directory.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFUDB_OWNER_ID", owner.to_string())
                .env("TOFU_RELAY_BILLING", "true");
        })
    };
    let prefer = client.backend() == tofu_storage_client::StorageBackend::Sqlite;
    let mut request = json!({"model":{"creator_id":"local","model_id":"protocol"},
        "messages":[{"role":"user","content":"Write a handoff summary."}],"max_tokens":64});
    if !prefer {
        request["async"] = json!(true);
    }
    let request = request.to_string();
    let async_header = if prefer {
        "Prefer: respond-async\r\n"
    } else {
        ""
    };
    let send = |address: SocketAddr| {
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "POST /api/v4/agent/run HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {token}\r\nIdempotency-Key: paid-text-async\r\n{async_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{request}", request.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    };
    let server = start();
    let start_response = send(server.address);
    let accepted = json_response(&start_response, 202);
    let task = accepted["data"]["task_id"].as_str().unwrap();

    provider.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    let (socket, _) = loop {
        match provider.accept() {
            Ok(connection) => break connection,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(25))
            }
            Err(error) => panic!("Missing settled model transport: {error}"),
        }
    };
    socket
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /v1/messages "), "{line}");
    let mut length = None;
    loop {
        line.clear();
        assert!(socket.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let mut bytes = vec![0; length.expect("provider request body length")];
    socket.read_exact(&mut bytes).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        (body["model"].as_str(), body["stream"].as_bool(), balance()),
        (Some("protocol-wire"), Some(true), TOPUP - HOLD),
        "The selected model must use metered transport with a prior hold",
    );
    assert!(body["tools"].is_null() || body["tools"].as_array().is_some_and(Vec::is_empty));
    assert!(
        task.starts_with("agent_client_"),
        "Paid text was not admitted to the scoped Session: {start_response}"
    );
    let event_route = format!("/api/v4/tasks/{task}/events");
    let read_events = |address| {
        json_response(
            &request_with_token(address, "GET", &event_route, Some(token)),
            200,
        )
    };
    let deliver_terminal = move || {
        let output = anthropic_tool_round(2, true);
        write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{output}", output.len()).unwrap();
        drop(socket);
    };
    let (arrived, reached) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *replay_pause.lock().unwrap() = Some(PausedStorageCommand {
        operation: "event.bounds",
        kind: None,
        disconnect: false,
        arrived: arrived.clone(),
        release: released,
    });
    let during = thread::scope(|threads| {
        let fetch = threads.spawn(|| {
            let response = read_events(server.address);
            arrived.send(Some("http returned".to_owned())).unwrap();
            response
        });
        let paused_bounds = reached
            .recv_timeout(HTTP_RESPONSE_TIMEOUT)
            .unwrap()
            .is_none();
        deliver_terminal();
        if paused_bounds {
            // The old split read has already read a running task row. Hold its
            // bounds request until the actual storage authority commits terminal.
            let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
            loop {
                let task_row = client
                    .query(
                        "task_results.replay_get",
                        json!({
                            "key":task,"user_id":owner,
                        })
                        .as_object(),
                        None,
                        None,
                    )
                    .unwrap();
                if task_row["status"] == "done" {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Missing stored terminal row: {task_row}"
                );
                thread::sleep(Duration::from_millis(25));
            }
            release.send(()).unwrap();
        }
        fetch.join().unwrap()
    });
    replay_pause.lock().unwrap().take();
    let has_terminal = during["data"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["type"] == "done" && event["taskId"] == task);
    assert_eq!(
        has_terminal,
        during["data"]["done"] == true,
        "Task envelope and terminal event disagree within the same unpaged read\n{during}"
    );
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    let settled = loop {
        let response = read_events(server.address);
        if response["data"]["done"] == true {
            assert_eq!(response["data"]["status"], "done");
            let event = response["data"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["type"] == "done")
                .expect("paid text terminal event");
            assert_eq!(event["taskId"], task);
            assert_eq!(event["content"], "Handoff complete.");
            break response;
        }
        assert!(
            Instant::now() < deadline,
            "Missing paid text terminal event: {response}"
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(balance(), TOPUP - COST);
    drop(server);
    let reopened = start();
    assert_eq!(read_events(reopened.address)["data"], settled["data"]);
    let terminal = settled["data"]["events"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let sequence = terminal["seq"].as_i64().unwrap();
    let at_terminal = json_response(
        &request_with_token(
            reopened.address,
            "GET",
            &format!("{event_route}?cursor={sequence}"),
            Some(token),
        ),
        200,
    );
    assert_eq!(at_terminal["data"]["events"], json!([terminal]));
    assert_eq!(at_terminal["data"]["next_cursor"], sequence + 1);
    assert_eq!(at_terminal["data"]["done"], true);
    let after_terminal = json_response(
        &request_with_token(
            reopened.address,
            "GET",
            &format!("{event_route}?cursor={}", sequence + 1),
            Some(token),
        ),
        200,
    );
    assert_eq!(after_terminal["data"]["events"], json!([]));
    assert_eq!(after_terminal["data"]["done"], true);
    let foreign = client.query(
        tofu_db::headless_client_sqlite::REPLAY_PAGE_OPERATION,
        json!({"key":task,"user_id":owner+1,"cursor":0,"limit":100}).as_object(),
        None,
        None,
    );
    assert!(
        matches!(foreign, Ok(Value::Null) | Err(_)),
        "Foreign owner could read a task replay page: {foreign:?}"
    );
    let replay = send(reopened.address);
    assert!(replay.contains("idempotency-replay: true"), "{replay}");
    assert_eq!(json_response(&replay, 202)["data"], accepted["data"]);
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    assert_eq!(balance(), TOPUP - COST);
}

fn complete_direction_source(owner: u64, task: &str, created_at: u64) -> (Value, Value) {
    use tofu_research::research::published_resume::prepare_atomic_publication;
    let mut record = json!({"schema_version":1,"task_id":task,"direction":"Exact direction",
        "lang":"en","created_at":created_at,"updated_at":created_at,"status":"done","published_resume_v1":true,
        "checkpoint":{"version":1,"stages":{}}});
    for (stage, checkpoint_version, checkpoint_contract, artifact) in [
        (
            "harvest",
            "",
            "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
            json!({"arxiv_ids":["2210.00001"]}),
        ),
        (
            "survey",
            "comparison-matrix-v2",
            "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
            json!({"survey_md":"Historical source with claimed evidence",
                "open_gaps":{"open_gaps":[{"id":"gap-1","statement":"Owner linked gap"}]}}),
        ),
        (
            "ideate",
            "causal-mechanism-v2",
            "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
            json!({"accepted":[{"id":"same","title":"Owner selected idea","linked_gap_id":"gap-1"}],
                "rejected":[]}),
        ),
        (
            "evaluate",
            "cross-stage-revision-v2",
            "dcdfc185aab4c12d927901d819fc264dc0ed4a4a36afb68f46f5e007c507d363",
            json!({"review_usage":{"total_tokens":3},"research_cycle":{"status":"done"}}),
        ),
    ] {
        record["checkpoint"]["stages"][stage] = json!({"ok":true,"checkpoint_version":checkpoint_version,
            "checkpoint_contract":checkpoint_contract,"artifact":artifact});
    }
    let publication = prepare_atomic_publication(&record, owner, created_at).unwrap();
    record["result"] = publication.result;
    record["checkpoint"]["stages"]["publish"] = publication.checkpoint;
    (record, publication.artifacts)
}

#[test]
fn sqlite_resumes_an_acknowledged_legacy_research_publication() {
    verify_legacy_published_resume(true, true);
}

#[test]
fn tofudb_resumes_an_acknowledged_legacy_research_publication() {
    verify_legacy_published_resume(false, true);
}

#[test]
fn sqlite_resumes_a_pending_legacy_research_publication() {
    verify_legacy_published_resume(true, false);
}

#[test]
fn tofudb_resumes_a_pending_legacy_research_publication() {
    verify_legacy_published_resume(false, false);
}

fn verify_legacy_published_resume(sqlite: bool, already_published: bool) {
    let root = scratch("legacy-published-research-resume");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        authority_with_database(Some(Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
        ))))
    });
    let authority = sql
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(native.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let config_path = root.join("published-research-storage.json");
    std::fs::write(&config_path, connection.to_string()).unwrap();
    let storage =
        StorageV2Client::new(tofu_storage_client::read_connection_file(&config_path).unwrap())
            .unwrap();
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let command = |operation, payload: Value, id| {
        if let Some(sidecar) = &sql {
            sidecar.seed(operation, payload, id)
        } else {
            storage
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        }
    };
    let lookup = |namespace, key: &str| {
        let payload = json!({"namespace":namespace,"key":key});
        if let Some(sidecar) = &sql {
            sidecar.query_fixture("record.get", payload)
        } else {
            storage
                .query("record.get", payload.as_object(), None, None)
                .unwrap()
        }
    };

    let task = "legacy_published_research";
    let created_at = 120;
    let key = format!("1:{task}");
    let index = format!("1:{:013}:{task}", 9_999_999_999_999u64 - created_at);
    let (mut frozen, pair) = complete_direction_source(1, task, created_at);
    let expected_result = frozen.as_object_mut().unwrap().remove("result").unwrap();
    frozen
        .as_object_mut()
        .unwrap()
        .remove("published_resume_v1");
    frozen["status"] = json!("running");
    let published_checkpoint = frozen["checkpoint"]["stages"]
        .as_object_mut()
        .unwrap()
        .remove("publish")
        .unwrap();
    command(
        "record.put",
        json!({"namespace":"research.runs.v1","key":key,
        "value":frozen,"expected_version":0}),
        "seed-legacy-before-publish",
    );
    command(
        "record.put",
        json!({"namespace":"research.run_index.v1","key":index,
        "value":{"schema_version":1,"task_id":task,"direction":frozen["direction"],
            "lang":"en","status":"running","created_at":created_at,"updated_at":created_at},
        "expected_version":0}),
        "seed-legacy-run-index",
    );

    let server = start_server_at_connection(root, connection, |_, _| {});
    let endpoint = format!("/api/v4/research/records/{task}/resume");
    let resume = || request_with_body(server.address, "POST", &endpoint, None, "{}");
    let before = lookup("research.runs.v1", &key);
    let before_index = lookup("research.run_index.v1", &index);
    assert_eq!(
        json_response(&resume(), 501)["code"],
        "research_resume_runtime_required"
    );
    assert_eq!(lookup("research.runs.v1", &key), before);
    assert_eq!(lookup("research.run_index.v1", &index), before_index);

    let artifact_request = json!({"user_id":1,"paper_hash":pair[0]["paper_hash"],"lang":"en"});
    let read_artifacts = || {
        storage
            .query(
                "research.artifacts.get",
                artifact_request.as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(read_artifacts(), json!([]));
    let acknowledged_artifacts = if already_published {
        command(
            "research.artifact.upsert",
            json!({"user_id":1,"publication_pair":pair}),
            "legacy-research-publication",
        );
        let artifacts = read_artifacts();
        assert_eq!(artifacts.as_array().unwrap().len(), 2);

        // The historical executor saved stage_done before writing the terminal.
        // Recreate a crash after that acknowledged checkpoint on the original row.
        frozen["checkpoint"]["stages"]["publish"] = published_checkpoint;
        Some(artifacts)
    } else {
        frozen["status"] = json!("aborted");
        None
    };
    command(
        "record.put",
        json!({"namespace":"research.runs.v1","key":key,
        "value":frozen,"expected_version":before["version"]}),
        "seed-legacy-after-publish",
    );

    for deduped in [false, true] {
        assert_eq!(
            json_response(&resume(), 200)["data"],
            json!({"task_id":task,"deduped":deduped})
        );
        let terminal = lookup("research.runs.v1", &key);
        assert_eq!(terminal["version"], 3);
        assert_eq!(terminal["value"]["status"], "done");
        assert_eq!(terminal["value"]["result"], expected_result);
        let index = lookup("research.run_index.v1", &index);
        assert_eq!(index["version"], 2);
        assert_eq!(index["value"]["status"], "done");
        let artifacts = read_artifacts();
        if let Some(acknowledged) = &acknowledged_artifacts {
            assert_eq!(&artifacts, acknowledged);
        } else {
            let actual = artifacts.as_array().unwrap();
            assert_eq!(actual.len(), 2);
            for artifact in pair.as_array().unwrap() {
                assert!(actual.iter().any(|row| {
                    row["lang_key"] == artifact["lang_key"] && row["report"] == artifact["report"]
                }));
            }
        }
    }
    if let Some(sidecar) = &sql {
        let request = sidecar
            .authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(op, payload)| {
                op == "record.put" && payload["research_resume_record_version"] == 2
            })
            .unwrap()
            .1
            .clone();
        for (owner, scoped_key) in [(2, key.clone()), (1, format!("2:{task}"))] {
            let mut foreign = request.clone();
            foreign["user_id"] = json!(owner);
            foreign["key"] = json!(scoped_key);
            let previous = sidecar.authority.seen.lock().unwrap().len();
            let denied = storage
                .command(
                    "record.put",
                    foreign.as_object(),
                    Some("invalid-legacy-publication-scope"),
                    None,
                )
                .unwrap_err();
            assert!(matches!(
                denied.code.as_str(),
                "database_unsupported" | "database_forbidden"
            ));
            assert_eq!(sidecar.authority.seen.lock().unwrap().len(), previous);
        }
    }
}
