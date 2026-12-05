//! Manual model checks need an exact payer and live poll Worker before billing.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_execution_host::direct_billing::{DirectRequestBilling, DirectRequestRecovery};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_timer_model_check_pins_the_same_active_payer() {
    exercise(true);
}

#[test]
fn tofudb_timer_model_check_pins_the_same_active_payer() {
    exercise(false);
}

fn exercise(sqlite: bool) {
    let root = scratch("native-timer-model-payer");
    let owner = 2;
    let token = "tofu_live_timer_model_payer_fixture";
    let wallet = "timer-poll-wallet";
    let foreign = "foreign-poll-wallet";
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| {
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
        .or(native.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
               "port":authority.port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1})
    };
    let client = if sqlite {
        let file = root.join("payer-connection.json");
        std::fs::write(&file, connection.to_string()).unwrap();
        tofu_front_host::storage_auth::open_storage_client(&file, owner).unwrap()
    } else {
        let config = ClientConfig::new(
            "127.0.0.1",
            authority.port,
            TOKEN.as_bytes(),
            owner,
            Some(1),
        );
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
    let catalog = json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"local","name":"Local"}],
        "models":[{"creator_id":"local","model_id":"timer-poll","display_name":"Timer","capabilities":["text"],"context_window":16384}],
        "providers":[{"provider_id":"ollama","name":"Ollama","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"local","provider_id":"ollama","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"local","provider_access_id":"local","base_url":"http://localhost:1/v1","protocol":"local_serve","priority":1,"enabled":true}],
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
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", owner.to_string())
            .env("TOFU_RELAY_BILLING", "true");
    });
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
    for (timer, entered) in [
        ("attempted-model-poll", true),
        ("unstarted-model-poll", false),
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
        let transport = |action: &str, invocation: &str| {
            command(
                "timer.update",
                json!({
                    "timer_id":timer,"user_id":owner,"model_transport":{"action":action,"evaluation":evaluation},
                }),
                &format!("{invocation}:{timer}"),
            )
        };
        let after_hold = balance();
        if entered {
            assert_eq!(transport("begin", "enter").unwrap()["outcome"], "entered");
            assert_eq!(
                transport("begin", "enter-again").unwrap()["outcome"],
                "already_entered"
            );
        }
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
        let settled = transport("cancel_unstarted", "cancel-transport").unwrap();
        let billing = DirectRequestBilling::new(&client, owner, wallet, &request, held);
        if entered {
            assert_eq!(settled["outcome"], "pending_usage");
            assert_eq!(
                billing.recover().unwrap(),
                DirectRequestRecovery::PendingUsage
            );
            assert_eq!(balance(), after_hold);
        } else {
            assert_eq!(settled["outcome"], "cancelled_unstarted");
            assert_eq!(
                transport("cancel_unstarted", "cancel-transport").unwrap(),
                settled
            );
            assert!(transport("begin", "enter-after-cancel").is_err());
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
    }
}
