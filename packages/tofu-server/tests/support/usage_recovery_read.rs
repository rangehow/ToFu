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
    assert!(
        !seen
            .iter()
            .any(|(op, _)| op == "turn.create_pair" || op.starts_with("billing."))
    );
}

#[test]
fn tofudb_usage_recovery_checks_durable_attempt_and_effects() {
    let root = scratch("tofudb-usage-recovery-read");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_owner(Some(database), 1);
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let connection = json!({
        "host":"127.0.0.1", "port":authority.port, "token":TOKEN, "ownerId":1, "tenantId":1,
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
