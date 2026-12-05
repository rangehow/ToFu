//! Public task detail while the resident owns an ordinary running Attempt.

use super::*;

const TOKEN: &str = "tofu_live_owned_current_conversation_task";
const CONVERSATION: &str = "current-task-read";
const PARTIAL: &str = "This task is still running";

fn exercise(
    root: &Path,
    storage: &Path,
    client: &StorageV2Client,
    seed_credential: impl FnOnce(Value),
    seed_model: impl FnOnce(&Path, &str),
) {
    seed_credential(json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"current-task-reader",
        "name":"Current task reader","prefix":"tofu_live_","scopes":["chat","conversations","tasks"],
        "secret_hash":format!("{:x}", sha2::Sha256::digest(TOKEN)),"rate_limit_rpm":0,
        "rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
    }));
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"],
            "Show the live owned task."
        );
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &sse_text(PARTIAL)).unwrap();
        if resume.lock().unwrap().recv_timeout(WATCHDOG).is_ok() {
            sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
            socket.write_all(b"0\r\n\r\n").unwrap();
        }
    });
    let release = release;
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    seed_model(&data, &provider.base_url());
    let state = root.join("state.json");
    let child = ResidentChild::spawn_with_state(
        storage,
        &data,
        &root.join("control.json"),
        "",
        "current-task-reader",
        root.join("engine.stderr"),
        Some(&state),
    );
    let app = ComposedHttp::start_with_resident(root, storage, Some(&state));
    let accepted = app.request(
        "POST",
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        TOKEN,
        Some(json!({
            "commandId":"current-task-read",
            "message":{"text":"Show the live owned task."},
            "config":{"model":"gpt-4.1"},
            "conversation":{"allowCreate":true},
        })),
        200,
    );
    let turn_id = accepted["data"]["turn"]["turnId"].as_str().unwrap();
    let task_id = accepted["data"]["attempt"]["taskId"].as_str().unwrap();
    wait_until("published running Turn content", || {
        let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).ok()?;
        (turn["status"] == "running" && turn["projection"]["content"] == PARTIAL).then_some(())
    });
    let path = format!("/api/v4/tasks/{task_id}");
    let task = app.request("GET", &path, TOKEN, None, 200)["data"].clone();
    assert_eq!(task["id"], task_id);
    assert_eq!(task["convId"], CONVERSATION);
    assert_eq!(task["status"], "running");
    assert_eq!(task["content"], PARTIAL);
    assert_eq!(task["readSource"], "durable");
    assert!(task["event_replay"]["retained_count"].as_u64().unwrap() > 0);
    app.request_with_auth("GET", &path, "", None, &[401]);
    app.request(
        "GET",
        "/api/v4/tasks/conversation-attempt:absent",
        TOKEN,
        None,
        404,
    );

    if client.backend() == tofu_storage_client::StorageBackend::Sqlite {
        let mut foreign_config = tofu_storage_client::read_connection_file(storage).unwrap();
        foreign_config.owner_id = OWNER_ID + 1;
        let foreign = StorageV2Client::new(foreign_config).unwrap();
        let bounds = foreign
            .query(
                "event.bounds",
                json!({"task_id":task_id}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            bounds,
            json!({"retained_count":0,"base_cursor":0,"next_cursor":0})
        );
    }

    release.send(()).unwrap();
    wait_until("completed running-task fixture", || {
        let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).ok()?;
        (turn["status"] == "completed").then_some(())
    });
    child.terminate_and_expect_clean_exit();
}

#[test]
fn public_current_owned_sqlite_conversation_task() {
    let root = unique_test_dir("current-task-read-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    exercise(
        &root,
        &storage,
        &sidecar.client(&storage),
        |body| {
            sqlite_fixture_command(
                &sidecar.backend,
                "credential.create",
                "current-task-reader",
                body,
            )
        },
        |data, url| seed_sql_fixture_model_route(&sidecar.backend, data, url),
    );
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_current_owned_tofudb_conversation_task() {
    let root = unique_test_dir("current-task-read-tofudb");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    exercise(
        &root,
        &storage,
        &client,
        |body| {
            client
                .command(
                    "credential.create",
                    body.as_object(),
                    Some("current-task-reader"),
                    None,
                )
                .unwrap();
        },
        |data, url| seed_orchestration_role_model_route(&client, data, url),
    );
    drop(client);
    drop(backend);
    fs::remove_dir_all(root).unwrap();
}
