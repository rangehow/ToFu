//! Exercise the browser's read-only recovery disclosure against real storage.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_usage_recovery_checks_durable_attempt_and_effects() {
    let root = scratch("sqlite-usage-recovery-read");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
        "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
    });
    verify(root, connection, |op, body, receipt| {
        sidecar.seed(op, body, receipt)
    });
    let seen = sidecar.authority.seen.lock().unwrap();
    assert!(seen.iter().any(|(op, _)| op == "turn.attempt.get"));
    assert!(!seen
        .iter()
        .any(|(op, _)| op == "turn.create_pair" || op.starts_with("billing.")));
}

#[test]
fn tofudb_usage_recovery_checks_durable_attempt_and_effects() {
    let root = scratch("tofudb-usage-recovery-read");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_owner(Some(database), 1);
    verify_tofudb(root, authority.port);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn daemon_usage_recovery_checks_durable_attempt_and_effects() {
    let root = scratch("daemon-usage-recovery-read");
    let authority = start_native_authority(&root, false);
    verify_tofudb(root, authority.address.port());
}

#[test]
fn sqlite_usage_recovery_preserves_confirmation_provenance() {
    let root = scratch("sqlite-usage-recovery-provenance");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let reader = super::swarm_dispatch::connect_authority(&root, &connection);
    verify_projection_provenance(root, connection, &reader, |op, body, receipt| {
        sidecar.seed(op, body, receipt)
    });
    let seen = sidecar.authority.seen.lock().unwrap();
    assert!(!seen.iter().any(|(op, _)| {
        op == "turn.create_pair" || op == "worker_job.enqueue" || op.starts_with("billing.")
    }));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_usage_recovery_preserves_confirmation_provenance() {
    let root = scratch("tofudb-usage-recovery-provenance");
    let authority = start_native_authority(&root, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &authority);
    verify_projection_provenance(root, connection, &client, |op, body, receipt| {
        client
            .command(op, body.as_object(), Some(receipt), None)
            .unwrap()
    });
}

fn verify_projection_provenance(
    root: PathBuf,
    connection: Value,
    reader: &StorageV2Client,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let conversation = "recovery-provenance";
    seed(
        "conversation.create",
        json!({"conv_id":conversation,"user_id":1}),
        "create-provenance",
    );
    let command = |method: &str, route: &str, data: Value, status| {
        json_response(
            &request_with_body(server.address, method, route, None, &data.to_string()),
            status,
        )
    };
    let read = |turn: &Value| {
        let data = json!({"user_id":1,"conversation_id":conversation,"turn_id":turn["turnId"]});
        reader
            .query("turn.get", data.as_object(), None, None)
            .unwrap()
    };
    let edit = |turn: &Value, projection: Value| {
        let id = turn["turnId"].as_str().unwrap();
        let route = format!("/api/v4/conversations/{conversation}/turns/{id}");
        let body = json!({"expectedProjectionRevision":turn["projectionRevision"],"projection":projection});
        let response = request_with_body(server.address, "PATCH", &route, None, &body.to_string());
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "{response}; saved projection: {}",
            turn["projection"]
        );
        let saved = json_response(&response, 200);
        read(&saved["turn"])
    };
    let budget = json!({"maxTokens":1024,"maxToolCalls":1,"durationSeconds":90});
    let incoming = json!({
        "sourceTurnId":"client-supplied-source","sourceProjectionRevision":7,"budget":budget,
    });
    let route = format!("/api/v4/conversations/{conversation}/turns/settled");
    let imported = command(
        "POST",
        &route,
        json!({
            "commandId":"public-import","actor":"human",
            "projection":{"content":"Imported transcript.","usageRecovery":incoming},
        }),
        200,
    );
    let imported = read(&imported["turn"]);
    let edited_import = edit(
        &imported,
        json!({
            "content":"Edited imported transcript.","usageRecovery":incoming,
        }),
    );
    let source = seed(
        "turn.append_settled",
        json!({
            "conversation_id":conversation,"user_id":1,"actor":"assistant","kind":"reply",
            "command_id":"source","status":"failed","projection":{"content":"Saved output.","usageComplete":false},
            "settlement":{"outcome":"failed","cause":"fixture","resumeOptions":[]},
        }),
        "source",
    );
    let source = &source["turn"];
    let original = json!({
        "sourceTurnId":source["turnId"],"sourceProjectionRevision":source["projectionRevision"],"budget":budget,
    });
    let new_pair = seed(
        "turn.create_pair",
        json!({
            "conversation_id":conversation,"user_id":1,"command_id":"owned-confirmation",
            "parent_turn_id":source["turnId"],"expected_parent_projection_revision":source["projectionRevision"],
            "require_parent_is_lane_tail":true,"require_lane_idle":true,
            "input_projection":{"content":"Continue with the confirmed allowance.","usageRecovery":original},
            "config":{"executionLimits":{"max_tokens":1024,"max_tool_calls":1,"deadline":100}},
        }),
        "owned-confirmation",
    );
    let owned = read(&new_pair["submittedTurn"]);
    assert_eq!(owned["projection"]["usageRecovery"], original, "{owned}");
    let replaced = edit(
        &owned,
        json!({"content":"Revision one.","usageRecovery":incoming}),
    );
    let omitted = edit(&replaced, json!({"content":"Revision two."}));
    let source_id = source["turnId"].as_str().unwrap();
    let recovery = format!("/api/v4/conversations/{conversation}/turns/{source_id}/usage-recovery");
    let preview = json_response(&get(server.address, &recovery), 200);
    assert_eq!(preview["state"], "blocked", "{preview}");
    let refusal = command(
        "POST",
        &recovery,
        json!({
            "commandId":"try-new-paid-confirmation","confirmed":true,"budget":budget,
            "expectedProjectionRevision":source["projectionRevision"],
        }),
        409,
    );
    assert_eq!(
        refusal["error"]["kind"], "usage_recovery_blocked",
        "{refusal}"
    );
    assert_eq!(
        read(source)["projectionRevision"],
        source["projectionRevision"]
    );
    let owner = json!({"user_id":1,"task_kinds":["conversation-attempt"]});
    assert_eq!(
        reader
            .query("worker_job.active.list", owner.as_object(), None, None)
            .unwrap(),
        json!([])
    );
    assert_eq!(omitted["projection"]["content"], "Revision two.");

    assert_eq!(
        [
            &imported["projection"]["usageRecovery"],
            &edited_import["projection"]["usageRecovery"],
            &replaced["projection"]["usageRecovery"],
            &omitted["projection"]["usageRecovery"],
        ],
        [&Value::Null, &Value::Null, &original, &original],
        "public import, public edit, owned replacement, owned omission",
    );
}

fn verify_tofudb(root: PathBuf, port: u16) {
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let connection = json!({
        "host":"127.0.0.1", "port":port, "token":TOKEN, "ownerId":1, "tenantId":1,
    });
    verify(root, connection, |op, body, receipt| {
        client
            .command(op, body.as_object(), Some(receipt), None)
            .unwrap()
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let mut sources = Vec::new();
    for (name, expected, usage_complete, tool_rounds) in [
        (
            "unresolved",
            "operation_unconfirmed",
            false,
            json!([{
                "toolName":"write_file", "toolCallId":"unproved-file", "status":"running",
            }]),
        ),
        (
            "proved-empty",
            "configuration_unavailable",
            false,
            json!([]),
        ),
        (
            "malformed-effect",
            "operation_unconfirmed",
            false,
            json!([{
                "toolName":"write_file", "toolCallId":"malformed-file", "status":"completed",
                "executionEffect":{"state":"returned","scope":"attempt","recovery":"reconcile"},
            }]),
        ),
        (
            "missing-effect-receipt",
            "operation_unconfirmed",
            false,
            json!([{
                "toolName":"write_file","toolCallId":"missing-file","status":"error",
                "executionEffect":{"state":"entered","scope":"attempt","recovery":"reconcile",
                    "operationId":"00112233445566778899aabbccddeeff"},
            }]),
        ),
        ("usage-complete", "not_applicable", true, json!([])),
    ] {
        let conversation = format!("usage-recovery-{name}");
        let create = format!("{name}-conversation");
        seed(
            "conversation.create",
            json!({"conv_id":conversation,"user_id":1}),
            &create,
        );
        let pair_id = format!("{name}-pair");
        let pair = seed(
            "turn.create_pair",
            json!({
                "conversation_id":conversation, "user_id":1, "command_id":pair_id,
                "expected_conversation_revision":0,
                "input_projection":{"content":"Keep the original user objective."},
                "config":{"model":"fixture/model", "executionLimits":{"max_tokens":20000,"max_tool_calls":3}},
            }),
            &pair_id,
        );
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap();
        let turn = pair["turn"]["turnId"].as_str().unwrap().to_owned();
        let task = format!("{name}-task");
        seed(
            "turn.attempt.bind",
            json!({
                "attempt_id":attempt, "user_id":1, "task_id":task,
            }),
            &format!("{name}-bind"),
        );
        seed(
            "turn.event.record",
            json!({
                "attempt_id":attempt,"user_id":1,"task_id":task,
                "status":"running","event_type":"phase","event_payload":{},
            }),
            &format!("{name}-start"),
        );
        let saved = seed(
            "turn.event.record",
            json!({
                "attempt_id":attempt,"user_id":1,"task_id":task,
                "status":"failed","terminal":true,"event_type":"terminal_settlement","event_payload":{},
                "projection":{"content":"Saved partial answer.","usageComplete":usage_complete,
                    "toolRounds":tool_rounds},
                "settlement":{"outcome":"failed","cause":"fixture"},
                "error":{"message":"Unfinished fixture"},
            }),
            &format!("{name}-settle"),
        );
        assert_eq!(saved["applied"], true, "{saved}");
        sources.push((
            conversation,
            turn,
            expected,
            saved["projection_revision"].clone(),
        ));
    }
    for (conversation, turn, reason, revision) in &sources {
        let route = format!("/api/v4/conversations/{conversation}/turns/{turn}/usage-recovery");
        let response = get(server.address, &route);
        assert!(
            response
                .to_ascii_lowercase()
                .contains("cache-control: private, no-store"),
            "{response}"
        );
        let preview = json_response(&response, 200);
        assert_eq!(preview["state"], "blocked", "{preview}");
        assert_eq!(preview["reason"], *reason, "{preview}");
        assert_eq!(preview["conversationId"], *conversation);
        assert_eq!(preview["sourceTurnId"], *turn);
        assert_eq!(&preview["sourceProjectionRevision"], revision);
        assert_eq!(
            preview["budget"],
            json!({"maxTokens":20000,"maxToolCalls":3,"durationSeconds":900})
        );
        let head = request(server.address, "HEAD", &route);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        let (headers, body) = head.split_once("\r\n\r\n").unwrap();
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("cache-control: private, no-store"),
            "{head}"
        );
        assert!(body.is_empty(), "{head}");
        let confirmed = json!({"commandId":format!("try-{turn}"), "confirmed":true,
            "expectedProjectionRevision":revision,"budget":preview["budget"]});
        let submitted =
            request_with_body(server.address, "POST", &route, None, &confirmed.to_string());
        let refused = json_response(&submitted, 409);
        assert_eq!(
            refused["error"]["kind"], "usage_recovery_blocked",
            "{refused}"
        );
        assert_eq!(refused["error"]["message"], *reason, "{refused}");
        assert_eq!(
            refused["conflictTurn"]["projectionRevision"], *revision,
            "{refused}"
        );
        let mut stale = confirmed;
        stale["expectedProjectionRevision"] = json!(revision.as_u64().unwrap() + 1);
        let rejected = request_with_body(server.address, "POST", &route, None, &stale.to_string());
        let conflict = json_response(&rejected, 409);
        assert_eq!(
            conflict["error"]["kind"], "projection_conflict",
            "{conflict}"
        );
        assert_eq!(
            conflict["conflictTurn"]["projectionRevision"], *revision,
            "{conflict}"
        );
        assert_eq!(json_response(&get(server.address, &route), 200), preview);
    }
    let mismatch = get(
        server.address,
        &format!(
            "/api/v4/conversations/{}/turns/{}/usage-recovery",
            sources[0].0, sources[1].1,
        ),
    );
    assert!(mismatch.starts_with("HTTP/1.1 404 "), "{mismatch}");
    assert!(
        mismatch
            .to_ascii_lowercase()
            .contains("cache-control: private, no-store"),
        "{mismatch}"
    );
}
