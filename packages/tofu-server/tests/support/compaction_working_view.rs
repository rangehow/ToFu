//! Exercise actual resident compaction publication and an authenticated cold successor.
use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const OWNER_KEY: &str = "tofu_live_compaction_working_view";
const CONVERSATION: &str = "owned-compaction-working-view";
// Sized so the full production tool catalog fits under the admission
// ceiling in the shared estimator's units (tool schemas alone measure
// ~12.5k tokens there); history pressure is sized relative to this
// window, so automatic compaction still triggers.
const AUTOMATIC_FIXTURE_CONTEXT_WINDOW: u64 = 32_000;
// These cases exercise explicit compaction or stream retries with room for the
// evolving production tool catalog. The window-pressure cases set their own limit.
const ORDINARY_FIXTURE_CONTEXT_WINDOW: u64 = 128_000;

enum ModelQuote {
    AutomaticRestart,
    Free,
    FreeDuringActiveRetry,
    KnownRetryBoundary { repriced: bool },
    FreeDuringEmptyStop,
    RepeatedEmptyStop,
    RepeatedIncompleteReply,
    RepricedDuringActiveRetry,
    Paid,
    PaidBeyondWindow { scheduled: bool },
    ToolSchemasFillWindow { scheduled: bool },
}

#[test]
fn native_compaction_working_view_survives_resident_restart() {
    exercise_compaction_view(false, ModelQuote::AutomaticRestart, false);
}

#[test]
fn sqlite_native_compaction_working_view_survives_resident_restart() {
    exercise_compaction_view(true, ModelQuote::AutomaticRestart, false);
}

#[test]
fn native_scheduled_compaction_consumes_the_registered_free_route() {
    exercise_compaction_view(false, ModelQuote::Free, false);
}

#[test]
fn sqlite_scheduled_compaction_consumes_the_registered_free_route() {
    exercise_compaction_view(true, ModelQuote::Free, false);
}

#[test]
fn native_scheduled_compaction_applies_to_the_active_text_reply_retry() {
    exercise_compaction_view(false, ModelQuote::FreeDuringActiveRetry, false);
}

#[test]
fn sqlite_scheduled_compaction_applies_to_the_active_text_reply_retry() {
    exercise_compaction_view(true, ModelQuote::FreeDuringActiveRetry, false);
}

#[test]
fn native_scheduled_compaction_acknowledges_the_known_retry_boundary() {
    exercise_compaction_view(
        false,
        ModelQuote::KnownRetryBoundary { repriced: false },
        false,
    );
}

#[test]
fn sqlite_scheduled_compaction_acknowledges_the_known_retry_boundary() {
    exercise_compaction_view(
        true,
        ModelQuote::KnownRetryBoundary { repriced: false },
        false,
    );
}

#[test]
fn native_scheduled_compaction_keeps_next_reply_at_repriced_retry_boundary() {
    exercise_compaction_view(
        false,
        ModelQuote::KnownRetryBoundary { repriced: true },
        false,
    );
}

#[test]
fn sqlite_scheduled_compaction_keeps_next_reply_at_repriced_retry_boundary() {
    exercise_compaction_view(
        true,
        ModelQuote::KnownRetryBoundary { repriced: true },
        false,
    );
}

#[test]
fn native_scheduled_compaction_applies_before_same_round_empty_stop_retry() {
    exercise_compaction_view(false, ModelQuote::FreeDuringEmptyStop, false);
}

#[test]
fn sqlite_scheduled_compaction_applies_before_same_round_empty_stop_retry() {
    exercise_compaction_view(true, ModelQuote::FreeDuringEmptyStop, false);
}

#[test]
fn native_resident_compaction_bounds_complete_empty_stop_retries() {
    exercise_compaction_view(false, ModelQuote::RepeatedEmptyStop, false);
}

#[test]
fn sqlite_resident_compaction_bounds_complete_empty_stop_retries() {
    exercise_compaction_view(true, ModelQuote::RepeatedEmptyStop, false);
}

#[test]
fn native_resident_bounds_repeated_incomplete_replies() {
    exercise_compaction_view(false, ModelQuote::RepeatedIncompleteReply, false);
}

#[test]
fn sqlite_resident_bounds_repeated_incomplete_replies() {
    exercise_compaction_view(true, ModelQuote::RepeatedIncompleteReply, false);
}

#[test]
fn native_scheduled_compaction_checks_the_active_text_reply_retry_price_again() {
    exercise_compaction_view(false, ModelQuote::RepricedDuringActiveRetry, false);
}

#[test]
fn sqlite_scheduled_compaction_checks_the_active_text_reply_retry_price_again() {
    exercise_compaction_view(true, ModelQuote::RepricedDuringActiveRetry, false);
}

#[test]
fn native_scheduled_compaction_keeps_marker_when_summary_requires_payment() {
    exercise_compaction_view(false, ModelQuote::Paid, false);
}

#[test]
fn sqlite_scheduled_compaction_keeps_marker_when_summary_requires_payment() {
    exercise_compaction_view(true, ModelQuote::Paid, false);
}

#[test]
fn native_scheduled_compaction_preserves_paid_automatic_rounds_and_usage() {
    for scheduled in [false, true] {
        exercise_compaction_view(false, ModelQuote::PaidBeyondWindow { scheduled }, false);
    }
}

#[test]
fn sqlite_scheduled_compaction_preserves_paid_automatic_rounds_and_usage() {
    for scheduled in [false, true] {
        exercise_compaction_view(true, ModelQuote::PaidBeyondWindow { scheduled }, false);
    }
}

#[test]
fn native_scheduled_compaction_preserves_normal_admission_when_tool_schemas_fill_the_window() {
    for scheduled in [false, true] {
        exercise_compaction_view(
            false,
            ModelQuote::ToolSchemasFillWindow { scheduled },
            false,
        );
    }
}

#[test]
fn sqlite_scheduled_compaction_preserves_normal_admission_when_tool_schemas_fill_the_window() {
    for scheduled in [false, true] {
        exercise_compaction_view(true, ModelQuote::ToolSchemasFillWindow { scheduled }, false);
    }
}

#[test]
fn native_scheduled_compaction_retires_after_cold_restart_without_another_summary() {
    exercise_compaction_view(false, ModelQuote::Free, true);
}

#[test]
fn sqlite_scheduled_compaction_retires_after_cold_restart_without_another_summary() {
    exercise_compaction_view(true, ModelQuote::Free, true);
}

fn exercise_compaction_view(sqlite: bool, model_quote: ModelQuote, drop_retirement: bool) {
    let root = scratch("compaction-working-view");
    let owner = 2;
    let ordinary_reply = "Reply after the compaction opportunity";
    let price = match model_quote {
        ModelQuote::Paid | ModelQuote::PaidBeyondWindow { .. } => 1,
        ModelQuote::AutomaticRestart
        | ModelQuote::Free
        | ModelQuote::FreeDuringActiveRetry
        | ModelQuote::KnownRetryBoundary { .. }
        | ModelQuote::FreeDuringEmptyStop
        | ModelQuote::RepeatedEmptyStop
        | ModelQuote::RepeatedIncompleteReply
        | ModelQuote::RepricedDuringActiveRetry
        | ModelQuote::ToolSchemasFillWindow { .. } => 0,
    };
    let reprice_during_wire = matches!(model_quote, ModelQuote::RepricedDuringActiveRetry);
    let empty_stop = matches!(model_quote, ModelQuote::FreeDuringEmptyStop);
    let repeated_empty_stop = matches!(model_quote, ModelQuote::RepeatedEmptyStop);
    let repeated_incomplete = matches!(model_quote, ModelQuote::RepeatedIncompleteReply);
    let known_retry_boundary = matches!(model_quote, ModelQuote::KnownRetryBoundary { .. });
    let reprice_at_retry_boundary = matches!(
        model_quote,
        ModelQuote::KnownRetryBoundary { repriced: true }
    );
    let schedule_during_wire = reprice_during_wire
        || empty_stop
        || known_retry_boundary
        || matches!(model_quote, ModelQuote::FreeDuringActiveRetry);
    let scheduled_unavailable =
        reprice_during_wire || reprice_at_retry_boundary || matches!(model_quote, ModelQuote::Paid);
    let ordinary_automatic = matches!(model_quote, ModelQuote::PaidBeyondWindow { .. });
    let tool_schema_floor = matches!(model_quote, ModelQuote::ToolSchemasFillWindow { .. });
    let marker_requested = !matches!(
        model_quote,
        ModelQuote::AutomaticRestart
            | ModelQuote::ToolSchemasFillWindow { scheduled: false }
            | ModelQuote::PaidBeyondWindow { scheduled: false }
            | ModelQuote::RepeatedEmptyStop
            | ModelQuote::RepeatedIncompleteReply
    );
    let registered_capacity = if tool_schema_floor {
        1024
    } else if ordinary_automatic || matches!(model_quote, ModelQuote::AutomaticRestart) {
        AUTOMATIC_FIXTURE_CONTEXT_WINDOW
    } else {
        ORDINARY_FIXTURE_CONTEXT_WINDOW
    };
    let model = "registered-reply";
    let sqlite_authority = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native_authority = (!sqlite).then(|| {
        authority_with_owner(
            Some(Arc::new(Mutex::new(
                AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
            ))),
            owner,
        )
    });
    let authority = sqlite_authority
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(native_authority.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
               "port":authority.port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1,"ownerId":owner})
    };
    let connection_path = root.join("resident-storage.json");
    std::fs::write(&connection_path, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&connection_path).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let seed = |operation: &str, payload: Value, command: &str| {
        if let Some(sidecar) = &sqlite_authority {
            sidecar.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let wallet = "resident-working-view-owner";
    let account = seed(
        "tenant.user.create",
        json!({
            "user_id":wallet,"email":"working-view-owner@example.test","password_hash":"fixture",
            "display_name":"Working View Owner","role":"user","created_at":100,
        }),
        "create-resident-working-view-owner",
    );
    assert_eq!(account["owner_user_id"], owner);
    seed(
        "credential.create",
        json!({
            "owner_user_id":owner,"account_user_id":wallet,"tenant_id":"","credential_id":"working-view-key",
            "name":"Compaction working view","prefix":"tofu_live_","scopes":["conversations","chat"],
            "secret_hash":format!("{:x}",Sha256::digest(OWNER_KEY)),
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
        }),
        "working-view-key",
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let registered_route = {
        let catalog = json!({
            "contract_version":"tofu.model-routing/v2","revision":1,
            "creators":[{"creator_id":"local","name":"Local"}],
            "models":[{"creator_id":"local","model_id":model,"display_name":"Local reply",
                "capabilities":["text"],"context_window":ORDINARY_FIXTURE_CONTEXT_WINDOW}],
            "providers":[{"provider_id":"ollama","name":"Ollama","scope":"local"}],
            "provider_accesses":[{"provider_access_id":"local","provider_id":"ollama","enabled":true,"quota_policy":{}}],
            "connections":[{"connection_id":"local","provider_access_id":"local",
                "base_url":format!("http://{address}/v1"),"protocol":"local_serve","priority":1,"enabled":true}],
            "credentials":[{"credential_id":"local","provider_access_id":"local","kind":"local_identity",
                "enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],
                    "models":[{"creator_id":"local","model_id":model}]},"quota_policy":{}}],
            "offerings":[{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed",
                "model":{"creator_id":"local","model_id":model},"capabilities":["text"],"context_window":registered_capacity,
                "enabled":true,"stale":false,"priority":1,"actual_pricing":{"currency":"USD",
                    "unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":price}}],
            "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local",
                "wire_model_id":"exact-registered-wire","priority":1,"max_output_tokens":if tool_schema_floor { 256 } else { 2048 },
                "identity_confidence":"high","probe_status":"passed"}],
            "revocation_history":[],
        });
        seed(
            "model_routing.commit",
            json!({
                "owner_user_id":owner,"tenant_id":"","expected_revision":0,"document":catalog.clone(),"updated_at":11.0,
            }),
            "working-view-registered-route",
        );
        catalog
    };
    seed(
        "conversation.create",
        json!({
            "user_id":owner, "conv_id":CONVERSATION,"settings":{"model":model},
        }),
        "create-working-view-conversation",
    );
    let assistant_history = if marker_requested && !ordinary_automatic && !tool_schema_floor {
        // Give the scheduled request a real oldest Turn to fold under the
        // same retention budget as the resident, while the reply still fits.
        // Size by the MEASURED cost of the joined history (the estimator's
        // per-message accounting is not additive across fragments), growing
        // until the history alone exceeds the preserve budget — that excess
        // is what forces the oldest turn out of the preserved tail.
        let preserve = tofu_compaction::manual::manual_preserve_budget(registered_capacity) as u64;
        let fragment = "settled evidence    ";
        let fragment_tokens = tofu_core_rs::engine::context::estimate_text_tokens(fragment).max(1);
        let mut history = fragment.repeat(usize::try_from(preserve / fragment_tokens + 1).unwrap());
        while tofu_core_rs::engine::context::estimate_text_tokens(&history) <= preserve {
            history.push_str(fragment);
        }
        history
    } else if ordinary_automatic || matches!(model_quote, ModelQuote::AutomaticRestart) {
        // Size history directly above the admission hard ceiling for the
        // fixture window so automatic compaction triggers regardless of how
        // lean the Round-0 tool schema surface is.
        let ceiling =
            tofu_core_rs::engine::compaction::AdmissionBudget::resolve(registered_capacity, 200)
                .hard_ceiling
                + 1024;
        let fragment = "settled evidence ";
        let fragment_tokens = tofu_core_rs::engine::context::estimate_text_tokens(fragment).max(1);
        let mut history = fragment.repeat(usize::try_from(ceiling / fragment_tokens + 1).unwrap());
        while tofu_core_rs::engine::context::estimate_text_tokens(&history) <= ceiling {
            history.push_str(fragment);
        }
        history
    } else {
        "settled evidence ".repeat(1800)
    };
    for (index, actor) in ["human", "assistant", "human", "assistant"]
        .into_iter()
        .enumerate()
    {
        let id = format!("prior-{index}");
        let source = if index == 0 {
            "Prior owner history sentinel"
        } else {
            "Prior settled history"
        };
        // Keep the human sentinel small enough to survive verbatim. The
        // assistant history supplies the window pressure that compaction can reduce.
        let content = if index == 1 {
            format!("Old assistant detail: {assistant_history}")
        } else {
            format!("{source} {index}")
        };
        seed(
            "turn.append_settled",
            json!({
                "user_id":owner,"conversation_id":CONVERSATION,"command_id":id,"turn_id":id,
                "actor":actor,"projection":{"content":content},
            }),
            &id,
        );
    }

    let api = start_server_at_connection(root.clone(), connection.clone(), |_, cmd| {
        cmd.env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", owner.to_string());
    });
    let post = |path: &str, value: Value| {
        json_response(
            &request_with_body(
                api.address,
                "POST",
                path,
                Some(OWNER_KEY),
                &value.to_string(),
            ),
            200,
        )
    };
    let pair = post(
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        json!({"commandId":"public-working-view-birth","parentTurnId":"prior-3",
            "message":"Please write the next reply.","config":{"model":model,"maxTokens":200}}),
    )["data"]
        .clone();
    let attempt = pair["attempt"]["attemptId"].as_str().unwrap();
    let marker_selector = json!({"namespace":"conversation.working_view_compaction.v1",
        "key":format!("{owner}:{:x}", Sha256::digest(CONVERSATION)),
        "conversation_id":CONVERSATION,"user_id":owner,
    });
    let read_marker = || {
        client
            .query("record.get", marker_selector.as_object(), None, None)
            .unwrap()
    };
    let schedule = |expected_boundary| {
        let scheduled = post(
            &format!("/api/v4/conversations/{CONVERSATION}/compact"),
            json!({}),
        );
        assert_eq!(scheduled["data"]["scheduled"], true);
        assert_eq!(
            scheduled["data"]["appliesAt"], expected_boundary,
            "{scheduled}"
        );
        let id = scheduled["data"]["requestId"].as_str().unwrap().to_owned();
        assert_eq!(read_marker()["value"]["requestId"], id);
        id
    };
    let scheduled_request =
        (marker_requested && !schedule_during_wire).then(|| schedule("next_reply"));
    let (notify_first_wire, first_wire) = mpsc::channel();
    let (release_first_wire, wait_for_first_wire_release) = mpsc::channel();
    let rejected_wire = tool_schema_floor.then(|| listener.try_clone().unwrap());
    let (sender, requests) = mpsc::channel();
    use tofu_core_rs::engine::fallback::{
        auto_turn_backoff_seconds, AUTO_TURN_RETRY_MAX, EMPTY_STOP_RETRY_MAX,
    };
    let bounded_empty_requests = (1 + EMPTY_STOP_RETRY_MAX + AUTO_TURN_RETRY_MAX) as usize;
    let bounded_incomplete_requests = (1 + AUTO_TURN_RETRY_MAX) as usize;
    let (stop_responding, stop_responder) = mpsc::channel();
    if repeated_incomplete {
        listener.set_nonblocking(true).unwrap();
    }
    let serving = (!tool_schema_floor).then(|| thread::spawn(move || {
        let mut replies = 0;
        let mut interrupt_initial_reply = schedule_during_wire;
        loop {
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error)
                    if repeated_incomplete && error.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    match stop_responder.recv_timeout(Duration::from_millis(10)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        _ => break,
                    }
                }
                Err(error) => panic!("accept model call: {error}"),
            };
            if repeated_incomplete {
                stream.set_nonblocking(false).unwrap();
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut size = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = length.trim().parse().unwrap();
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            let payload: Value = serde_json::from_slice(&body).unwrap();
            let summary_request =
                request_contains(&payload, "Summarize the following conversation segment:");
            sender.send(payload).unwrap();
            let incomplete_reply = repeated_incomplete && replies < bounded_incomplete_requests;
            if repeated_empty_stop || incomplete_reply || std::mem::take(&mut interrupt_initial_reply) {
                if !repeated_empty_stop && !incomplete_reply {
                notify_first_wire.send(()).unwrap();
                wait_for_first_wire_release.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
                }
                let sse = if empty_stop || repeated_empty_stop {
                    let event = json!({"choices":[{"index":0,"delta":{"content":""},"finish_reason":"stop"}]});
                    format!("data: {event}\n\ndata: [DONE]\n\n")
                } else {
                    let event = json!({"choices":[{"index":0,"delta":{"content":"Discard the incomplete reply"},"finish_reason":null}]});
                    format!("data: {event}\n\n")
                };
                write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len()).unwrap();
                if repeated_empty_stop || incomplete_reply {
                    replies += 1;
                    if repeated_empty_stop && replies == bounded_empty_requests {
                        break;
                    }
                }
                continue;
            }
            let text = if summary_request {
                "Condensed owner history"
            } else {
                ordinary_reply
            };
            let event = json!({
                "choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":15,"completion_tokens":5},
            });
            let sse = format!("data: {event}\n\ndata: [DONE]\n\n");
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",sse.len()).unwrap();
            if !summary_request {
                replies += 1;
                if repeated_incomplete
                    || replies == if scheduled_unavailable || ordinary_automatic { 1 } else { 2 }
                {
                    break;
                }
            }
        }
    }));
    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident.stderr");
    let spawn = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap());
        RunningServer {
            child: command.spawn().unwrap(),
            address,
            data_dir: root.clone(),
            stderr: Arc::new(Mutex::new(String::new())),
        }
    };
    let interrupted_retirement = drop_retirement.then(|| {
        let (arrived, arrival) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "record.delete",
            kind: None,
            disconnect: true,
            arrived,
            release: waiting,
        });
        (arrival, release)
    });
    let mut worker = spawn();
    wait_for_resident_ready(&mut worker, &state, &log_path);
    let reprice = || {
        let mut catalog = registered_route.clone();
        catalog["revision"] = json!(2);
        catalog["offerings"][0]["actual_pricing"]["cache_write"] = json!(1);
        let result = seed(
            "model_routing.commit",
            json!({
                "owner_user_id":owner,"tenant_id":"","expected_revision":1,"document":catalog,"updated_at":12.0,
            }),
            "reprice-the-active-reply",
        );
        assert_eq!(result["revision"], 2, "{result}");
    };
    let scheduled_request = if known_retry_boundary {
        first_wire.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        let (arrived, arrival) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "turn.event.record_batch",
            kind: Some("resend"),
            disconnect: false,
            arrived,
            release: waiting,
        });
        release_first_wire.send(()).unwrap();
        arrival
            .recv_timeout(HTTP_RESPONSE_TIMEOUT)
            .expect("the live worker reached its resend boundary");
        let boundary = if reprice_at_retry_boundary {
            reprice();
            "next_reply"
        } else {
            "next_model_call"
        };
        let request = schedule(boundary);
        assert_eq!(schedule(boundary), request);
        use tofu_core_rs::engine::resident::{CommandControlClient, ControlEndpoint};
        let endpoint = ControlEndpoint::from_current_service_state(&state).unwrap();
        for (request_owner, requested_tenant) in [(owner + 1, ""), (owner, "77")] {
            let result = CommandControlClient::call(
                &endpoint,
                "scheduled_compaction_hint",
                "",
                request_owner,
                json!({"tenantId":requested_tenant, "conversationId":CONVERSATION, "requestId":request}),
                None,
            ).unwrap();
            assert!(result.is_null());
        }
        release.send(()).unwrap();
        Some(request)
    } else if schedule_during_wire {
        first_wire.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        let request = schedule("next_reply");
        if reprice_during_wire {
            reprice();
        }
        release_first_wire.send(()).unwrap();
        Some(request)
    } else {
        scheduled_request
    };
    if repeated_incomplete {
        let budget = Duration::from_secs_f64(
            (1..=AUTO_TURN_RETRY_MAX)
                .map(auto_turn_backoff_seconds)
                .sum(),
        );
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT + budget;
        let selector = json!({"user_id":owner, "conversation_id":CONVERSATION,
            "turn_id":pair["turn"]["turnId"]});
        let read_turn = || {
            client
                .query("turn.get", selector.as_object(), None, None)
                .unwrap()
        };
        let settled = loop {
            let turn = read_turn();
            if matches!(turn["status"].as_str(), Some("failed" | "completed")) {
                break turn;
            }
            assert!(
                Instant::now() < deadline && worker.child.try_wait().unwrap().is_none(),
                "{turn}"
            );
            thread::sleep(Duration::from_millis(20));
        };
        let _ = stop_responding.send(());
        serving.unwrap().join().unwrap();
        let observed: Vec<_> = requests.try_iter().collect();
        assert_eq!(
            observed.len(),
            bounded_incomplete_requests,
            "settlement: {settled}"
        );
        assert!(observed.iter().all(|call| {
            call["model"] == "exact-registered-wire"
                && !request_contains(call, "Discard the incomplete reply")
                && !request_contains(call, "Summarize the following conversation segment:")
        }));
        assert_eq!(settled["status"], "failed");
        assert_eq!(settled["settlement"]["finishReason"], "error");
        let seen = authority.seen.lock().unwrap();
        let terminal: Vec<_> = seen
            .iter()
            .filter(|(operation, payload)| {
                operation == "turn.event.record"
                    && payload["attempt_id"] == attempt
                    && payload["terminal"] == true
            })
            .collect();
        assert_eq!(terminal.len(), 1);
        assert_eq!(
            terminal[0].1["task_event"]["event"]["error"]["kind"],
            "premature_close"
        );
        drop(seen);
        drop(worker);
        assert_eq!(read_turn(), settled);
        return;
    }
    if tool_schema_floor || repeated_empty_stop {
        let retry_time = if repeated_empty_stop {
            Duration::from_secs_f64(
                (1..=AUTO_TURN_RETRY_MAX)
                    .map(auto_turn_backoff_seconds)
                    .sum(),
            )
        } else {
            Duration::ZERO
        };
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT + retry_time;
        let selector = json!({"user_id":owner, "conversation_id":CONVERSATION,
            "turn_id":pair["turn"]["turnId"]});
        loop {
            let turn = client
                .query("turn.get", selector.as_object(), None, None)
                .unwrap();
            if turn["status"] == "failed" {
                assert_eq!(
                    turn["settlement"]["finishReason"],
                    if repeated_empty_stop {
                        "error"
                    } else {
                        "context_limit"
                    }
                );
                break;
            }
            assert!(
                Instant::now() < deadline && worker.child.try_wait().unwrap().is_none(),
                "{turn}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        if let Some(wire) = rejected_wire {
            wire.set_nonblocking(true).unwrap();
            assert_eq!(
                wire.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        } else {
            serving.unwrap().join().unwrap();
            assert_eq!(requests.try_iter().count(), bounded_empty_requests);
            assert!(authority
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|(operation, payload)| {
                    operation == "turn.event.record"
                        && payload["attempt_id"] == attempt
                        && payload["terminal"] == true
                        && payload["task_event"]["event"]["error"]["kind"] == "abnormal_stop"
                }));
        }
        let marker = read_marker();
        if let Some(id) = scheduled_request {
            assert_eq!(marker["version"], 1);
            assert_eq!(marker["value"]["requestId"], id);
        } else {
            assert!(marker.is_null());
        }
        return;
    }
    let serving = serving.unwrap();
    wait_for_resident_attempt(&client, attempt, &mut worker, &log_path);
    if empty_stop {
        let seen = authority.seen.lock().unwrap();
        let rounds: std::collections::BTreeSet<_> = seen
            .iter()
            .filter(|(operation, _)| {
                matches!(
                    operation.as_str(),
                    "turn.event.record" | "turn.event.record_batch"
                )
            })
            .flat_map(|(_, payload)| {
                payload["entries"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(std::slice::from_ref(payload))
            })
            .filter(|entry| entry["attempt_id"] == attempt)
            .map(|entry| &entry["task_event"]["event"])
            .filter(|event| event["type"] == "round_start")
            .filter_map(|event| event["roundNum"].as_u64())
            .collect();
        assert_eq!(rounds, std::collections::BTreeSet::from([1]));
    }
    let checkpoint = client
        .query(
            "model_continuation.get",
            json!({
                "user_id":owner,"conversation_id":CONVERSATION,"lane_id":"main",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    if schedule_during_wire && !scheduled_unavailable && checkpoint.is_null() {
        let observed: Vec<_> = requests.try_iter()
            .map(|request| json!({
                "summary":request_contains(&request, "Summarize the following conversation segment:"),
                "oldText":request_contains(&request, "Old assistant detail"),
                "model":request["model"],
            }))
            .collect();
        panic!("the active reply settled without publishing its scheduled view: wire={observed:?}, marker={}", read_marker());
    }
    if ordinary_automatic {
        serving.join().unwrap();
        let observed: Vec<_> = requests.try_iter().collect();
        assert_eq!(observed.len(), 2);
        assert!(observed
            .iter()
            .all(|request| request["model"] == "exact-registered-wire"));
        assert!(request_contains(
            &observed[0],
            "Summarize the following conversation segment:"
        ));
        assert!(request_contains(&observed[1], "Condensed owner history"));
        assert!(request_contains(&checkpoint, "Condensed owner history"));
        assert!(checkpoint["scheduledRequestId"].is_null());
        let creates: Vec<_> = authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(operation, _)| operation == "compaction_archive.create")
            .map(|(_, payload)| payload["trigger"].clone())
            .collect();
        assert_eq!(creates, vec![json!("window")]);
        let turn = client.query(
            "turn.get",
            json!({"user_id":owner,"conversation_id":CONVERSATION,"turn_id":pair["turn"]["turnId"]}).as_object(),
            None, None,
        ).unwrap();
        assert_eq!(turn["settlement"]["usage"]["rounds"], 2);
        assert_eq!(turn["settlement"]["usage"]["inputTokens"], 30);
        let marker = read_marker();
        if let Some(id) = scheduled_request {
            assert_eq!(marker["version"], 1);
            assert_eq!(marker["value"]["requestId"], id);
        } else {
            assert!(marker.is_null());
        }
        return;
    }
    if scheduled_unavailable {
        serving.join().unwrap();
        let observed: Vec<_> = requests.try_iter().collect();
        assert_eq!(observed.len(), if schedule_during_wire { 2 } else { 1 });
        assert!(observed
            .iter()
            .all(|call| call["model"] == "exact-registered-wire"
                && request_contains(call, "Old assistant detail")
                && !request_contains(call, "Summarize the following conversation segment:")));
        assert!(checkpoint.is_null(), "{checkpoint}");
        let marker = read_marker();
        assert_eq!(marker["version"], 1);
        assert_eq!(
            marker["value"]["requestId"],
            scheduled_request.as_deref().unwrap()
        );
        return;
    }
    assert!(
        !checkpoint.is_null(),
        "the settled Turn should install the compressed view"
    );
    assert_eq!(checkpoint["turns"][0][0], pair["turn"]["turnId"]);
    assert!(request_contains(&checkpoint, "Condensed owner history"));
    if let Some(id) = scheduled_request.as_deref() {
        assert_eq!(checkpoint["scheduledRequestId"], id);
        let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
        if let Some((arrival, release)) = interrupted_retirement {
            let command = arrival
                .recv_timeout(HTTP_RESPONSE_TIMEOUT)
                .unwrap()
                .unwrap();
            assert!(!command.is_empty());
            let marker = read_marker();
            assert_eq!(marker["value"]["requestId"], id);
            assert_eq!(marker["value"]["claim"]["attemptId"], attempt);
            assert!(authority
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|(operation, payload)| {
                    operation == "record.delete"
                        && payload["namespace"] == marker_selector["namespace"]
                        && payload["key"] == marker_selector["key"]
                        && payload["expected_version"] == marker["version"]
                        && payload["expected_value"] == marker["value"]
                }));
            let query =
                json!({"user_id":owner,"task_id":format!("conversation-attempt:{attempt}")});
            loop {
                let job = client
                    .query("worker_job.get", query.as_object(), None, None)
                    .unwrap();
                if job["status"] == "succeeded" {
                    break;
                }
                assert!(Instant::now() < deadline, "Worker has not finished: {job}");
                thread::sleep(Duration::from_millis(20));
            }
            // End the process before the interrupted transport can retry its
            // exact deletion. The next reply starts with a durable view.
            worker.child.kill().unwrap();
            worker.child.wait().unwrap();
            release.send(()).unwrap();
            assert_eq!(read_marker(), marker);
        } else {
            while !read_marker().is_null() {
                assert!(
                    Instant::now() < deadline,
                    "scheduled marker retained: {}",
                    read_marker()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    let canonical = client
        .query(
            "turn.get",
            json!({
                "user_id":owner,"conversation_id":CONVERSATION,"turn_id":"prior-0",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(canonical["projection"]["content"]
        .as_str()
        .unwrap()
        .contains("Prior owner history sentinel"));

    drop(worker);
    let next = post(
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        json!({
            "commandId":"cold-working-view-reply","parentTurnId":pair["turn"]["turnId"],
            "message":"Follow up after restart.",
            "config":{"model":model,"maxTokens":200},
        }),
    );
    let next_attempt = next["data"]["attempt"]["attemptId"].as_str().unwrap();
    worker = spawn();
    wait_for_resident_ready(&mut worker, &state, &log_path);
    wait_for_resident_attempt(&client, next_attempt, &mut worker, &log_path);
    if drop_retirement {
        assert!(read_marker().is_null());
    }
    serving.join().unwrap();
    let calls: Vec<_> = requests.try_iter().collect();
    let observed = if schedule_during_wire {
        assert_eq!(calls.len(), 4);
        assert!(request_contains(&calls[0], "Old assistant detail"));
        assert!(!request_contains(
            &calls[0],
            "Summarize the following conversation segment:"
        ));
        assert!(calls
            .iter()
            .all(|call| !request_contains(call, "Discard the incomplete reply")));
        &calls[1..]
    } else {
        calls.as_slice()
    };
    let model_messages: Vec<_> = observed.iter().map(|call| &call["messages"]).collect();
    assert!(
        request_contains(&observed[0], "Prior owner history sentinel"),
        "{model_messages:?}"
    );
    assert_eq!(
        observed.len(),
        3,
        "expected the summary and the verified replies: {model_messages:?}"
    );
    assert!(request_contains(
        &observed[0],
        "Summarize the following conversation segment:"
    ));
    assert!(request_contains(&observed[1], "Condensed owner history"));
    assert!(request_contains(&observed[2], "Condensed owner history"));
    assert!(request_contains(&observed[2], ordinary_reply));
    assert!(request_contains(&observed[2], "Follow up after restart."));
    assert!(observed
        .iter()
        .all(|request| request["model"] == "exact-registered-wire"));
    assert!(observed[0]["tools"].as_array().is_none_or(Vec::is_empty));
    assert!(request_contains(&observed[2], "<retained_user_messages>"));
    assert!(request_contains(
        &observed[2],
        "Prior owner history sentinel"
    ));
    assert!(!request_contains(&observed[2], "Old assistant detail"));
}

fn request_contains(payload: &Value, text: &str) -> bool {
    payload["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains(text))
        })
    })
}
