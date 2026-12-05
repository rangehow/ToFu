//! Cold Request Inspector feed over owner-scoped native task snapshots.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_request_inspector_reads_populated_conversation_wire() {
    let root = scratch("sqlite-conversation-wire");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |operation, value, command| sidecar.seed(operation, value, command),
    );
}

#[test]
fn tofudb_request_inspector_reads_populated_conversation_wire() {
    let root = scratch("tofudb-conversation-wire");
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
    verify(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |operation, value, command| {
            client
                .command(operation, value.as_object(), Some(command), None)
                .unwrap()
        },
    );
}

fn verify(root: PathBuf, connection: Value, mut seed: impl FnMut(&str, Value, &str) -> Value) {
    const CONVERSATION: &str = "owned-wire-conversation";
    const TASK: &str = "owned-wire-task";
    seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":CONVERSATION}),
        "wire-conversation",
    );
    let pair = seed(
        "turn.create_pair",
        json!({
            "user_id":1, "conversation_id":CONVERSATION, "command_id":"wire-pair",
            "expected_conversation_revision":0, "input_projection":{"content":"Wire input"},
        }),
        "wire-pair",
    );
    let attempt = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn = pair["turn"]["turnId"].as_str().unwrap();
    let bound = seed(
        "turn.attempt.bind",
        json!({
            "user_id":1, "attempt_id":attempt, "task_id":TASK,
        }),
        "wire-bind",
    );
    assert_eq!(bound["taskId"], TASK);
    let appended = seed(
        "event.append",
        json!({
            "user_id":1,"task_id":TASK,"sequence":1,
            "event":{"type":"messages_snapshot","roundNum":1,"kind":"request",
                     "messages":[{"role":"user","content":"Wire input"}]},
        }),
        "wire-snapshot",
    );
    assert_eq!(appended["inserted"], true);
    let delta = seed(
        "event.append",
        json!({
            "user_id":1,"task_id":TASK,"sequence":2,
            "event":{"type":"messages_snapshot","roundNum":2,"kind":"request",
                     "prefixLen":1,"newMessages":[{"role":"assistant","content":"Wire continuation"}],
                     "messageCount":2},
        }),
        "wire-snapshot-delta",
    );
    assert_eq!(delta["inserted"], true);

    let server = start_server_at_connection(root, connection, |_, _| {});
    let response = get(
        server.address,
        &format!("/api/v4/tasks/conv-wire/{CONVERSATION}"),
    );
    let data = &json_response(&response, 200)["data"];
    assert_eq!(data["convId"], CONVERSATION);
    assert_eq!(data["coverage"], "full");
    assert_eq!(data["turns"][0]["turnId"], turn);
    assert_eq!(data["turns"][0]["taskId"], TASK);
    assert_eq!(data["turns"][0]["preview"], "Wire input");
    assert_eq!(data["sections"][0]["type"], "turn");
    assert_eq!(data["messages"][0]["role"], "user");
    assert_eq!(data["messages"][0]["content"], "Wire input");
    assert_eq!(data["messages"][1]["content"], "Wire continuation");
    json_response(
        &get(
            server.address,
            "/api/v4/tasks/conv-wire/missing-conversation",
        ),
        404,
    );
}
