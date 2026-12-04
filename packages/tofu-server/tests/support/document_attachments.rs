//! Browser upload and atomic document submission through the resident model request.
use super::*;
use tofu_core_rs::engine::storage_v2::{read_attempt, read_turn_record};
use tofu_storage_client::{read_connection_file, StorageV2Client};

#[test]
fn submitted_document_reaches_the_model_and_regenerate_from_tofu_db() {
    let root = scratch("document-submit-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let foreign_authority = authority_with_owner(Some(database.clone()), 2);
    let foreign_config = root.join("foreign-storage.json");
    std::fs::write(
        &foreign_config,
        json!({
            "host":"127.0.0.1","port":foreign_authority.port,"token":TOKEN,"ownerId":2,"tenantId":1,
        })
        .to_string(),
    )
    .unwrap();
    let foreign_client =
        Arc::new(StorageV2Client::new(read_connection_file(&foreign_config).unwrap()).unwrap());
    foreign_client.install_credential_redaction(&root.join("data"));
    let seeded = foreign_client
        .command(
            "knowledge.document.create",
            foreign_document().as_object(),
            Some("foreign-document"),
            None,
        )
        .unwrap();
    assert_eq!(seeded["document"]["scope"], "draft");
    let authority = authority_with_database(Some(database));
    check_submission(
        &root,
        json!({
            "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
    );
}

#[test]
fn submitted_document_reaches_the_model_and_regenerate_from_sqlite() {
    let root = scratch("document-submit-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let seeded = sidecar.seed(
        "knowledge.document.create",
        foreign_document(),
        "foreign-document",
    );
    assert_eq!(seeded["document"]["scope"], "draft");
    check_submission(
        &root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    );
}

fn foreign_document() -> Value {
    let text = "A document that belongs only to a different owner.";
    json!({
        "user_id":2, "document_id":"foreign-document",
        "document":{
            "id":"foreign-document","name":"foreign.txt","stored_name":"foreign.txt",
            "sha256":"f".repeat(64),"kind":"txt","size_bytes":text.len(),"method":"text-local",
            "warnings_json":"[]","text_chars":text.len(),"chunk_count":1,"pages":0,"scope":"draft",
            "media_metadata_json":json!({"media_kind":"document","status":"ready","mime_type":"text/plain"}).to_string(),
            "created_at":10.0,"updated_at":10.0,"assets":[],
            "chunks":[{"ordinal":0,"section":"","location":"","content":text,"search_text":text,"assets":[]}],
        },
    })
}

fn response_json(response: String, status: u16) -> Value {
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn upload(server: &RunningServer, name: &str, contents: &str) -> Value {
    let body = format!(
        "--attachment-fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n{contents}\r\n--attachment-fixture--\r\n"
    );
    let mut socket = TcpStream::connect(server.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(socket,
        "POST /api/v4/media/attachments HTTP/1.1\r\nHost: test\r\nContent-Type: multipart/form-data; boundary=attachment-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    response_json(response, 200)["data"]["attachment"].clone()
}

fn post(server: &RunningServer, path: &str, payload: Value, status: u16) -> Value {
    response_json(
        request_with_body(server.address, "POST", path, None, &payload.to_string()),
        status,
    )
}

fn check_submission(root: &Path, connection: Value) {
    let server = start_server_at_connection(root.to_owned(), connection.clone(), |_, _| {});
    let source = format!(
        "The durable source's hidden word is capybara.\n{}\nThe final chunk mentions marmots.",
        "Extra document evidence in this paragraph.\n".repeat(90),
    );
    let document = upload(&server, "source.txt", &source);
    let unrelated = upload(
        &server,
        "unrelated.txt",
        "An unrelated draft retained only if its Turn commits.",
    );
    let other_id = unrelated["attachmentId"].as_str().unwrap();
    let id = document["attachmentId"].as_str().unwrap();
    let route = "/api/v4/conversations/owned-source/turns";
    let submission = |command: &str, attachments: Value| {
        json!({
            "commandId":command,"message":{"text":"", "attachments":attachments},
            "conversation":{"allowCreate":true}, "config":{"model":"gpt-4.1"},
        })
    };
    post(
        &server,
        route,
        submission(
            "traversal",
            json!([{
                "kind":"document","attachmentId":"../source"
            }]),
        ),
        400,
    );
    post(
        &server,
        route,
        submission(
            "rollback",
            json!([
                unrelated, {"kind":"document","attachmentId":"foreign-document"},
            ]),
        ),
        409,
    );
    assert!(request(
        server.address,
        "DELETE",
        &format!("/api/v4/media/attachments/{other_id}?draft=1")
    )
    .starts_with("HTTP/1.1 200 "));
    let forged = json!([{"kind":"document","attachmentId":id, "name":"FORGED_NAME",
        "text":"FORGED_BODY","sourceUrl":"file:///etc/passwd","documentDigest":"FORGED_HASH"}]);
    let admitted = post(&server, route, submission("attached", forged.clone()), 200);
    let stored = &admitted["data"]["submittedTurn"]["projection"]["attachments"][0];
    assert_eq!(stored["attachmentId"], id);
    assert_eq!(stored["name"], "source.txt");
    assert_eq!(stored["sourceUrl"], document["sourceUrl"]);
    assert_ne!(stored["documentDigest"], "FORGED_HASH");
    assert!(stored.get("text").is_none());
    assert_eq!(
        post(&server, route, submission("attached", forged), 200)["data"]["attempt"],
        admitted["data"]["attempt"]
    );

    let config_file = root.join("resident-storage.json");
    std::fs::write(&config_file, connection.to_string()).unwrap();
    let client =
        Arc::new(StorageV2Client::new(read_connection_file(&config_file).unwrap()).unwrap());
    client.install_credential_redaction(&root.join("data"));
    let refused = client
        .command(
            "knowledge.document.delete",
            json!({"user_id":1,"document_id":id,"expected_scope":"draft"}).as_object(),
            Some("stale-draft-delete"),
            None,
        )
        .unwrap();
    assert_eq!(refused["scope_mismatch"], true);
    assert!(request(
        server.address,
        "DELETE",
        &format!("/api/v4/media/attachments/{id}?draft=1")
    )
    .starts_with("HTTP/1.1 409 "));

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let (sent, received) = mpsc::channel();
    let mock = thread::spawn(move || {
        for _ in 0..2 {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let mut length = None;
            loop {
                let mut line = String::new();
                wire.read_line(&mut line).unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body = vec![0; length.unwrap()];
            wire.read_exact(&mut body).unwrap();
            sent.send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            let chunk = json!({"choices":[{"index":0,"delta":{"content":"capybara"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":20,"completion_tokens":2}});
            let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write!(wire.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",stream.len()).unwrap();
        }
    });
    let log_path = root.join("resident.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.to_owned(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let turn = admitted["data"]["turn"]["turnId"].as_str().unwrap();
    let mut attempt = admitted["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    for round in 0..2 {
        let deadline = Instant::now() + Duration::from_secs(20);
        let state = loop {
            let state = read_attempt(&client, 1, &attempt, false).unwrap();
            if state["status"] == "completed" {
                break state;
            }
            assert!(
                state["status"] != "failed"
                    && Instant::now() < deadline
                    && resident.child.try_wait().unwrap().is_none(),
                "attempt={state}\n{}",
                std::fs::read_to_string(&log_path).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        };
        let prompt = received.recv_timeout(Duration::from_secs(1)).unwrap()["messages"].to_string();
        assert!(
            prompt.contains("The durable source's hidden word is capybara."),
            "{prompt}"
        );
        assert!(
            prompt.contains("The final chunk mentions marmots."),
            "{prompt}"
        );
        assert!(prompt.contains("source.txt"), "{prompt}");
        assert!(
            !prompt.contains("FORGED") && !prompt.contains("/etc/passwd"),
            "{prompt}"
        );
        assert_eq!(state["turnId"], turn);
        if round == 0 {
            let finished = read_turn_record(&client, 1, "owned-source", turn).unwrap();
            let mut input = admitted["data"]["submittedTurn"]["projection"].clone();
            input["attachments"][0]["name"] = json!("FORGED_ECHO");
            let next = json!({
                "operation":"regenerate","commandId":"again","config":{"model":"gpt-4.1"},
                "expectedProjectionRevision":finished["projectionRevision"],
                "expectedInputProjectionRevision":admitted["data"]["submittedTurn"]["projectionRevision"],
                "inputUpdate":input,
            });
            let regenerate = format!("{route}/{turn}/attempts");
            let mut forged = next.clone();
            forged["commandId"] = json!("forged-again");
            forged["inputUpdate"]["attachments"][0]["attachmentId"] = json!("foreign-document");
            post(&server, &regenerate, forged, 409);
            let next = post(&server, &regenerate, next, 200);
            attempt = next["data"]["attempt"]["attemptId"]
                .as_str()
                .unwrap()
                .to_owned();
        }
    }
    mock.join().unwrap();
}
