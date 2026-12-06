//! File history HTTP commands preserve durable receipts while live mutation is unavailable.
use super::knowledge_batch_upload::json_response;
use super::swarm_dispatch::connect_authority;
use super::*;
use sha2::{Digest, Sha256};
use tofu_core_rs::engine::storage_v2::read_turn_record;

#[test]
fn sqlite_native_file_history_refuses_unavailable_writes() {
    verify(true);
}

#[test]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_native_file_history_refuses_unavailable_writes() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("file-history-refusal");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(native.as_ref().unwrap().address.port());
        connection["tenantId"] = json!(1);
    }
    let client = connect_authority(&root, &connection);
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let notes = project.join("notes.txt");
    std::fs::write(&notes, b"retained project notes\n").unwrap();

    let conversation = "file-history-source";
    let another_conversation = "different-file-history-source";
    let chat_token = "tofu_live_file_history_fixture_chat";
    let read_token = "tofu_live_file_history_fixture_read";
    let task = "retained-file-task";
    let stored_command = "finished-undo";
    let effect = json!({"ok":true,"undone":1,"failed":0,"files":["notes.txt"]});
    let seed = |op: &str, command: &str, payload: Value| {
        client
            .command(op, payload.as_object(), Some(command), None)
            .unwrap()
    };
    seed(
        "conversation.create",
        "create-file-history-source",
        json!({"conv_id":conversation,"user_id":1,"settings":{"projectPath":project}}),
    );
    seed(
        "conversation.create",
        "create-different-file-history-source",
        json!({"conv_id":another_conversation,"user_id":1,"settings":{"projectPath":project}}),
    );
    for (id, token, scope) in [
        ("history-chat", chat_token, "chat"),
        ("history-read", read_token, "conversations"),
    ] {
        let payload = json!({
            "credential_id":id,"owner_user_id":1,"name":id,"prefix":"tofu_live_",
            "secret_hash":format!("{:x}", Sha256::digest(token)), "scopes":[scope],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        });
        if let Some(sql) = &sql {
            sql.seed("credential.create", payload, id);
        } else {
            seed("credential.create", id, payload);
        }
    }
    let file_block = |state| {
        json!({
            "blockId":"file-changes","taskId":task,"count":1,"state":state,
            "files":[{"path":"notes.txt","rootPath":project,"action":"written","changeId":"legacy-file-commit"}],
        })
    };
    let mut retained = file_block("undone");
    retained["commandId"] = json!(stored_command);
    retained["effect"] = effect.clone();
    for (turn, block) in [
        ("applied", Some(file_block("applied"))),
        ("retained", Some(retained)),
        ("plain", None),
    ] {
        let mut projection = json!({"content":"Synthetic historical file turn"});
        if let Some(block) = block {
            projection["fileChanges"] = block;
        }
        seed(
            "turn.append_settled",
            turn,
            json!({
                "conversation_id":conversation,"user_id":1,"command_id":turn,
                "turn_id":turn,"actor":"assistant","projection":projection,
            }),
        );
    }
    let applied = read_turn_record(&client, 1, conversation, "applied").unwrap();
    let retained = read_turn_record(&client, 1, conversation, "retained").unwrap();
    assert_eq!(applied["projection"]["fileChanges"]["state"], "applied");
    assert_eq!(retained["projection"]["fileChanges"]["effect"], effect);

    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "private")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let post = |endpoint: &str, payload: &Value| {
        request_with_body(
            server.address,
            "POST",
            endpoint,
            Some(chat_token),
            &payload.to_string(),
        )
    };
    let turn_path = |turn, operation| {
        format!("/api/v4/conversations/{conversation}/turns/{turn}/file-changes/{operation}")
    };
    let undo = turn_path("applied", "undo");
    let redo = turn_path("retained", "redo");
    let undo_body =
        json!({"commandId":"new-undo","expectedProjectionRevision":applied["projectionRevision"]});
    let redo_body =
        json!({"commandId":"new-redo","expectedProjectionRevision":retained["projectionRevision"]});
    let executions = [
        post(&undo, &undo_body),
        post(&redo, &redo_body),
        post(
            "/api/v4/project/undo",
            &json!({"projectPath":project,"taskId":task}),
        ),
        post("/api/v4/project/undo-all", &json!({"projectPath":project})),
        post(
            "/api/v4/project/redo",
            &json!({"projectPath":project,"taskId":task}),
        ),
    ];
    assert!(
        executions
            .iter()
            .all(|response| response.starts_with("HTTP/1.1 501 ")),
        "{executions:#?}"
    );
    for response in &executions {
        assert_eq!(
            json_response(response, 501)["code"],
            "file_history_mutation_unsupported"
        );
    }
    let replay = post(
        &turn_path("retained", "undo"),
        &json!({"commandId":stored_command,"expectedProjectionRevision":0}),
    );
    let replay = json_response(&replay, 200);
    assert_eq!(replay["idempotentReplay"], true, "{replay}");
    assert_eq!(replay["effect"], effect, "{replay}");
    assert_eq!(replay["turn"]["turnId"], retained["turnId"], "{replay}");
    assert!(replay["conversationRevision"].is_number(), "{replay}");

    for malformed in [
        json!({}),
        json!({"commandId":"broken","expectedProjectionRevision":"1"}),
        json!({"commandId":"broken","expectedProjectionRevision":-1}),
        json!({"commandId":"broken","expectedProjectionRevision":0,"path":"notes.txt"}),
    ] {
        json_response(&post(&undo, &malformed), 400);
    }
    for (token, status) in [(None, 401), (Some(read_token), 403)] {
        json_response(
            &request_with_body(server.address, "POST", &undo, token, &undo_body.to_string()),
            status,
        );
    }
    json_response(
        &post(
            &format!(
                "/api/v4/conversations/{another_conversation}/turns/applied/file-changes/undo"
            ),
            &undo_body,
        ),
        404,
    );
    let stale = post(
        &undo,
        &json!({"commandId":"stale","expectedProjectionRevision":0}),
    );
    assert_eq!(json_response(&stale, 409)["code"], "stale_projection");
    json_response(&post(&turn_path("missing", "undo"), &undo_body), 404);
    json_response(&post(&turn_path("plain", "undo"), &undo_body), 400);
    json_response(
        &post(
            "/api/v4/conversations/missing/turns/applied/file-changes/undo",
            &undo_body,
        ),
        404,
    );
    json_response(
        &post("/api/v4/project/undo", &json!({"projectPath":project})),
        400,
    );
    json_response(
        &post("/api/v4/project/redo", &json!({"projectPath":project})),
        400,
    );
    assert_eq!(
        read_turn_record(&client, 1, conversation, "applied").unwrap(),
        applied
    );
    assert_eq!(
        read_turn_record(&client, 1, conversation, "retained").unwrap(),
        retained
    );
    assert_eq!(std::fs::read(notes).unwrap(), b"retained project notes\n");
}
