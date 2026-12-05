//! Ordinary attended Turn -> resident publication tool -> immutable HTTP download.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_core_rs::engine::storage_v2::read_attempt;
use tofu_storage_client::{read_connection_file, StorageV2Client};

const CONTENT: &str = "由已验证工作区发行的原文。\nDurable publication body.\n";

#[test]
fn publishes_response_document_through_sqlite() {
    let root = scratch("publish-response-text-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify_publication(root, connection);
}

#[test]
fn publishes_response_document_through_tofu_db() {
    let root = scratch("publish-response-text-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    verify_publication(root, connection);
}

fn verify_publication(root: PathBuf, connection: Value) {
    let config = root.join("resident-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = Arc::new(StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap());
    client.install_credential_redaction(&root.join("data"));
    let server = start_server_at_connection(root.clone(), connection, |_, _| {});

    let conversation = "native-response-file-origin";
    let submitted = request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/conversations/{conversation}/turns"),
        None,
        &json!({
            "commandId":"publish-doc",
            "message":"Publish the result.txt document from our workspace.",
            "conversation":{"allowCreate":true},
            "config":{"model":"gpt-4.1"},
        })
        .to_string(),
    );
    let accepted = json_response(&submitted, 200);
    let attempt_id = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
    let attempt = read_attempt(&client, 1, attempt_id, true).unwrap();
    let workspace = Path::new(attempt["config"]["projectPath"].as_str().unwrap());
    let published_src = workspace.join("result.txt");
    std::fs::write(&published_src, CONTENT).unwrap();
    let elsewhere = root.join("outside.txt");
    std::fs::write(&elsewhere, "Must never be published from outside the root").unwrap();
    std::os::unix::fs::symlink(&elsewhere, workspace.join("outside.txt")).unwrap();
    std::fs::hard_link(&elsewhere, workspace.join("shared-inode.txt")).unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let (created, received) = mpsc::channel();
    let mock = thread::spawn(move || {
        for round in 0..2 {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = BufReader::new(socket);
            let mut length = 0;
            for line in request.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            request.read_exact(&mut body).unwrap();
            created
                .send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            let delta = if round == 0 {
                json!({"tool_calls":[
                    {"index":0,"id":"publish-good","type":"function","function":{"name":"publish_response_file","arguments":"{\"path\":\"result.txt\"}"}},
                    {"index":1,"id":"publish-link","type":"function","function":{"name":"publish_response_file","arguments":"{\"path\":\"outside.txt\"}"}},
                    {"index":2,"id":"publish-shared-inode","type":"function","function":{"name":"publish_response_file","arguments":"{\"path\":\"shared-inode.txt\"}"}}
                ]})
            } else {
                json!({"content":"Published result.txt. The other files could not be published.\n[END_TURN: done]"})
            };
            let end = if round == 0 { "tool_calls" } else { "stop" };
            let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":end}],
                "usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}});
            let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write!(request.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",stream.len()).unwrap();
        }
    });

    let log_path = root.join("publish-resident.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let next = || {
        received
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|error| {
                panic!("{error}: {}", std::fs::read_to_string(&log_path).unwrap())
            })
    };
    let first = next();
    assert!(first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "publish_response_file"));
    let second = next();
    let results = second["messages"].as_array().unwrap();
    let tool_result = |id| {
        results
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .unwrap_or_else(|| panic!("no tool result {id}: {results:?}"))["content"]
            .as_str()
            .unwrap()
    };
    let receipt: Value = serde_json::from_str(tool_result("publish-good"))
        .unwrap_or_else(|error| panic!("{error}: {}", tool_result("publish-good")));
    assert_eq!(receipt["filename"], "result.txt", "{receipt}");
    assert_eq!(receipt["mime"], "text/plain");
    use sha2::{Digest, Sha256};
    assert_eq!(receipt["sha256"], format!("{:x}", Sha256::digest(CONTENT)));
    assert_eq!(receipt["artifact"]["source"], "response_file");
    assert_eq!(receipt["artifact"]["conv_id"], conversation);
    assert!(tool_result("publish-link").contains("unchanged regular workspace file"));
    let hard_link_result = tool_result("publish-shared-inode");
    assert!(
        hard_link_result.contains("unchanged regular workspace file"),
        "expected the hard-linked file to be refused: {hard_link_result}"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let current = read_attempt(&client, 1, attempt_id, false).unwrap();
        if current["status"] == "completed" {
            break;
        }
        let job = client
            .query(
                "worker_job.get",
                json!({"task_id":current["taskId"]}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            current["status"] != "failed"
                && job["status"] != "failed"
                && Instant::now() < deadline
                && resident.child.try_wait().unwrap().is_none(),
            "{current}; worker job: {job}; {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }

    std::fs::remove_file(published_src).unwrap();
    let id = receipt["id"].as_str().unwrap();
    let uri = receipt["downloadUrl"].as_str().unwrap();
    let download = get(server.address, uri);
    let (headers, content) = download.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{download}");
    assert!(headers.contains("content-disposition: attachment; filename=\"result.txt\""));
    assert_eq!(content, CONTENT);
    let alias =
        format!("/api/response-assets/artifacts/{id}?conversationId={conversation}&download=1");
    assert_eq!(
        get(server.address, &alias)
            .split_once("\r\n\r\n")
            .unwrap()
            .1,
        CONTENT
    );
    json_response(
        &get(
            server.address,
            &alias.replace(conversation, "different-conversation"),
        ),
        404,
    );
    mock.join().unwrap();
}
