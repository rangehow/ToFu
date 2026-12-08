//! Exercise a published report and the owned Global Router handoff.
#![cfg(target_os = "linux")]

use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority, launch_server, read_request, send, MODEL};
use super::*;
use sha2::{Digest, Sha256};
use tofu_db::coordinator_report::{
    Publication, ReportRequest, ReportScope, WorkerClaim, ATTEMPT_SCOPE, PUBLISH_OPERATION,
};
use tofu_db::router_report_notice::{
    Delivery, Reservation, ATTEMPT_DESTINATION, DELIVER_OPERATION, JOB_KIND,
};
use tofu_storage_client::StorageV2Client;

const SOURCE: &str = "relay-project-coordinator";
const ROUTER: &str = "relay-global-router";

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn sqlite_public_report_reaches_its_bound_global_router() {
    verify(true, Probe::Passive);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_public_report_reaches_its_bound_global_router() {
    verify(false, Probe::Passive);
}

#[test]
fn sqlite_resident_persists_a_confirmed_peer_steer() {
    verify(true, Probe::CommittedSteer);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_resident_persists_a_confirmed_peer_steer() {
    verify(false, Probe::CommittedSteer);
}

#[test]
fn sqlite_report_steers_the_bound_running_router() {
    verify(true, Probe::PublishedReport);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_report_steers_the_bound_running_router() {
    verify(false, Probe::PublishedReport);
}

#[test]
fn sqlite_long_report_reaches_the_router_without_clipping() {
    verify(true, Probe::PublishedLongReport);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_long_report_reaches_the_router_without_clipping() {
    verify(false, Probe::PublishedLongReport);
}

#[test]
#[ignore = "requires TOFU_LEGACY_ROUTER_RESIDENT_BIN to name the previous resident fixture"]
fn sqlite_legacy_resident_leaves_a_long_report_pending() {
    if std::env::var_os("TOFU_LEGACY_ROUTER_RESIDENT_BIN").is_some() {
        verify(true, Probe::LegacyResident);
    }
}

#[test]
#[ignore = "requires TOFU_LEGACY_ROUTER_RESIDENT_BIN and TOFUDB_CERTIFICATION_BIN"]
fn tofudb_legacy_resident_leaves_a_long_report_pending() {
    if std::env::var_os("TOFU_LEGACY_ROUTER_RESIDENT_BIN").is_some() {
        verify(false, Probe::LegacyResident);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    Passive,
    CommittedSteer,
    PublishedReport,
    PublishedLongReport,
    LegacyResident,
}

fn verify(sqlite: bool, probe: Probe) {
    let confirm_live = probe != Probe::Passive;
    let root = scratch("coordinator-router-report-relay");
    let sqlite_authority = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = match &sqlite_authority {
        Some(sql) => {
            let connection = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
                "backend":"sqlite","protocol":"storage.v1","ownerId":1});
            let client = connect_authority(&root, &connection);
            (connection, client)
        }
        None => connect(&root, native.as_ref().unwrap()),
    };
    let seed = |op: &str, body: Value, id: &str| match &sqlite_authority {
        Some(sql) => sql.seed(op, body, id),
        None => client
            .command(op, body.as_object(), Some(id), None)
            .unwrap(),
    };
    let source_path = root.join("project");
    let router_path = root.join("data/router/1");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::create_dir_all(&router_path).unwrap();
    let source_path = source_path.canonicalize().unwrap();
    let router_path = router_path.canonicalize().unwrap();
    let project = source_path.to_str().unwrap();
    for (conversation, canonical) in [(SOURCE, project), (ROUTER, router_path.to_str().unwrap())] {
        seed(
            "conversation.create",
            json!({
                "user_id":1,"conv_id":conversation,"settings":{"projectPath":canonical},
            }),
            &format!("{conversation}-create"),
        );
        seed(
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1","user_id":1,"key":format!("1:{}", digest(canonical)),
                "value":{"user_id":1,"projectPath":canonical,"conversationId":conversation},"expected_version":0,
            }),
            &format!("{conversation}-binding"),
        );
    }
    let server = launch_server(&root, &connection, !confirm_live);
    let router = json_response(&get(server.address, "/api/v4/router"), 200);
    assert_eq!(router["data"]["conversationId"], ROUTER, "{router}");
    assert_eq!(router["data"]["availability"], "available", "{router}");
    let scope = ReportScope {
        owner: 1,
        project_path: project.into(),
        coordinator_id: SOURCE.into(),
        binding_revision: 1,
    };
    let router_scope = ReportScope {
        owner: 1,
        project_path: router_path.to_str().unwrap().into(),
        coordinator_id: ROUTER.into(),
        binding_revision: 1,
    };
    let principal = json!({"kind":"user","subject_id":"report-relay-owner","owner_user_id":1,
        "tenant_id":if sqlite { Value::Null } else { json!("1") }, "scopes":[]});
    let pair = seed(
        "turn.create_pair",
        json!({
            "user_id":1,"conversation_id":SOURCE,"command_id":"report-relay-pair",
            "input_projection":{"content":"Post the fixture report."},"dispatch_mode":"conversation_executor","dispatch_worker":true,
            "dispatch_principal":principal,"config":{"model":"fixture",
                ATTEMPT_SCOPE:scope, ATTEMPT_DESTINATION:router_scope,
                "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
        }),
        "report-relay-pair",
    );
    let attempt = &pair["attempt"];
    let task = attempt["taskId"].as_str().unwrap();
    let job = seed(
        "worker_job.claim_next",
        json!({
            "user_id":1,"task_kinds":["conversation-attempt"],"worker_id":"relay-fixture-worker","now_ms":now_ms(),"lease_ms":60000,
        }),
        "relay-fixture-claim",
    );
    assert_eq!(job["taskId"], task, "{job}");
    let report = Publication {
        scope,
        request: ReportRequest {
            kind: "progress".into(),
            title: "Project relay fixture".into(),
            message: "Verified internal notice body".into(),
            idempotency_key: "relay-fixture-report".into(),
        },
        turn_id: pair["turn"]["turnId"].as_str().unwrap().into(),
        attempt_id: attempt["attemptId"].as_str().unwrap().into(),
        task_id: task.into(),
        worker_claim: WorkerClaim {
            worker_id: "relay-fixture-worker".into(),
            fencing_token: job["fencingToken"].as_u64().unwrap(),
        },
        files: Vec::new(),
    };
    seed(
        "turn.attempt.start",
        json!({
            "user_id":1,"attempt_id":report.attempt_id,"task_id":task,"worker_claim":report.worker_claim,
        }),
        "relay-fixture-start",
    );
    verify_worker_preserves_committed_steer(&client, &seed, &report, task);
    let publish = |report: &Publication| {
        client
            .command(
                PUBLISH_OPERATION,
                serde_json::to_value(&report).unwrap().as_object(),
                Some(&report.command_id(digest)),
                None,
            )
            .unwrap()
    };
    let mut held_report = report.clone();
    held_report.request.idempotency_key = "quiet-report".into();
    let held = publish(&held_report);
    let reservation = |turn: &Value| {
        Reservation::from_attempt(
            &report.scope,
            turn.as_str().unwrap(),
            &json!({ATTEMPT_DESTINATION:router_scope}),
        )
        .unwrap()
    };
    let held_task = reservation(&held["turnId"]).task_id(digest);
    let held_job = seed(
        "worker_job.claim_next",
        json!({
            "user_id":1,"task_kinds":[JOB_KIND],"worker_id":"quiet-relay-fixture-worker","now_ms":now_ms(),"lease_ms":60000,
        }),
        "quiet-report-claim",
    );
    assert_eq!(held_job["taskId"], held_task);
    let quiet_end = now_ms() + 60 * 60 * 1_000;
    let quiet_delivery = Delivery {
        user_id: 1,
        task_id: held_task.clone(),
        worker_claim: WorkerClaim {
            worker_id: "quiet-relay-fixture-worker".into(),
            fencing_token: held_job["fencingToken"].as_u64().unwrap(),
        },
        quiet_until_ms: Some(quiet_end),
    };
    assert_eq!(
        client
            .command(
                DELIVER_OPERATION,
                serde_json::to_value(&quiet_delivery).unwrap().as_object(),
                Some("quiet-report-delivery"),
                None,
            )
            .unwrap(),
        json!({"outcome":"held","availableAtMs":quiet_end})
    );
    let read_job = |task: &str| {
        client
            .query(
                "worker_job.get",
                json!({"user_id":1,"task_id":task}).as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(read_job(&held_task)["status"], "suspended");
    let passive = (!confirm_live).then(|| {
        let receipt = publish(&report);
        let report_id = receipt["turnId"].as_str().unwrap();
        assert_eq!(receipt, report.receipt(report_id));
        let source = client
            .query(
                "turn.get",
                json!({
                    "user_id":1,"conversation_id":SOURCE,"turn_id":report_id,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            source["projection"]["content"],
            "Project relay fixture\n\nVerified internal notice body"
        );
        let active_task = reservation(&receipt["turnId"]).task_id(digest);
        assert_eq!(read_job(&active_task)["status"], "queued");
        (receipt, active_task)
    });
    // A child-local timezone makes noon independent of the host's quiet hours.
    let utc_hour = (now_ms() / 3_600_000) % 24;
    let timezone = format!("Etc/GMT{:+}", utc_hour as i64 - 12);
    let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    provider.set_nonblocking(true).unwrap();
    let mut catalog = super::paper_podcast_reads::routing(provider.local_addr().unwrap(), false, 1);
    if confirm_live {
        catalog["document"]["models"][0]["context_window"] = json!(32768);
        catalog["document"]["offerings"][0]["context_window"] = json!(32768);
        catalog["document"]["offerings"][0]["actual_pricing"] = json!({
            "input":0,"output":0,"cache_read":0,"cache_write":0,"currency":"USD","unit":"per_million_tokens",
        });
    }
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some("relay-fixture-local-model"),
            None,
        )
        .unwrap();
    let live_turn = confirm_live.then(|| {
        let canonical = router_path.to_str().unwrap();
        json_response(&request_with_body(
            server.address, "POST", &format!("/api/v4/conversations/{ROUTER}/turns"), None,
            &json!({"commandId":"router-live-fixture","message":"Check the local fixture.",
                "config":{"model":MODEL,"projectPath":canonical,"projectPaths":[canonical],"readOnlyPaths":[]}}).to_string(),
        ), 200)["data"].clone()
    });
    drop(server);
    let state = root.join("data/execution-service.json");
    let log = root.join("router-relay-resident.stderr");
    let resident_binary = if probe == Probe::LegacyResident {
        std::env::var_os("TOFU_LEGACY_ROUTER_RESIDENT_BIN")
            .unwrap()
            .into()
    } else {
        std::env::current_exe().unwrap()
    };
    let mut resident = RunningServer {
        child: Command::new(resident_binary)
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env("TZ", timezone)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address: provider.local_addr().unwrap(),
        data_dir: root.clone(),
        stderr: Arc::default(),
    };
    wait_for_resident_ready(&mut resident, &state, &log);
    if let Some(turn) = live_turn {
        verify_live_consumption(
            &client,
            &seed,
            &turn,
            &provider,
            &mut resident,
            &log,
            |commit, resident| {
                if probe == Probe::CommittedSteer {
                    let peer = "[Peer notice fixture] This payload came from the owned project.";
                    return (
                        peer.to_owned(),
                        commit("fixture-committed-peer", peer),
                        true,
                    );
                }
                let mut fresh = report.clone();
                fresh.request.idempotency_key = "published-during-router-round".into();
                fresh.request.message = match probe {
                    Probe::PublishedLongReport | Probe::LegacyResident => format!(
                        "{} Exact suffix past the stored display preview.",
                        "字".repeat(tofu_core_rs::engine::steer::INJECTION_PREVIEW_CHARS),
                    ),
                    _ => "Exact verified body while the Router is still running".into(),
                };
                let published = publish(&fresh);
                let relay = reservation(&published["turnId"]);
                let task = relay.task_id(digest);
                wait_for_notice(&read_job, &task, resident, &log);
                assert_eq!(publish(&fresh), published, "report publication replay");
                let notice = client
                    .query(
                        "turn.get",
                        json!({"user_id":1,"conversation_id":ROUTER,"turn_id":task}).as_object(),
                        None,
                        None,
                    )
                    .unwrap();
                assert_eq!(notice["kind"], "router_report_notice");
                assert_eq!(notice["projection"]["origin"]["initiator"], "peer");
                assert_eq!(
                    notice["projection"]["origin"]["sourceConversationId"],
                    SOURCE
                );
                let text = notice["projection"]["content"].as_str().unwrap();
                assert!(text.contains(&fresh.request.message));
                let prefix = if matches!(probe, Probe::PublishedLongReport | Probe::LegacyResident)
                {
                    "injection:router-report:"
                } else {
                    "injection:user-steer:"
                };
                (
                    text.to_owned(),
                    json!({"turnId": turn["attempt"]["turnId"], "blockId": format!("{prefix}{task}")}),
                    probe != Probe::LegacyResident,
                )
            },
        );
        return;
    }
    let (receipt, active_task) = passive.unwrap();
    wait_for_notice(&read_job, &active_task, &mut resident, &log);
    assert_eq!(publish(&report), receipt);
    let report_id = receipt["turnId"].as_str().unwrap();
    assert_eq!(read_job(&held_task)["status"], "suspended");
    assert_eq!(
        provider.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let destination = client
        .query(
            "turn.sync.snapshot",
            json!({
                "user_id":1,"conversation_id":ROUTER,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let turns = destination["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1, "{destination}");
    assert_eq!(turns[0]["turnId"], active_task);
    assert_eq!(turns[0]["projection"]["origin"]["initiator"], "peer");
    assert_eq!(
        turns[0]["projection"]["origin"]["sourceConversationId"],
        SOURCE
    );
    let content = turns[0]["projection"]["content"].as_str().unwrap();
    assert!(content.contains(report_id) && content.contains("Verified internal notice body"));
    assert!(content.contains("This notice includes the report title and message."));
    assert!(content.contains("the Project Router conversation for attachments or other evidence."));
    assert!(
        destination["attempts"].as_array().unwrap().is_empty(),
        "{destination}"
    );

    drop(resident);
    let mut stale_report = report.clone();
    stale_report.request.idempotency_key = "stale-router-binding".into();
    let stale_receipt = publish(&stale_report);
    let stale_task = reservation(&stale_receipt["turnId"]).task_id(digest);
    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","user_id":1,
            "key":format!("1:{}", digest(&router_scope.project_path)), "expected_version":1,
            "value":{"user_id":1,"projectPath":router_scope.project_path,"conversationId":ROUTER},
        }),
        "replace-router-binding-epoch",
    );
    let stale_job = seed(
        "worker_job.claim_next",
        json!({
            "user_id":1,"task_kinds":[JOB_KIND],"worker_id":"stale-relay-fixture-worker","now_ms":now_ms(),"lease_ms":60000,
        }),
        "stale-router-report-claim",
    );
    assert_eq!(stale_job["taskId"], stale_task);
    let mut stale_delivery = Delivery {
        user_id: 2,
        task_id: stale_task.clone(),
        worker_claim: WorkerClaim {
            worker_id: "stale-relay-fixture-worker".into(),
            fencing_token: stale_job["fencingToken"].as_u64().unwrap(),
        },
        quiet_until_ms: None,
    };
    let deliver = |request: &Delivery, command| {
        client.command(
            DELIVER_OPERATION,
            serde_json::to_value(request).unwrap().as_object(),
            Some(command),
            None,
        )
    };
    assert_eq!(
        deliver(&stale_delivery, "foreign-router-report-delivery")
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    stale_delivery.user_id = 1;
    assert_eq!(
        deliver(&stale_delivery, "stale-router-report-delivery").unwrap(),
        json!({"outcome":"destination_changed"})
    );
    assert_eq!(read_job(&stale_task)["status"], "succeeded");
    assert_eq!(
        client
            .query(
                "turn.get",
                json!({
                    "user_id":1,"conversation_id":ROUTER,"turn_id":stale_task,
                })
                .as_object(),
                None,
                None
            )
            .unwrap(),
        Value::Null
    );
}

fn wait_for_notice(
    read_job: &impl Fn(&str) -> Value,
    task: &str,
    resident: &mut RunningServer,
    log: &Path,
) {
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    loop {
        let job = read_job(task);
        if job["status"] == "succeeded" {
            assert_eq!(job["resultRef"], task);
            return;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "Router report stayed unserved: {job}\n{}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn verify_live_consumption(
    client: &StorageV2Client,
    seed: &impl Fn(&str, Value, &str) -> Value,
    turn: &Value,
    provider: &TcpListener,
    resident: &mut RunningServer,
    log: &Path,
    prepare_peer: impl FnOnce(&dyn Fn(&str, &str) -> Value, &mut RunningServer) -> (String, Value, bool),
) {
    let attempt = turn["attempt"]["attemptId"].as_str().unwrap();
    let mut first = receive_round(provider, resident, log);
    let input = read_request(&mut first);
    assert!(
        input["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "user" && message["content"] == "Check the local fixture."
        }),
        "{input}"
    );
    let commit = |command_id: &str, body: &str| {
        let receipt = seed(
            "turn.steer.commit",
            json!({
                "user_id":1,"conversation_id":ROUTER,"attempt_id":attempt,
                "command_id":command_id,"text":body,
            }),
            command_id,
        );
        assert_eq!(receipt["steered"], true, "{receipt}");
        receipt
    };
    let (peer, receipt, expect_delivery) = prepare_peer(&commit, resident);
    send(
        &mut first,
        json!({"tool_calls":[{"index":0,"id":"fixture-tool","type":"function",
        "function":{"name":"disabled_fixture_tool","arguments":"{}"}}]}),
        "tool_calls",
    );
    drop(first);
    let mut second = receive_round(provider, resident, log);
    let input = read_request(&mut second);
    let history = input["messages"].as_array().unwrap();
    assert!(
        history
            .iter()
            .any(|message| message["role"] == "tool" && message["tool_call_id"] == "fixture-tool"),
        "{history:?}"
    );
    assert_eq!(
        history
            .iter()
            .filter(|message| message["role"] == "user" && message["content"] == peer)
            .count(),
        usize::from(expect_delivery),
        "{history:?}"
    );
    if !expect_delivery {
        assert!(
            history.iter().all(|message| {
                message["content"].as_str().is_none_or(|text| {
                    !text.contains("[Project report relay: nonhuman notice")
                        && !text.contains(tofu_core_rs::engine::steer::PARTIAL_NOTE)
                })
            }),
            "An older resident carried a truncated report: {history:?}"
        );
    }
    let read_steer = |receipt: &Value| {
        let turn = client
            .query(
                "turn.get",
                json!({
                    "user_id":1,"conversation_id":ROUTER,"turn_id":receipt["turnId"],
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        turn["projection"]["_userSteerInjects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["blockId"] == receipt["blockId"])
            .unwrap()
            .clone()
    };
    let delivered = read_steer(&receipt);
    assert_eq!(delivered["deliveryState"], "pending", "{delivered}");
    assert!(delivered.get("author").is_none(), "{delivered}");
    let preview = delivered["previews"][0]["text"].as_str().unwrap();
    assert_eq!(
        preview,
        peer.chars()
            .take(tofu_core_rs::engine::steer::INJECTION_PREVIEW_CHARS)
            .collect::<String>(),
    );
    if peer.chars().count() >= tofu_core_rs::engine::steer::INJECTION_PREVIEW_CHARS {
        assert_eq!(
            delivered["_routerReportNotice"]["sourceConversationId"],
            SOURCE
        );
        assert_eq!(
            delivered["_routerReportNotice"]["textSha256"],
            digest(&peer)
        );
    }
    if delivered["commandId"]
        .as_str()
        .is_some_and(|id| id.starts_with("router-relay:"))
    {
        eprintln!(
            "Live Router report steer stored {} JSON bytes",
            serde_json::to_vec(&delivered).unwrap().len()
        );
    }
    let late = commit(
        "fixture-peer-after-send",
        "This notice missed the provider request.",
    );
    send(
        &mut second,
        json!({"content":"Checked the fixture.\n[END_TURN: done]"}),
        "stop",
    );
    drop(second);
    wait_for_resident_attempt(client, attempt, resident, log);
    let mut expected = delivered;
    if expect_delivery {
        expected["deliveryState"] = json!("delivered");
        expected["round"] = json!(2);
    }
    assert_eq!(read_steer(&receipt), expected);
    assert_eq!(read_steer(&late)["deliveryState"], "pending");
    let task = turn["attempt"]["taskId"].as_str().unwrap();
    let events = tofu_core_rs::engine::storage_v2::read_all_task_events(client, task).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|row| {
                let event = &row["event"];
                event["type"] == "round_end"
                    && event["roundNum"] == 2
                    && event["reason"] == "complete"
            })
            .count(),
        1,
        "{events:?}"
    );
}

fn receive_round(
    provider: &TcpListener,
    resident: &mut RunningServer,
    log: &Path,
) -> BufReader<TcpStream> {
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    loop {
        match provider.accept() {
            Ok((socket, _)) => {
                socket
                    .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                    .unwrap();
                return BufReader::new(socket);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("Router provider listener failed: {error}"),
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "Router did not reach the next provider round: {}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn verify_worker_preserves_committed_steer(
    client: &StorageV2Client,
    seed: &impl Fn(&str, Value, &str) -> Value,
    report: &Publication,
    task: &str,
) {
    let id = "fixture-peer-steer";
    let command = seed(
        "turn.steer.commit",
        json!({"user_id":1,"conversation_id":SOURCE,
            "attempt_id":report.attempt_id,"command_id":id,"text":"A peer notice already committed in storage."}),
        id,
    );
    assert_eq!(command["steered"], true, "{command}");
    let projection = || {
        client
            .query(
                "turn.get",
                json!({"user_id":1,"conversation_id":SOURCE,"turn_id":command["turnId"]})
                    .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let before = projection();
    let records = &before["projection"]["_userSteerInjects"];
    assert_eq!(records[0]["blockId"], command["blockId"]);
    assert_eq!(records[0]["deliveryState"], "pending");
    assert!(records[0]["author"].is_null());
    let revision = before["projectionRevision"].as_u64().unwrap();
    let event = seed(
        "turn.event.record",
        json!({
            "user_id":1,"attempt_id":report.attempt_id,"task_id":task,
            "worker_claim":report.worker_claim,"status":"running","event_type":"projection_updated",
            "projection_patch":{"version":1,"baseRevision":revision,"targetRevision":revision+1,
                "operations":[{"op":"set","path":[],"value":{"content":"Coordinator still writing"}}]},
        }),
        "relay-worker-overwrites-live-projection",
    );
    assert_eq!(event["applied"], true, "{event}");
    let after = projection();
    assert_eq!(after["projection"]["content"], "Coordinator still writing");
    assert_eq!(
        after["projection"]["_userSteerInjects"], *records,
        "An ordinary Worker event discarded the committed peer steer: {after}"
    );
    let stale = WorkerClaim {
        worker_id: report.worker_claim.worker_id.clone(),
        fencing_token: report.worker_claim.fencing_token + 1,
    };
    let revision = after["projectionRevision"].as_u64().unwrap();
    let payload = json!({
        "user_id":1,"attempt_id":report.attempt_id,"task_id":task,
        "worker_claim":stale,"status":"running","event_type":"projection_updated",
        "projection_patch":{"version":1,"baseRevision":revision,"targetRevision":revision+1,
            "operations":[{"op":"set","path":[],"value":{"content":"Uncommitted stale worker"}}]},
        "steer_delivery":{"round":2,"blocks":[command["blockId"]]},
        "task_event":{"user_id":1,"task_id":task,"sequence":1,
            "event":{"type":"round_end","roundNum":2,"reason":"complete",
                "taskId":task,"attemptId":report.attempt_id,"conversationId":SOURCE}},
    });
    let error = client
        .command(
            "turn.event.record",
            payload.as_object(),
            Some("stale-peer-consumption"),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "database_conflict", "{error}");
    assert_eq!(projection(), after);
}
