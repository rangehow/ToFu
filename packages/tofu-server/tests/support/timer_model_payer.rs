//! Manual model checks need an exact payer and live poll Worker before billing.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, io::BufRead};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ProviderRequest,
    provider_routing::{ResolvedProviderRoute, RouteLookup, StorageProviderResolver},
    provider_wire::{
        Http1LoopbackTransport, ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
    },
    types::{Message as ProviderMessage, ProviderOutcome, Role},
};
use tofu_server::execution_host::direct_billing::{DirectRequestBilling, DirectRequestRecovery};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_timer_model_check_pins_the_same_active_payer() {
    exercise(true, false, false);
}

#[test]
fn tofudb_timer_model_check_pins_the_same_active_payer() {
    exercise(false, false, false);
}

#[test]
fn sqlite_paid_timer_check_publishes_verified_provider_result_over_http() {
    exercise(true, true, false);
}

#[test]
fn tofudb_paid_timer_check_publishes_verified_provider_result_over_http() {
    exercise(false, true, false);
}

#[test]
fn sqlite_paid_timer_recovers_expired_observation_over_http() {
    exercise(true, true, true);
}

#[cfg(target_os = "linux")]
#[test]
fn native_daemon_paid_timer_recovers_expired_observation_over_http() {
    exercise(false, true, true);
}

fn exercise(sqlite: bool, public_check: bool, recover_expired: bool) {
    let root = scratch("native-timer-model-payer");
    let owner = 2;
    let token = "tofu_live_timer_model_payer_fixture";
    let wallet = "timer-poll-wallet";
    let foreign = "foreign-poll-wallet";
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    #[cfg(target_os = "linux")]
    let native_daemon =
        (!sqlite && recover_expired).then(|| start_native_authority_for_owner(&root, owner, false));
    #[cfg(not(target_os = "linux"))]
    let native_daemon: Option<NativeAuthority> = None;
    let native = (!sqlite && native_daemon.is_none()).then(|| {
        authority_with_owner(
            Some(Arc::new(Mutex::new(
                AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
            ))),
            owner,
        )
    });
    let authority = sidecar
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(native.as_ref());
    let port = authority
        .map(|authority| authority.port)
        .or_else(|| native_daemon.as_ref().map(|daemon| daemon.address.port()))
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
               "port":port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":port,"token":TOKEN,"tenantId":1})
    };
    let client = if sqlite {
        let file = root.join("payer-connection.json");
        std::fs::write(&file, connection.to_string()).unwrap();
        tofu_front_host::storage_auth::open_storage_client(&file, owner).unwrap()
    } else {
        let config = ClientConfig::new("127.0.0.1", port, TOKEN.as_bytes(), owner, Some(1));
        let client = Arc::new(StorageV2Client::new(config).unwrap());
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    };
    let command =
        |op: &str, body: Value, id: &str| client.command(op, body.as_object(), Some(id), None);
    let seed = |op: &str, body: Value, id: &str| {
        if let Some(sidecar) = &sidecar {
            sidecar.seed(op, body, id)
        } else {
            command(op, body, id).unwrap()
        }
    };
    let query = |op: &str, body: Value| client.query(op, body.as_object(), None, None).unwrap();
    for (account, expected) in [(wallet, owner), (foreign, owner + 1)] {
        let result = seed(
            "tenant.user.create",
            json!({
                "user_id":account,"email":format!("{account}@example.test"),
                "password_hash":"fixture","display_name":account,"role":"user","created_at":100,
            }),
            account,
        );
        assert_eq!(result["owner_user_id"], expected);
    }
    let provider_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", provider_listener.local_addr().unwrap());
    let catalog = json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"local","name":"Local"}],
        "models":[{"creator_id":"local","model_id":"timer-poll","display_name":"Timer","capabilities":["text"],"context_window":16384}],
        "providers":[{"provider_id":"ollama","name":"Ollama","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"local","provider_id":"ollama","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"local","provider_access_id":"local","base_url":base_url,"protocol":"local_serve","priority":1,"enabled":true}],
        "credentials":[{"credential_id":"local","provider_access_id":"local","kind":"local_identity","enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],"models":[{"creator_id":"local","model_id":"timer-poll"}]},"quota_policy":{}}],
        "offerings":[{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed","model":{"creator_id":"local","model_id":"timer-poll"},"capabilities":["text"],"context_window":16384,"enabled":true,"stale":false,"priority":1,
            "actual_pricing":{"currency":"USD","unit":"per_million_tokens","input":1,"output":0,"cache_read":0,"cache_write":0}}],
        "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local","wire_model_id":"timer-wire","priority":1,"max_output_tokens":2048,"identity_confidence":"high","probe_status":"passed"}],
        "revocation_history":[]
    });
    seed(
        "model_routing.commit",
        json!({
            "owner_user_id":owner,"tenant_id":"","expected_revision":0,"document":catalog,
            "updated_at":11.0,
        }),
        "timer-price-fixture",
    );
    seed(
        "credential.create",
        json!({
            "owner_user_id":owner,"tenant_id":"","credential_id":"timer-payer-fixture","account_user_id":wallet,
            "name":"Timer fixture","prefix":"tofu_live_","secret_hash":format!("{:x}",Sha256::digest(token)),
            "scopes":["admin"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        }),
        "timer-payer-credential",
    );
    seed(
        "timer.create",
        json!({
            "timer_id":"model-only","user_id":owner,"conv_id":"model-check-conversation",
            "condition_kind":"llm","check_instruction":"Require positive readiness evidence.",
            "continuation_message":"Continue when the condition is ready",
            "created_at":"2026-12-04T09:00:00Z",
        }),
        "model-only-timer",
    );
    if public_check {
        seed(
            "conversation.create",
            json!({
            "conv_id":"model-check-conversation","user_id":owner,
            "settings":{"model":"local/timer-poll","modelRef":{"creator_id":"local","model_id":"timer-poll"}},
            }),
            "model-check-conversation",
        );
        for id in ["model-unknown-usage", "model-cancelled"] {
            seed(
                "timer.create",
                json!({
                    "timer_id":id,"user_id":owner,"conv_id":"model-check-conversation",
                    "condition_kind":"llm","check_instruction":"Require positive readiness evidence.",
                    "continuation_message":"Continue when the condition is ready.",
                }),
                id,
            );
        }
        let config = root.join("data/config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("pricing.json"), r#"{"default_margin":0.2}"#).unwrap();
    }
    let start_api = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFUDB_OWNER_ID", owner.to_string())
                .env("TOFU_RELAY_BILLING", "true");
        })
    };
    let mut server = start_api();
    if recover_expired {
        std::fs::write(root.join("data/config/server_config.json"), "{}").unwrap();
        seed(
            "billing.wallet.apply",
            json!({
                "user_id":wallet,"kind":"topup","amount_micro":100_000,"ref_type":"test",
                "ref_id":"replay-paid-timer-credit","ledger_id":"replay-paid-timer-credit",
            }),
            "replay-paid-timer-credit",
        );
        let prepare = |timer: &str| {
            let task = format!("timer-poll:{owner}:0:{timer}");
            let request = format!("timer-model-check:{owner}:0:{timer}");
            let worker = format!("timer-check:recovery-fixture:{timer}");
            let payer = json!({
                "wallet":wallet,"request_id":request,"price":{
                    "revision":1,"offering":"local","deployment":"local","model":"timer-poll",
                    "provider":"ollama","tenant_label":"","output_tokens":128,"margin":0.2,
                },
            });
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            command("worker_job.enqueue", json!({
            "task_id":task,"task_kind":"timer-poll","user_id":owner,"idempotency_key":task,"now_ms":now,
            "payload":{"timerId":timer,"pollCount":0,"payer":payer},
        }), &format!("replay-enqueue:{timer}")).unwrap();
            let claim = command("worker_job.claim_next", json!({
            "worker_id":worker,"user_id":owner,"task_kinds":["timer-poll"],"now_ms":now,"lease_ms":10_000,
        }), &format!("replay-claim:{timer}")).unwrap();
            assert_eq!(claim["taskId"], task);
            let fence = claim["fencingToken"].as_u64().unwrap();
            let evaluation = json!({"poll_count":0,"payer":payer,"worker_claim":{"worker_id":worker,"fencing_token":fence}});
            let reserved = command(
                "timer.update",
                json!({
                    "timer_id":timer,"user_id":owner,"evaluation":evaluation,
                }),
                &format!("replay-hold:{timer}"),
            )
            .unwrap();
            assert_eq!(reserved["outcome"], "admitted");
            let step = |action: &str, observation: Option<Value>| {
                let mut body = json!({"action":action,"evaluation":evaluation});
                if let Some(observation) = observation {
                    body["observation"] = observation;
                }
                command(
                    "timer.update",
                    json!({"timer_id":timer,"user_id":owner,"model_transport":body}),
                    &format!("{action}:{timer}"),
                )
                .unwrap()
            };
            assert_eq!(step("begin", None)["outcome"], "entered");
            let route = StorageProviderResolver::for_storage_client(
                client.clone(),
                root.join("data/config"),
            )
            .resolve(&RouteLookup::for_model(owner, "local/timer-poll"))
            .unwrap();
            let observed = read_provider_response(
                provider_listener.try_clone().unwrap(),
                route,
                128,
                json!({"prompt_tokens":10,"completion_tokens":2}),
                json!({"ready":true,"reason":"Original metered result"}),
            );
            assert_eq!(step("observe", Some(observed))["outcome"], "observed");
            (task, request, worker, fence, now)
        };
        let (task, request, worker, fence, now) = prepare("model-only");
        let (cancel_task, cancel_request, cancel_worker, cancel_fence, cancel_now) =
            prepare("model-cancelled");
        let (replaced_task, replaced_request, replaced_worker, replaced_fence, replaced_now) =
            prepare("model-unknown-usage");
        let mut new_catalog = catalog.clone();
        new_catalog["revision"] = json!(2);
        new_catalog["offerings"][0]["actual_pricing"]["input"] = json!(100);
        seed(
            "model_routing.commit",
            json!({
                "owner_user_id":owner,"tenant_id":"","expected_revision":1,"document":new_catalog,"updated_at":12.0,
            }),
            "replay-reprice",
        );
        drop(server);
        let expiry = Instant::now() + Duration::from_secs(15);
        for (task, worker, fence, now) in [
            (&task, &worker, fence, now),
            (&cancel_task, &cancel_worker, cancel_fence, cancel_now),
            (
                &replaced_task,
                &replaced_worker,
                replaced_fence,
                replaced_now,
            ),
        ] {
            loop {
                let state = query(
                    "worker_job.claim_state",
                    json!({
                        "task_id":task,"user_id":owner,"worker_id":worker,"fencing_token":fence,"now_ms":now,
                    }),
                );
                if state["ok"] != true {
                    break;
                }
                assert!(
                    Instant::now() < expiry,
                    "the stored Worker lease did not expire"
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
        server = start_api();
        let check = || {
            request_with_body(
                server.address,
                "POST",
                "/api/v4/timer/model-only/check",
                Some(token),
                "{}",
            )
        };
        let replies = thread::scope(|scope| {
            let a = scope.spawn(check);
            let b = scope.spawn(check);
            [a.join().unwrap(), b.join().unwrap()]
        });
        let response = replies
            .iter()
            .find(|reply| reply.starts_with("HTTP/1.1 200"))
            .unwrap_or_else(|| panic!("No recovery response: {replies:?}"));
        let outcome = json_response(response, 200)["data"].clone();
        assert_eq!(outcome["reason"], "Original metered result");
        let execution = outcome["execution_task_id"].as_str().unwrap();
        assert!(execution.starts_with("conversation-attempt:"));
        for reply in &replies {
            if reply.starts_with("HTTP/1.1 200") {
                assert_eq!(
                    json_response(reply, 200)["data"]["execution_task_id"],
                    execution
                );
            } else {
                assert_eq!(json_response(reply, 409)["code"], "timer_inactive");
            }
        }
        assert_eq!(json_response(&check(), 409)["code"], "timer_inactive");
        let timer = query(
            "timer.get",
            json!({"timer_id":"model-only","user_id":owner}),
        );
        assert_eq!(timer["poll_count"], 1);
        assert_eq!(timer["execution_task_id"], execution);
        let entry = query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":"debit","ref_type":"task","ref_id":request,
            }),
        );
        assert_eq!(entry["amount_micro"], -12);
        let job = query("worker_job.get", json!({"task_id":task,"user_id":owner}));
        assert_eq!(job["status"], "succeeded");
        assert_eq!(job["fencingToken"], fence);
        let cancelled = request_with_body(
            server.address,
            "POST",
            "/api/v4/timer/model-cancelled/cancel",
            Some(token),
            "{}",
        );
        json_response(&cancelled, 200);
        for _ in 0..2 {
            let after_cancel = request_with_body(
                server.address,
                "POST",
                "/api/v4/timer/model-cancelled/check",
                Some(token),
                "{}",
            );
            assert_eq!(json_response(&after_cancel, 409)["code"], "timer_inactive");
        }
        let timer = query(
            "timer.get",
            json!({"timer_id":"model-cancelled","user_id":owner}),
        );
        assert_eq!(timer["status"], "cancelled");
        assert_eq!(timer["poll_count"], 0);
        assert!(timer["execution_task_id"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
        let cancelled_job = query(
            "worker_job.get",
            json!({"task_id":cancel_task,"user_id":owner}),
        );
        assert_eq!(cancelled_job["status"], "cancelled");
        assert_eq!(cancelled_job["fencingToken"], cancel_fence);
        let cancelled_debit = query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":"debit","ref_type":"task","ref_id":cancel_request,
            }),
        );
        assert_eq!(cancelled_debit["amount_micro"], -12);
        let replacement = command(
            "worker_job.claim_next",
            json!({
                "worker_id":"timer-check:replacement-worker","user_id":owner,"task_kinds":["timer-poll"],"now_ms":replaced_now,
            }),
            "reclaim-observed-timer-worker",
        ).unwrap();
        assert_eq!(replacement["taskId"], replaced_task);
        assert!(replacement["fencingToken"].as_u64().unwrap() > replaced_fence);
        let reply = request_with_body(
            server.address,
            "POST",
            "/api/v4/timer/model-unknown-usage/check",
            Some(token),
            "{}",
        );
        assert_eq!(json_response(&reply, 503)["code"], "timer_usage_pending");
        let replaced_timer = query(
            "timer.get",
            json!({"timer_id":"model-unknown-usage","user_id":owner}),
        );
        assert_eq!(replaced_timer["poll_count"], 0);
        assert!(replaced_timer["execution_task_id"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
        let replaced_debit = query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":"debit","ref_type":"task","ref_id":replaced_request,
            }),
        );
        assert!(replaced_debit.is_null());
        let retained = query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":"reserve","ref_type":"reserve","ref_id":replaced_request,
            }),
        )["amount_micro"]
            .as_i64()
            .unwrap();
        assert!(retained < 0);
        let balance = query("billing.wallet.get", json!({"user_id":wallet}));
        assert_eq!(balance["balance_micro"], 100_000 - 24 + retained);
        assert_eq!(
            provider_listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        return;
    }
    if public_check {
        let check_at = |timer: &str| {
            request_with_body(
                server.address,
                "POST",
                &format!("/api/v4/timer/{timer}/check"),
                Some(token),
                "{}",
            )
        };
        let charge = |timer: &str, poll: u64| {
            query(
                "billing.ledger.find",
                json!({
                    "user_id":wallet,"kind":"debit","ref_type":"task",
                    "ref_id":format!("timer-model-check:{owner}:{poll}:{timer}"),
                }),
            )
        };
        let worker = |timer: &str, poll: u64| {
            query(
                "worker_job.get",
                json!({
                    "user_id":owner,"task_id":format!("timer-poll:{owner}:{poll}:{timer}"),
                }),
            )
        };
        let timer_state =
            |timer: &str| query("timer.get", json!({"timer_id":timer,"user_id":owner}));
        let listen = || provider_listener.try_clone().unwrap();
        assert_eq!(
            json_response(&check_at("model-only"), 503)["code"],
            "timer_readiness_unavailable",
        );
        assert!(worker("model-only", 0).is_null());
        std::fs::write(root.join("data/config/server_config.json"), "{}").unwrap();
        assert_eq!(
            json_response(&check_at("model-only"), 402)["code"],
            "insufficient_funds"
        );
        assert!(worker("model-only", 0).is_null());
        provider_listener.set_nonblocking(true).unwrap();
        assert_eq!(
            provider_listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        seed(
            "billing.wallet.apply",
            json!({
                "user_id":wallet,"kind":"topup","amount_micro":100_000,"ref_type":"test",
                "ref_id":"public-paid-timer-credit","ledger_id":"public-paid-timer-credit",
            }),
            "public-paid-timer-credit",
        );

        let listener = provider_listener.try_clone().unwrap();
        let endpoint = thread::spawn(move || {
            serve_model_response(
                listener,
                json!({"prompt_tokens":10,"completion_tokens":2}),
                json!({"ready":false,"reason":"Condition is still waiting"}),
                None,
            );
        });
        let reply = request_with_body(
            server.address,
            "POST",
            "/api/v4/timer/model-only/check",
            Some(token),
            "{}",
        );
        if !reply.starts_with("HTTP/1.1 200") {
            let phases = authority
                .unwrap()
                .seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(op, _)| op == "timer.update")
                .map(|(_, payload)| {
                    payload["model_transport"]["action"]
                        .as_str()
                        .unwrap_or("admit")
                        .to_owned()
                })
                .collect::<Vec<_>>();
            eprintln!("Timer fixture observed phases: {phases:?}");
        }
        endpoint.join().unwrap();
        let result = json_response(&reply, 200)["data"].clone();
        assert_eq!(result["decision"], "wait");
        assert_eq!(result["reason"], "Condition is still waiting");
        let payload = json!({"timer_id":"model-only","user_id":owner});
        let saved = query("timer.get", payload.clone());
        assert_eq!(saved["poll_count"], 1);
        let log = query("timer.poll.log", payload);
        assert_eq!(log.as_array().unwrap().len(), 1);
        assert_eq!(log[0]["decision"], "wait");
        let debit = query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":"debit","ref_type":"task","ref_id":"timer-model-check:2:0:model-only",
            }),
        );
        assert_eq!(debit["amount_micro"], -12);
        assert_eq!(worker("model-only", 0)["status"], "succeeded");
        let listener = listen();
        let endpoint = thread::spawn(move || {
            serve_model_response(
                listener,
                json!({"prompt_tokens":10,"completion_tokens":2}),
                json!({"ready":true,"reason":"Condition is ready"}),
                None,
            )
        });
        let ready = json_response(&check_at("model-only"), 200)["data"].clone();
        endpoint.join().unwrap();
        assert_eq!(ready["decision"], "ready");
        assert!(ready["execution_task_id"]
            .as_str()
            .unwrap()
            .starts_with("conversation-attempt:"));
        assert_eq!(timer_state("model-only")["poll_count"], 2);
        assert_eq!(worker("model-only", 1)["status"], "succeeded");
        assert_eq!(charge("model-only", 1)["amount_micro"], -12);
        json_response(&check_at("model-only"), 409);

        let listener = listen();
        let endpoint = thread::spawn(move || {
            serve_model_response(
                listener,
                Value::Null,
                json!({"ready":true,"reason":"No metering evidence"}),
                None,
            )
        });
        assert_eq!(
            json_response(&check_at("model-unknown-usage"), 503)["code"],
            "timer_usage_pending"
        );
        endpoint.join().unwrap();
        assert_eq!(
            json_response(&check_at("model-unknown-usage"), 503)["code"],
            "timer_usage_pending"
        );
        assert!(charge("model-unknown-usage", 0).is_null());
        let unknown_ledger = |kind: &str| {
            query(
                "billing.ledger.find",
                json!({
                    "user_id":wallet,"kind":kind,"ref_type":"reserve","ref_id":"timer-model-check:2:0:model-unknown-usage",
                }),
            )
        };
        assert!(unknown_ledger("reserve")["amount_micro"].as_i64().unwrap() < 0);
        assert!(unknown_ledger("reserve_release").is_null());
        assert_eq!(timer_state("model-unknown-usage")["poll_count"], 0);
        assert_eq!(
            provider_listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        let listener = listen();
        let (arrived, request_arrived) = mpsc::channel();
        let (release, finish) = mpsc::channel();
        let endpoint = thread::spawn(move || {
            serve_model_response(
                listener,
                json!({"prompt_tokens":10,"completion_tokens":2}),
                json!({"ready":true,"reason":"Too late after cancellation"}),
                Some((arrived, finish)),
            )
        });
        let address = server.address;
        let checking = thread::spawn(move || {
            request_with_body(
                address,
                "POST",
                "/api/v4/timer/model-cancelled/check",
                Some(token),
                "{}",
            )
        });
        request_arrived.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        let cancel = request_with_body(
            server.address,
            "POST",
            "/api/v4/timer/model-cancelled/cancel",
            Some(token),
            "{}",
        );
        json_response(&cancel, 200);
        release.send(()).unwrap();
        assert_eq!(
            json_response(&checking.join().unwrap(), 409)["code"],
            "timer_inactive"
        );
        endpoint.join().unwrap();
        let cancelled = timer_state("model-cancelled");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["poll_count"], 0);
        assert!(cancelled["execution_task_id"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
        assert_eq!(worker("model-cancelled", 0)["status"], "cancelled");
        assert_eq!(charge("model-cancelled", 0)["amount_micro"], -12);
        return;
    }
    let check = request_with_body(
        server.address,
        "POST",
        "/api/v4/timer/model-only/check",
        Some(token),
        "{}",
    );
    assert_eq!(
        json_response(&check, 503)["code"],
        "timer_readiness_unavailable"
    );
    let task = "timer-poll:2:0:model-only";
    let request = "timer-model-check:2:0:model-only";
    let price = json!({
        "revision":1,"offering":"local","deployment":"local","model":"timer-poll",
        "provider":"ollama","tenant_label":"","output_tokens":128,"margin":0.2,
    });
    let payer = json!({"wallet":wallet,"request_id":request,"price":price});
    let state = || query("worker_job.get", json!({"user_id":owner,"task_id":task}));
    assert!(state().is_null());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    command(
        "worker_job.enqueue",
        json!({
            "task_id":task,"task_kind":"timer-poll","user_id":owner,"idempotency_key":task,
            "now_ms":now,"payload":{"timerId":"model-only","pollCount":0,"payer":payer},
        }),
        "model-check-job",
    )
    .unwrap();
    let claim = |worker: &str| {
        let job = command(
            "worker_job.claim_next",
            json!({
                "user_id":owner,"worker_id":worker,"now_ms":now,"task_kinds":["timer-poll"],
            }),
            worker,
        )
        .unwrap();
        assert_eq!(job["taskId"], task);
        job["fencingToken"].as_u64().unwrap()
    };
    let first = claim("earlier-worker");
    command(
        "worker_job.defer",
        json!({
            "task_id":task,"worker_id":"earlier-worker","fencing_token":first,"now_ms":now,
            "available_at_ms":now,"replay_cursor":0,"observed_cancel_sequence":0,
        }),
        "hand-off-before-entry",
    )
    .unwrap();
    let fence = claim("current-worker");
    assert!(fence > first);
    let admit = |worker: &str, fence| {
        json!({
            "user_id":owner,"timer_id":"model-only",
            "evaluation":{"poll_count":0,"worker_claim":{"worker_id":worker,"fencing_token":fence}},
        })
    };
    let unbound = command(
        "timer.update",
        admit("current-worker", fence),
        "missing-payer",
    );
    assert!(!unbound.is_ok_and(|outcome| outcome["outcome"] == "admitted"));
    let mut bound = admit("current-worker", fence);
    bound["evaluation"]["payer"] = payer;
    let mut wrong = bound.clone();
    wrong["evaluation"]["payer"]["wallet"] = json!(foreign);
    assert!(command("timer.update", wrong, "wrong-account").is_err());
    let mut wrong = bound.clone();
    wrong["evaluation"]["payer"]["request_id"] = json!("unrelated-payment");
    assert!(command("timer.update", wrong, "wrong-request").is_err());
    let mut wrong = bound.clone();
    wrong["evaluation"]["worker_claim"] =
        admit("earlier-worker", first)["evaluation"]["worker_claim"].clone();
    assert!(command("timer.update", wrong, "stale-worker").is_err());
    let mut wrong = bound.clone();
    wrong["user_id"] = json!(owner + 1);
    assert!(command("timer.update", wrong, "wrong-owner").is_err());
    let account_status = |status, command| {
        seed(
            "tenant.user.set_status",
            json!({
                "user_id":wallet,"status":status,
            }),
            command,
        )
    };
    assert_eq!(
        account_status("suspended", "suspend-payer")["status"],
        "suspended"
    );
    assert!(command("timer.update", bound.clone(), "suspended-payer").is_err());
    assert_eq!(
        account_status("active", "restore-payer")["status"],
        "active"
    );
    assert_eq!(state()["replayCursor"], 0);
    let declined = command("timer.update", bound.clone(), "insufficient-timer-wallet").unwrap();
    assert_eq!(declined["outcome"], "insufficient_funds");
    assert_eq!(state()["replayCursor"], 0);
    let held = 19_661;
    let balance = || {
        query("billing.wallet.get", json!({"user_id":wallet}))["balance_micro"]
            .as_i64()
            .unwrap()
    };
    let ledger = |kind, reference_type| {
        query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":kind,"ref_type":reference_type,"ref_id":request,
            }),
        )
    };
    assert!(ledger("reserve", "reserve").is_null());
    assert!(ledger("request_admission", "reserve").is_null());
    let credit = seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":held * 2,"ref_type":"test",
            "ref_id":"timer-credit","note":"Local timer fixture funding","ledger_id":"timer-credit",
        }),
        "timer-wallet-credit",
    );
    assert_eq!(credit["applied"], true);
    let attempts = ["exact-paid-admission", "concurrent-paid-admission"];
    let outcomes = thread::scope(|scope| {
        let first = scope.spawn(|| command("timer.update", bound.clone(), attempts[0]).unwrap());
        let second = scope.spawn(|| command("timer.update", bound.clone(), attempts[1]).unwrap());
        [first.join().unwrap(), second.join().unwrap()]
    });
    let winner = outcomes
        .iter()
        .position(|row| row["outcome"] == "admitted")
        .unwrap();
    let ready = &outcomes[winner];
    assert_eq!(outcomes[1 - winner]["outcome"], "already_admitted");
    assert_eq!(ready["outcome"], "admitted");
    assert_eq!(ready["held_micro"], held);
    assert_eq!(
        command("timer.update", bound.clone(), attempts[winner]).unwrap(),
        *ready
    );
    assert_eq!(
        command("timer.update", bound.clone(), "duplicate-paid-admission").unwrap()["outcome"],
        "already_admitted"
    );
    assert_eq!(state()["replayCursor"], fence);
    assert_eq!(balance(), held);
    assert_eq!(ledger("reserve", "reserve")["amount_micro"], -held);
    let billing = DirectRequestBilling::new(&client, owner, wallet, request, held);
    for _ in 0..2 {
        assert_eq!(
            billing.recover().unwrap(),
            DirectRequestRecovery::PendingUsage
        );
    }
    for (kind, reference) in [
        ("request_invoice", "reserve"),
        ("debit", "task"),
        ("reserve_release", "reserve"),
    ] {
        assert!(ledger(kind, reference).is_null());
    }
    let arbitrary_settlement = command(
        "billing.wallet.settle",
        json!({
            "user_id":wallet,"ref_id":request,"reserved_micro":held,"actual_micro":0,
            "release_id":"unsafe-timer-release","debit_id":"unsafe-timer-debit",
        }),
        "unproved-timer-release",
    );
    assert!(arbitrary_settlement.is_err());
    assert!(command("billing.wallet.apply", json!({
        "user_id":wallet,"kind":"request_invoice","amount_micro":0,"ref_type":"reserve",
        "ref_id":request,"note":"Fixture has no provider usage","ledger_id":"fake-timer-invoice",
    }), "unproved-timer-invoice").is_err());
    assert_eq!(balance(), held);
    let result = command(
        "timer.poll.commit",
        json!({
            "timer_id":"model-only","user_id":owner,"poll_id":"model-only.p1","poll_time":"2026-12-04T09:00:00Z",
            "decision":"ready","evaluation":bound["evaluation"],
        }),
        "unproven-paid-result",
    );
    assert!(result.is_err());
    command(
        "worker_job.defer",
        json!({
            "task_id":task,"worker_id":"current-worker","fencing_token":fence,"now_ms":now,
            "available_at_ms":now,"replay_cursor":fence,"observed_cancel_sequence":0,
        }),
        "ambiguous-evaluation-handoff",
    )
    .unwrap();
    let successor = claim("later-worker");
    assert!(successor > fence);
    let mut later = admit("later-worker", successor);
    later["evaluation"]["payer"] = bound["evaluation"]["payer"].clone();
    assert_eq!(
        command("timer.update", later, "later-paid-admission").unwrap()["outcome"],
        "already_admitted"
    );
    assert_eq!(state()["replayCursor"], fence);
    assert_eq!(
        query(
            "timer.get",
            json!({"timer_id":"model-only","user_id":owner})
        )["poll_count"],
        0
    );

    // A collision on the second ledger entry forces the transaction to roll
    // back after the reserve path has already updated the wallet.
    let failing_timer = "payment-write-failure";
    let failing_task = format!("timer-poll:{owner}:0:{failing_timer}");
    let failing_request = format!("timer-model-check:{owner}:0:{failing_timer}");
    seed(
        "timer.create",
        json!({
            "timer_id":failing_timer,"user_id":owner,"conv_id":"model-check-conversation",
            "condition_kind":"llm","check_instruction":"Observe the fixture.",
            "continuation_message":"Never deliver an uncommitted poll",
        }),
        "failure-timer",
    );
    let mut failing_payer = bound["evaluation"]["payer"].clone();
    failing_payer["request_id"] = json!(failing_request);
    seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":1,"ref_type":"test",
            "ref_id":"timer-wallet-collision","note":"Second wallet entry collision",
            "ledger_id":format!("{failing_request}:admit"),
        }),
        "timer-wallet-collision",
    );
    command(
        "worker_job.enqueue",
        json!({
            "task_id":failing_task,"task_kind":"timer-poll","user_id":owner,
            "idempotency_key":failing_task,"now_ms":now,
            "payload":{"timerId":failing_timer,"pollCount":0,"payer":failing_payer},
        }),
        "enqueue-failure-timer",
    )
    .unwrap();
    let failing_job = command(
        "worker_job.claim_next",
        json!({
            "user_id":owner,"worker_id":"failure-worker","now_ms":now,"task_kinds":["timer-poll"],
        }),
        "claim-failure-timer",
    )
    .unwrap();
    assert_eq!(failing_job["taskId"], failing_task);
    let failing_evaluation = json!({
        "poll_count":0,"payer":failing_payer,
        "worker_claim":{"worker_id":"failure-worker","fencing_token":failing_job["fencingToken"]},
    });
    let before_failure = balance();
    assert!(before_failure >= held);
    let failed = command(
        "timer.update",
        json!({
            "timer_id":failing_timer,"user_id":owner,"evaluation":failing_evaluation,
        }),
        "reserve-before-admission-failure",
    );
    assert!(failed.is_err());
    assert_eq!(balance(), before_failure);
    for kind in ["reserve", "request_admission"] {
        assert!(query(
            "billing.ledger.find",
            json!({
                "user_id":wallet,"kind":kind,"ref_type":"reserve","ref_id":failing_request,
            })
        )
        .is_null());
    }
    assert_eq!(
        query(
            "worker_job.get",
            json!({"task_id":failing_task,"user_id":owner})
        )["replayCursor"],
        0
    );

    seed(
        "billing.wallet.apply",
        json!({
            "user_id":wallet,"kind":"topup","amount_micro":held * 2,"ref_type":"test",
            "ref_id":"transport-fixture-credit","note":"Local fixture funding","ledger_id":"transport-fixture-credit",
        }),
        "transport-fixture-credit",
    );
    for (timer, provider_usage) in [
        ("attempted-model-poll", Some(json!(null))),
        ("unstarted-model-poll", None),
        (
            "complete-model-poll",
            Some(json!({"prompt_tokens":10,"completion_tokens":2})),
        ),
    ] {
        let task = format!("timer-poll:{owner}:0:{timer}");
        let request = format!("timer-model-check:{owner}:0:{timer}");
        let worker = format!("worker:{timer}");
        let mut payer = bound["evaluation"]["payer"].clone();
        payer["request_id"] = json!(request);
        seed(
            "timer.create",
            json!({
                "timer_id":timer,"user_id":owner,"conv_id":"model-check-conversation",
                "condition_kind":"llm","check_instruction":"Observe the fixture.",
                "continuation_message":"Never continue on unknown usage.",
            }),
            &format!("create:{timer}"),
        );
        command(
            "worker_job.enqueue",
            json!({
                "task_id":task,"task_kind":"timer-poll","user_id":owner,
                "idempotency_key":task,"now_ms":now,
                "payload":{"timerId":timer,"pollCount":0,"payer":payer},
            }),
            &format!("enqueue:{timer}"),
        )
        .unwrap();
        let claimed = command(
            "worker_job.claim_next",
            json!({
                "user_id":owner,"worker_id":worker,"now_ms":now,"task_kinds":["timer-poll"],
            }),
            &format!("claim:{timer}"),
        )
        .unwrap();
        assert_eq!(claimed["taskId"], task);
        let evaluation = json!({
            "poll_count":0,"payer":payer,
            "worker_claim":{"worker_id":worker,"fencing_token":claimed["fencingToken"]},
        });
        let paid = command(
            "timer.update",
            json!({
                "timer_id":timer,"user_id":owner,"evaluation":evaluation,
            }),
            &format!("reserve:{timer}"),
        )
        .unwrap();
        assert_eq!(paid["held_micro"], held);
        let operation = |action: &str, evidence: Option<&Value>, evaluation: &Value| {
            let mut transport = json!({"action":action,"evaluation":evaluation});
            if let Some(evidence) = evidence {
                transport["observation"] = evidence.clone();
            }
            json!({"timer_id":timer,"user_id":owner,"model_transport":transport})
        };
        let transport = |action: &str, invocation: &str, evidence: Option<&Value>| {
            command(
                "timer.update",
                operation(action, evidence, &evaluation),
                &format!("{invocation}:{timer}"),
            )
        };
        let recover = |claim: &Value| {
            client.query(
                "timer.get",
                operation("recover_observation", None, claim).as_object(),
                None,
                None,
            )
        };
        let after_hold = balance();
        assert_eq!(recover(&evaluation).unwrap()["outcome"], "no_observation");
        let response = if let Some(usage) = &provider_usage {
            assert_eq!(
                transport("begin", "enter", None).unwrap()["outcome"],
                "entered"
            );
            assert_eq!(
                transport("begin", "enter-again", None).unwrap()["outcome"],
                "already_entered"
            );
            let mut lookup = RouteLookup::for_model(owner, "local/timer-poll");
            lookup.preferred_provider_id = Some("ollama".to_owned());
            lookup.offering_id = Some("local".to_owned());
            lookup.deployment_id = Some("local".to_owned());
            let route = StorageProviderResolver::for_storage_client(
                client.clone(),
                root.join("data/config"),
            )
            .resolve(&lookup)
            .unwrap();
            assert_eq!(route.revision, 1);
            assert_eq!(route.base_url, base_url);
            assert_eq!(
                Some(route.logical_model_id.as_str()),
                payer["price"]["model"].as_str()
            );
            assert_eq!(
                Some(route.provider_id.as_str()),
                payer["price"]["provider"].as_str()
            );
            Some(read_provider_response(
                provider_listener.try_clone().unwrap(),
                route,
                payer["price"]["output_tokens"].as_u64().unwrap(),
                usage.clone(),
                json!({"ready":true}),
            ))
        } else {
            None
        };
        let cancel = request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/timer/{timer}/cancel"),
            Some(token),
            "{}",
        );
        json_response(&cancel, 200);
        assert!(command(
            "worker_job.complete",
            json!({
                "task_id":task,"user_id":owner,"worker_id":worker,
                "fencing_token":claimed["fencingToken"],"terminal_status":"cancelled","now_ms":now,
            }),
            &format!("cancel-without-transport:{timer}"),
        )
        .is_err());
        let valid_usage = provider_usage.as_ref().is_some_and(Value::is_object);
        if let Some(evidence) = &response {
            let receipt = transport("observe", "observe", Some(evidence));
            if valid_usage {
                assert_eq!(receipt.unwrap()["outcome"], "observed");
                assert_eq!(
                    transport("observe", "observe-again", Some(evidence)).unwrap()["outcome"],
                    "observed"
                );
                let mut altered = evidence.clone();
                altered["text"] = json!("different observation for same provider request");
                assert!(transport("observe", "observe-altered", Some(&altered)).is_err());
                let mut wrong_claim = evaluation.clone();
                wrong_claim["worker_claim"]["worker_id"] = json!("different-worker");
                assert!(recover(&wrong_claim).is_err());
            } else {
                assert!(receipt.is_err());
                assert_eq!(recover(&evaluation).unwrap()["outcome"], "no_observation");
            }
        }
        let settled = transport("cancel_unstarted", "cancel-transport", None).unwrap();
        let billing = DirectRequestBilling::new(&client, owner, wallet, &request, held);
        if provider_usage.is_some() {
            assert_eq!(
                settled["outcome"],
                if valid_usage {
                    "usage_recorded"
                } else {
                    "pending_usage"
                }
            );
            assert_eq!(
                billing.recover().unwrap(),
                DirectRequestRecovery::PendingUsage
            );
            assert_eq!(balance(), after_hold);
            if !valid_usage {
                assert_eq!(
                    transport("settle_observation", "settle-missing-usage", None).unwrap(),
                    json!({"outcome":"pending_usage"}),
                );
                assert_eq!(
                    billing.recover().unwrap(),
                    DirectRequestRecovery::PendingUsage
                );
                assert_eq!(balance(), after_hold);
            }
        } else {
            assert_eq!(settled["outcome"], "cancelled_unstarted");
            assert_eq!(
                transport("cancel_unstarted", "cancel-transport", None).unwrap(),
                settled
            );
            assert!(transport("begin", "enter-after-cancel", None).is_err());
            assert_eq!(
                billing.recover().unwrap(),
                DirectRequestRecovery::Settled { cost_micro: 0 }
            );
            assert_eq!(balance(), after_hold + held);
        }
        let state = query("worker_job.get", json!({"task_id":task,"user_id":owner}));
        assert_eq!(state["status"], "cancelled");
        assert_eq!(
            query("timer.get", json!({"timer_id":timer,"user_id":owner}))["poll_count"],
            0
        );
        if valid_usage {
            let mut replacement = catalog.clone();
            replacement["revision"] = json!(2);
            replacement["offerings"][0]["actual_pricing"]["input"] = json!(100);
            let changed = seed(
                "model_routing.commit",
                json!({
                    "owner_user_id":owner,"tenant_id":"","expected_revision":1,"document":replacement,
                    "updated_at":12.0,
                }),
                "change-priced-timer-offer-after-entry",
            );
            assert_eq!(changed["revision"], 2);
            drop(server);
            server = start_api();
            assert_eq!(
                recover(&evaluation).unwrap(),
                json!({"outcome":"observed","observation":response}),
            );
            let mut different_worker = evaluation.clone();
            different_worker["worker_claim"]["worker_id"] = json!("different-worker");
            assert!(command(
                "timer.update",
                operation("settle_observation", None, &different_worker),
                "settle-wrong-worker",
            )
            .is_err());
            assert_eq!(balance(), after_hold);
            let cost = json!({"outcome":"settled","cost_micro":12});
            assert_eq!(
                transport("settle_observation", "settle-complete", None).unwrap(),
                cost
            );
            assert_eq!(
                transport("settle_observation", "settle-complete", None).unwrap(),
                cost
            );
            assert_eq!(
                transport("settle_observation", "settle-replay", None).unwrap(),
                cost
            );
            let invoice = query(
                "billing.ledger.find",
                json!({
                    "user_id":wallet,"kind":"request_invoice","ref_type":"reserve","ref_id":request,
                }),
            );
            let invoice: Value = serde_json::from_str(invoice["note"].as_str().unwrap()).unwrap();
            assert_eq!(invoice["quotes"][0]["snapshot"]["rates"]["input"], 1.0);
            assert_eq!(
                invoice["quotes"][0]["usage"],
                response.as_ref().unwrap()["usage"]
            );
            assert_eq!(balance(), after_hold + held - 12);
            assert_eq!(
                billing.recover().unwrap(),
                DirectRequestRecovery::Settled { cost_micro: 12 }
            );
            let timer_state = query("timer.get", json!({"timer_id":timer,"user_id":owner}));
            assert_eq!(timer_state["status"], "cancelled");
            assert_eq!(timer_state["poll_count"], 0);
            assert!(timer_state["execution_task_id"]
                .as_str()
                .unwrap_or_default()
                .is_empty());
            assert_eq!(
                query("worker_job.get", json!({"task_id":task,"user_id":owner}))["status"],
                "cancelled"
            );
            assert_eq!(
                provider_listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            let cancelled = request_with_body(
                server.address,
                "POST",
                &format!("/api/v4/timer/{timer}/check"),
                Some(token),
                "{}",
            );
            assert_eq!(json_response(&cancelled, 409)["code"], "timer_inactive");
        }
    }
}

fn read_provider_response(
    listener: TcpListener,
    route: ResolvedProviderRoute,
    max_tokens: u64,
    usage: Value,
    readiness: Value,
) -> Value {
    let address = listener.local_addr().unwrap();
    let endpoint = thread::spawn(move || {
        serve_model_response(listener, usage, readiness, None);
    });
    let model = route.logical_model_id.clone();
    let mut target = WireEndpointTarget::from_resolved(route, max_tokens);
    target.max_tokens = max_tokens;
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(model.clone(), vec![target])]),
        transport: Http1LoopbackTransport::new(address).unwrap(),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "timer-model-receipt-fixture".into(),
        working_dir: String::new(),
        trace_id: "timer-model-observation".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let (outcome, attempts) = provider.stream_metered_chat_with_stats(
        &ProviderRequest::new(
            model,
            vec![ProviderMessage::text(Role::User, "Check readiness")],
            1,
            true,
        ),
        &CancelToken::new(),
    );
    endpoint.join().unwrap();
    assert_eq!(attempts, 1);
    match outcome {
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            usage,
            reasoning_blocks: _,
        } => {
            assert!(tool_calls.is_empty());
            // Mirror production `timer_model_check::check`: strip non-billable
            // transport diagnostics (`_dispatch`, `stream_elapsed_ms`, etc.)
            // before handing usage evidence to `TimerModelObservation`.
            json!({
                "text": text,
                "finish_reason": finish_reason,
                "usage": tofu_core_utils::cost_engine::billable_usage_evidence(&usage),
            })
        }
        outcome => panic!("Unexpected timer fixture outcome: {outcome:?}"),
    }
}

fn serve_model_response(
    listener: TcpListener,
    usage: Value,
    readiness: Value,
    pause: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    let socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                panic!("Timer model fixture did not accept a provider request: {error}")
            }
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /v1/chat/completions "));
    let mut length = None;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() != 0);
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
    reader.read_exact(&mut bytes).unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(request["model"], "timer-wire");
    assert_eq!(request["stream_options"]["include_usage"], true);
    if let Some((arrived, release)) = pause {
        arrived.send(()).unwrap();
        release.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
    }
    let chunk = json!({
        "choices":[{"index":0,"delta":{"content":readiness.to_string()},"finish_reason":"stop"}],
        "usage":usage,
    });
    let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    write!(reader.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
            stream.len()).unwrap();
}
